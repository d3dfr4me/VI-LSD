//! Victory-LSD opt-in hardware D3D12 GPU timestamp profiler (`VICTORY_LSD_GPU_XRAY=1`).
//!
//! Samples 1 frame every `VICTORY_LSD_GPU_XRAY_EVERY` frames (default 60, starting
//! after frame 60). During non-sampled frames, hot-path instrumentation is a single
//! `Relaxed` atomic load with zero allocations and zero D3D12 calls.
//!
//! During a sampled frame, `EndQuery(TIMESTAMP)` brackets Victory's internal GPU
//! passes, DLSS, clears/copies, and RAGE's draws/dispatches without calling
//! `ResolveQueryData` mid-frame (avoiding NVIDIA copy-engine pipeline stalls).
//! After 2 drain frames, a single `ResolveQueryData` command list resolves the
//! entire heap and logs:
//! - Frame wall time, GPU span wall time, GPU busy time, intra-frame idle, inter-frame idle, overlap
//! - Gap histogram and attribution (cross-command-list vs global UAV vs scoped UAV vs transition vs no-barrier)
//! - Top 25 pipelines/passes with total, %, count, avg, p50, max, and wait-before/wait-after
//! - Top 20 inter-pipeline wait transitions (`prev -> next`)
//! - Top 15 single largest GPU idle bubbles
//! - Optional full per-span CSV dump when `VICTORY_LSD_GPU_XRAY_DUMP=<path>` is set.

use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::Host;

const MAX_QUERIES: usize = 65_536;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
    CardUpload,
    CardHash,
    CardCompare,
    CardFetch,
    Prelude,
    DepthTwin,
    IndirectClamp,
    AmbientGi,
    Dlss,
    PresentBlit,
    Clear,
    Copy,
    RageGfx,
    RageCompute,
    RageMesh,
    RageIndirect,
}

impl Kind {
    fn is_victory(self) -> bool {
        !matches!(
            self,
            Kind::Clear
                | Kind::Copy
                | Kind::RageGfx
                | Kind::RageCompute
                | Kind::RageMesh
                | Kind::RageIndirect
        )
    }

    fn label(self) -> &'static str {
        match self {
            Kind::CardUpload => "card_upload",
            Kind::CardHash => "card_hash",
            Kind::CardCompare => "card_compare",
            Kind::CardFetch => "card_fetch",
            Kind::Prelude => "prelude",
            Kind::DepthTwin => "depth_twin",
            Kind::IndirectClamp => "indirect_clamp",
            Kind::AmbientGi => "ambient_gi",
            Kind::Dlss => "dlss",
            Kind::PresentBlit => "present_blit",
            Kind::Clear => "CLEAR",
            Kind::Copy => "COPY",
            Kind::RageGfx => "GFX",
            Kind::RageCompute => "CS",
            Kind::RageMesh => "MESH",
            Kind::RageIndirect => "IND",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BarrierKind {
    GlobalUav,
    ScopedUav,
    Transition,
}

struct SpanEntry {
    q0: u32,
    q1: u32,
    kind: Kind,
    name: String,
    list_ptr: usize,
    bar_global: u16,
    bar_scoped: u16,
    bar_trans: u16,
}

struct GpuObjects {
    heap: ID3D12QueryHeap,
    _back: ID3D12Resource,
    data: usize,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    ticks_per_ms: f64,
}

// SAFETY: D3D12 objects are free-threaded; `allocator`/`list` and `data` are only
// accessed while holding `STATE` mutex and guarded by the D3D12 fence.
unsafe impl Send for GpuObjects {}
unsafe impl Sync for GpuObjects {}

enum Phase {
    Idle,
    Sampling {
        start_frame: u64,
        start_instant: Instant,
    },
    Draining {
        wait_until_frame: u64,
        captured_frame: u64,
        frame_wall_ms: f64,
    },
    Resolving {
        resolve_fence: u64,
        count: u32,
        captured_frame: u64,
        frame_wall_ms: f64,
    },
}

struct State {
    phase: Phase,
    gpu: Option<GpuObjects>,
    init_failed: bool,
}

static ENABLED: OnceLock<bool> = OnceLock::new();
static EVERY: OnceLock<u64> = OnceLock::new();
static DUMP_PATH: OnceLock<Option<String>> = OnceLock::new();
static DUMP_HEADER_WRITTEN: AtomicBool = AtomicBool::new(false);
static SAMPLING: AtomicBool = AtomicBool::new(false);
static NEXT_QUERY: AtomicU32 = AtomicU32::new(0);
static HEAP_PTR: OnceLock<ID3D12QueryHeap> = OnceLock::new();
static SPANS: Mutex<Vec<SpanEntry>> = Mutex::new(Vec::new());
static PENDING_BARRIERS: Mutex<Option<HashMap<usize, (u16, u16, u16)>>> = Mutex::new(None);
static STATE: Mutex<State> = Mutex::new(State {
    phase: Phase::Idle,
    gpu: None,
    init_failed: false,
});

#[inline(always)]
pub(crate) fn on() -> bool {
    *ENABLED.get_or_init(|| std::env::var_os("VICTORY_LSD_GPU_XRAY").is_some_and(|v| v == "1"))
}

fn every() -> u64 {
    *EVERY.get_or_init(|| {
        std::env::var("VICTORY_LSD_GPU_XRAY_EVERY")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&n| n >= 10)
            .unwrap_or(60)
    })
}

fn dump_path() -> Option<&'static str> {
    DUMP_PATH
        .get_or_init(|| {
            std::env::var("VICTORY_LSD_GPU_XRAY_DUMP")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .as_deref()
}

#[inline(always)]
pub(crate) fn sampling() -> bool {
    SAMPLING.load(Ordering::Relaxed)
}

/// Records barrier counts on `list` before the next GPU span on that command list.
/// Zero-cost single relaxed atomic load when not sampling.
#[inline(always)]
pub(crate) fn note_barrier(list: &ID3D12GraphicsCommandList, kind: BarrierKind, count: u16) {
    if !SAMPLING.load(Ordering::Relaxed) || count == 0 {
        return;
    }
    note_barrier_slow(list.as_raw() as usize, kind, count);
}

#[cold]
fn note_barrier_slow(list_ptr: usize, kind: BarrierKind, count: u16) {
    if let Ok(mut guard) = PENDING_BARRIERS.lock() {
        let map = guard.get_or_insert_with(HashMap::new);
        let entry = map.entry(list_ptr).or_insert((0, 0, 0));
        match kind {
            BarrierKind::GlobalUav => entry.0 = entry.0.saturating_add(count),
            BarrierKind::ScopedUav => entry.1 = entry.1.saturating_add(count),
            BarrierKind::Transition => entry.2 = entry.2.saturating_add(count),
        }
    }
}

pub(crate) struct Scope<'a> {
    list: &'a ID3D12GraphicsCommandList,
    q1: u32,
}

impl Drop for Scope<'_> {
    #[inline]
    fn drop(&mut self) {
        if let Some(heap) = HEAP_PTR.get() {
            // SAFETY: open command list, live query heap, valid index < MAX_QUERIES.
            unsafe {
                self.list
                    .EndQuery(heap, D3D12_QUERY_TYPE_TIMESTAMP, self.q1);
            }
        }
    }
}

/// Starts a GPU timestamp span on `list` if X-ray is currently sampling a frame.
/// On non-sampled frames, returns `None` after a single relaxed atomic load.
#[inline(always)]
pub(crate) fn scope<'a>(
    list: &'a ID3D12GraphicsCommandList,
    kind: Kind,
    name: impl FnOnce() -> String,
) -> Option<Scope<'a>> {
    if !SAMPLING.load(Ordering::Relaxed) {
        return None;
    }
    scope_slow(list, kind, name())
}

#[cold]
fn scope_slow<'a>(
    list: &'a ID3D12GraphicsCommandList,
    kind: Kind,
    name: String,
) -> Option<Scope<'a>> {
    let heap = HEAP_PTR.get()?;
    let q0 = NEXT_QUERY.fetch_add(2, Ordering::Relaxed);
    if (q0 as usize) + 2 > MAX_QUERIES {
        return None;
    }
    let q1 = q0 + 1;
    // SAFETY: open command list, live query heap, valid index < MAX_QUERIES.
    unsafe {
        list.EndQuery(heap, D3D12_QUERY_TYPE_TIMESTAMP, q0);
    }
    let list_ptr = list.as_raw() as usize;
    let (bar_global, bar_scoped, bar_trans) = PENDING_BARRIERS
        .lock()
        .ok()
        .and_then(|mut g| g.as_mut().and_then(|m| m.remove(&list_ptr)))
        .unwrap_or((0, 0, 0));
    if let Ok(mut spans) = SPANS.lock() {
        spans.push(SpanEntry {
            q0,
            q1,
            kind,
            name,
            list_ptr,
            bar_global,
            bar_scoped,
            bar_trans,
        });
    }
    Some(Scope { list, q1 })
}

fn init_gpu(host: &Host) -> windows::core::Result<GpuObjects> {
    let device = &host.device;
    // SAFETY: standard D3D12 resource creation.
    unsafe {
        let mut heap: Option<ID3D12QueryHeap> = None;
        device.CreateQueryHeap(
            &D3D12_QUERY_HEAP_DESC {
                Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                Count: MAX_QUERIES as u32,
                NodeMask: 0,
            },
            &mut heap,
        )?;
        let heap = heap.ok_or_else(windows::core::Error::empty)?;
        let back = host
            .read_back_buffer((MAX_QUERIES * 8) as u64)
            .ok_or_else(windows::core::Error::empty)?;
        let mut data = std::ptr::null_mut();
        back.Map(0, None, Some(&mut data))?;
        let allocator: ID3D12CommandAllocator =
            device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
        let list: ID3D12GraphicsCommandList =
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
        list.Close()?;
        let freq = host.queue.GetTimestampFrequency()?;
        let _ = HEAP_PTR.set(heap.clone());
        Ok(GpuObjects {
            heap,
            _back: back,
            data: data as usize,
            allocator,
            list,
            ticks_per_ms: (freq.max(1) as f64) / 1000.0,
        })
    }
}

/// Called once per presented frame from `Host::present_planes`.
pub(crate) fn on_present(host: &Host, frame: u64) {
    if !on() {
        return;
    }
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if state.init_failed {
        return;
    }
    if state.gpu.is_none() {
        match init_gpu(host) {
            Ok(gpu) => {
                tracing::info!(
                    target: "victory_gpu::host",
                    ticks_per_ms = gpu.ticks_per_ms,
                    every = every(),
                    dump = ?dump_path(),
                    "VICTORY_LSD_GPU_XRAY initialized (hardware D3D12 timestamp profiler)"
                );
                state.gpu = Some(gpu);
            }
            Err(e) => {
                tracing::warn!(error = %e, "VICTORY_LSD_GPU_XRAY init failed; disabled");
                state.init_failed = true;
                return;
            }
        }
    }

    match state.phase {
        Phase::Idle => {
            if frame >= 60 && frame % every() == 0 {
                if let Some(gpu) = state.gpu.as_ref() {
                    // SAFETY: no resolve is in flight during Idle; zero readback buffer.
                    unsafe {
                        std::ptr::write_bytes(gpu.data as *mut u8, 0, MAX_QUERIES * 8);
                    }
                }
                NEXT_QUERY.store(0, Ordering::Release);
                if let Ok(mut spans) = SPANS.lock() {
                    spans.clear();
                }
                if let Ok(mut bars) = PENDING_BARRIERS.lock()
                    && let Some(m) = bars.as_mut()
                {
                    m.clear();
                }
                SAMPLING.store(true, Ordering::Release);
                state.phase = Phase::Sampling {
                    start_frame: frame,
                    start_instant: Instant::now(),
                };
            }
        }
        Phase::Sampling {
            start_frame,
            start_instant,
        } => {
            if frame > start_frame {
                SAMPLING.store(false, Ordering::Release);
                let frame_wall_ms = start_instant.elapsed().as_secs_f64() * 1000.0;
                state.phase = Phase::Draining {
                    wait_until_frame: frame + 2,
                    captured_frame: frame,
                    frame_wall_ms,
                };
            }
        }
        Phase::Draining {
            wait_until_frame,
            captured_frame,
            frame_wall_ms,
        } => {
            if frame >= wait_until_frame {
                let count = NEXT_QUERY.load(Ordering::Acquire).min(MAX_QUERIES as u32);
                if count < 2 {
                    state.phase = Phase::Idle;
                    return;
                }
                let Some(gpu) = state.gpu.as_ref() else {
                    state.phase = Phase::Idle;
                    return;
                };
                // Submit one ResolveQueryData list on the main DIRECT queue.
                let mut submitted = host.submitted.lock().unwrap_or_else(|e| e.into_inner());
                let res = unsafe {
                    (|| -> windows::core::Result<u64> {
                        gpu.allocator.Reset()?;
                        gpu.list.Reset(&gpu.allocator, None)?;
                        gpu.list.ResolveQueryData(
                            &gpu.heap,
                            D3D12_QUERY_TYPE_TIMESTAMP,
                            0,
                            count,
                            &gpu._back,
                            0,
                        );
                        gpu.list.Close()?;
                        let cmd: ID3D12CommandList = gpu.list.cast()?;
                        host.queue.ExecuteCommandLists(&[Some(cmd)]);
                        *submitted += 1;
                        host.queue.Signal(&host.fence, *submitted)?;
                        Ok(*submitted)
                    })()
                };
                drop(submitted);
                match res {
                    Ok(resolve_fence) => {
                        state.phase = Phase::Resolving {
                            resolve_fence,
                            count,
                            captured_frame,
                            frame_wall_ms,
                        };
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "VICTORY_LSD_GPU_XRAY resolve failed");
                        state.phase = Phase::Idle;
                    }
                }
            }
        }
        Phase::Resolving {
            resolve_fence,
            count,
            captured_frame,
            frame_wall_ms,
        } => {
            // SAFETY: plain fence query.
            let completed = unsafe { host.fence.GetCompletedValue() };
            if completed == u64::MAX {
                state.phase = Phase::Idle;
                return;
            }
            if completed >= resolve_fence {
                if let Some(gpu) = state.gpu.as_ref() {
                    let stamps = unsafe {
                        std::slice::from_raw_parts(gpu.data as *const u64, count as usize).to_vec()
                    };
                    let spans = SPANS
                        .lock()
                        .map(|mut s| std::mem::take(&mut *s))
                        .unwrap_or_default();
                    report(
                        captured_frame,
                        count,
                        gpu.ticks_per_ms,
                        frame_wall_ms,
                        &stamps,
                        &spans,
                    );
                }
                state.phase = Phase::Idle;
            }
        }
    }
}

fn merge_busy_ticks(intervals: &mut [(u64, u64)]) -> u64 {
    if intervals.is_empty() {
        return 0;
    }
    intervals.sort_unstable_by_key(|&(s, _)| s);
    let mut busy = 0u64;
    let (mut cur_s, mut cur_e) = intervals[0];
    for &(s, e) in &intervals[1..] {
        if s <= cur_e {
            cur_e = cur_e.max(e);
        } else {
            busy += cur_e - cur_s;
            cur_s = s;
            cur_e = e;
        }
    }
    busy += cur_e - cur_s;
    busy
}

struct ValidSpan<'a> {
    t0: u64,
    t1: u64,
    dur_ms: f64,
    kind: Kind,
    name: &'a str,
    list_ptr: usize,
    bar_global: u16,
    bar_scoped: u16,
    bar_trans: u16,
}

fn pipe_key(kind: Kind, name: &str) -> String {
    if name.is_empty() {
        kind.label().to_string()
    } else {
        format!("{}:{name}", kind.label())
    }
}

fn report(
    frame: u64,
    queries: u32,
    ticks_per_ms: f64,
    frame_wall_ms: f64,
    stamps: &[u64],
    spans: &[SpanEntry],
) {
    let mut valid: Vec<ValidSpan<'_>> = Vec::with_capacity(spans.len());
    let mut all_intervals: Vec<(u64, u64)> = Vec::with_capacity(spans.len());
    let mut vic_intervals: Vec<(u64, u64)> = Vec::new();
    let mut rage_intervals: Vec<(u64, u64)> = Vec::new();
    let mut by_kind: HashMap<Kind, (u32, f64)> = HashMap::new();
    let mut list_ids: HashMap<usize, u32> = HashMap::new();

    let mut min_t = u64::MAX;
    let mut max_t = 0u64;
    let mut invalid_spans = 0u32;
    let mut total_span_sum_ms = 0.0f64;

    for s in spans {
        let (Some(&t0), Some(&t1)) = (stamps.get(s.q0 as usize), stamps.get(s.q1 as usize)) else {
            invalid_spans += 1;
            continue;
        };
        if t0 == 0 || t1 < t0 {
            invalid_spans += 1;
            continue;
        }
        let ms = (t1 - t0) as f64 / ticks_per_ms;
        if ms > 500.0 {
            invalid_spans += 1;
            continue;
        }
        min_t = min_t.min(t0);
        max_t = max_t.max(t1);
        total_span_sum_ms += ms;
        all_intervals.push((t0, t1));
        if s.kind.is_victory() {
            vic_intervals.push((t0, t1));
        } else {
            rage_intervals.push((t0, t1));
        }
        let kentry = by_kind.entry(s.kind).or_insert((0, 0.0));
        kentry.0 += 1;
        kentry.1 += ms;
        let next_lid = list_ids.len() as u32;
        list_ids.entry(s.list_ptr).or_insert(next_lid);

        valid.push(ValidSpan {
            t0,
            t1,
            dur_ms: ms,
            kind: s.kind,
            name: s.name.as_str(),
            list_ptr: s.list_ptr,
            bar_global: s.bar_global,
            bar_scoped: s.bar_scoped,
            bar_trans: s.bar_trans,
        });
    }

    let valid_spans = valid.len() as u32;
    if valid_spans == 0 {
        return;
    }

    // Sort spans chronologically by GPU start timestamp (tie-break by end timestamp).
    valid.sort_unstable_by_key(|s| (s.t0, s.t1));

    let wall_ms = (max_t.saturating_sub(min_t)) as f64 / ticks_per_ms;
    let busy_ms = merge_busy_ticks(&mut all_intervals) as f64 / ticks_per_ms;
    let vic_busy_ms = merge_busy_ticks(&mut vic_intervals) as f64 / ticks_per_ms;
    let rage_busy_ms = merge_busy_ticks(&mut rage_intervals) as f64 / ticks_per_ms;
    let intra_idle_ms = (wall_ms - busy_ms).max(0.0);
    let inter_idle_ms = (frame_wall_ms - wall_ms).max(0.0);
    let overlap_ms = (total_span_sum_ms - busy_ms).max(0.0);
    let busy_pct_gpu = if wall_ms > 0.0 { (busy_ms / wall_ms) * 100.0 } else { 0.0 };
    let busy_pct_frame = if frame_wall_ms > 0.0 {
        (busy_ms / frame_wall_ms) * 100.0
    } else {
        0.0
    };

    // Per-pipeline stats: durations, gap_before, gap_after.
    struct PipeStat {
        durs: Vec<f64>,
        total_ms: f64,
        gap_before_ms: f64,
        gap_after_ms: f64,
    }
    let mut by_pipe: HashMap<String, PipeStat> = HashMap::new();

    // Inter-pipeline wait pairs: (prev_key, next_key) -> (count, total_gap, max_gap, cross, g_uav, s_uav, trans)
    #[derive(Default)]
    struct WaitPair {
        count: u32,
        total_ms: f64,
        max_ms: f64,
        cross_cnt: u32,
        g_uav: u32,
        s_uav: u32,
        trans: u32,
    }
    let mut wait_pairs: HashMap<(String, String), WaitPair> = HashMap::new();

    // Gap buckets: [<10us, 10-50us, 50-200us, 200us-1ms, >1ms]
    let mut b_cnt = [0u32; 5];
    let mut b_ms = [0.0f64; 5];

    // Gap cause attribution: [cross_list, same_global_uav, same_scoped_uav, same_transition, same_none]
    let mut c_cnt = [0u32; 5];
    let mut c_ms = [0.0f64; 5];

    struct Bubble {
        t_rel_ms: f64,
        gap_ms: f64,
        cross: bool,
        g_uav: u16,
        s_uav: u16,
        trans: u16,
        prev: String,
        next: String,
    }
    let mut bubbles: Vec<Bubble> = Vec::new();
    let mut gap_before_vec: Vec<f64> = vec![0.0; valid.len()];
    let mut same_list_vec: Vec<bool> = vec![true; valid.len()];

    let mut cur_end = valid[0].t1;
    let mut cur_end_idx = 0usize;
    let mut overlap_cnt = 0u32;
    let mut gap_cnt = 0u32;
    let mut total_gap_ms = 0.0f64;

    {
        let k0 = pipe_key(valid[0].kind, valid[0].name);
        let st = by_pipe.entry(k0).or_insert_with(|| PipeStat {
            durs: Vec::new(),
            total_ms: 0.0,
            gap_before_ms: 0.0,
            gap_after_ms: 0.0,
        });
        st.durs.push(valid[0].dur_ms);
        st.total_ms += valid[0].dur_ms;
    }

    for i in 1..valid.len() {
        let s = &valid[i];
        let prev = &valid[cur_end_idx];
        let same_list = s.list_ptr == prev.list_ptr;
        same_list_vec[i] = same_list;

        let cur_key = pipe_key(s.kind, s.name);
        let prev_key = pipe_key(prev.kind, prev.name);

        if s.t0 > cur_end {
            let gap_ms = (s.t0 - cur_end) as f64 / ticks_per_ms;
            gap_before_vec[i] = gap_ms;
            gap_cnt += 1;
            total_gap_ms += gap_ms;

            let bucket = if gap_ms < 0.010 {
                0
            } else if gap_ms < 0.050 {
                1
            } else if gap_ms < 0.200 {
                2
            } else if gap_ms < 1.000 {
                3
            } else {
                4
            };
            b_cnt[bucket] += 1;
            b_ms[bucket] += gap_ms;

            let cause = if !same_list {
                0
            } else if s.bar_global > 0 {
                1
            } else if s.bar_scoped > 0 {
                2
            } else if s.bar_trans > 0 {
                3
            } else {
                4
            };
            c_cnt[cause] += 1;
            c_ms[cause] += gap_ms;

            if let Some(pst) = by_pipe.get_mut(&prev_key) {
                pst.gap_after_ms += gap_ms;
            }
            let st = by_pipe.entry(cur_key.clone()).or_insert_with(|| PipeStat {
                durs: Vec::new(),
                total_ms: 0.0,
                gap_before_ms: 0.0,
                gap_after_ms: 0.0,
            });
            st.durs.push(s.dur_ms);
            st.total_ms += s.dur_ms;
            st.gap_before_ms += gap_ms;

            let wp = wait_pairs.entry((prev_key.clone(), cur_key.clone())).or_default();
            wp.count += 1;
            wp.total_ms += gap_ms;
            if gap_ms > wp.max_ms {
                wp.max_ms = gap_ms;
            }
            if !same_list {
                wp.cross_cnt += 1;
            }
            wp.g_uav += u32::from(s.bar_global);
            wp.s_uav += u32::from(s.bar_scoped);
            wp.trans += u32::from(s.bar_trans);

            if gap_ms >= 0.050 {
                bubbles.push(Bubble {
                    t_rel_ms: (cur_end - min_t) as f64 / ticks_per_ms,
                    gap_ms,
                    cross: !same_list,
                    g_uav: s.bar_global,
                    s_uav: s.bar_scoped,
                    trans: s.bar_trans,
                    prev: prev_key,
                    next: cur_key,
                });
            }
        } else {
            overlap_cnt += 1;
            let st = by_pipe.entry(cur_key).or_insert_with(|| PipeStat {
                durs: Vec::new(),
                total_ms: 0.0,
                gap_before_ms: 0.0,
                gap_after_ms: 0.0,
            });
            st.durs.push(s.dur_ms);
            st.total_ms += s.dur_ms;
        }

        if s.t1 > cur_end {
            cur_end = s.t1;
            cur_end_idx = i;
        }
    }

    // Optional CSV dump of every single span in this sampled frame.
    if let Some(path) = dump_path()
        && let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path)
    {
        if !DUMP_HEADER_WRITTEN.swap(true, Ordering::Relaxed) {
            let _ = writeln!(
                f,
                "frame,idx,t0_ms,t1_ms,dur_ms,gap_before_ms,same_list,list_id,bar_global,bar_scoped,bar_trans,kind,name"
            );
        }
        let mut buf = std::io::BufWriter::new(f);
        for (idx, s) in valid.iter().enumerate() {
            let t0_ms = (s.t0 - min_t) as f64 / ticks_per_ms;
            let t1_ms = (s.t1 - min_t) as f64 / ticks_per_ms;
            let lid = list_ids.get(&s.list_ptr).copied().unwrap_or(0);
            let _ = writeln!(
                buf,
                "{frame},{idx},{t0_ms:.4},{t1_ms:.4},{:.4},{:.4},{},{lid},{},{},{},{},{}",
                s.dur_ms,
                gap_before_vec[idx],
                if same_list_vec[idx] { 1 } else { 0 },
                s.bar_global,
                s.bar_scoped,
                s.bar_trans,
                s.kind.label(),
                s.name.replace(',', ";")
            );
        }
        let _ = buf.flush();
    }

    let vic_kinds = [
        Kind::CardUpload,
        Kind::CardHash,
        Kind::CardCompare,
        Kind::CardFetch,
        Kind::Prelude,
        Kind::DepthTwin,
        Kind::IndirectClamp,
        Kind::AmbientGi,
        Kind::Dlss,
        Kind::PresentBlit,
    ];
    let mut vic_sum = 0.0f64;
    let mut vic_parts = Vec::new();
    for k in vic_kinds {
        if let Some(&(n, ms)) = by_kind.get(&k) {
            vic_sum += ms;
            vic_parts.push(format!("{}={:.2}ms(x{})", k.label(), ms, n));
        }
    }

    let rage_kinds = [
        Kind::RageGfx,
        Kind::RageCompute,
        Kind::RageMesh,
        Kind::RageIndirect,
        Kind::Clear,
        Kind::Copy,
    ];
    let mut rage_sum = 0.0f64;
    let mut rage_parts = Vec::new();
    for k in rage_kinds {
        if let Some(&(n, ms)) = by_kind.get(&k) {
            rage_sum += ms;
            rage_parts.push(format!("{}={:.2}ms(x{})", k.label(), ms, n));
        }
    }

    let saturated = if queries as usize >= MAX_QUERIES {
        " [QUERY_HEAP_FULL]"
    } else {
        ""
    };
    tracing::info!(
        target: "victory_gpu::host",
        "GPU_XRAY frame={frame} spans={valid_spans}(inv={invalid_spans}) queries={queries}/{MAX_QUERIES}{saturated} lists={} | frame_wall={frame_wall_ms:.2}ms wall={wall_ms:.2}ms busy={busy_ms:.2}ms({busy_pct_gpu:.1}%gpu/{busy_pct_frame:.1}%frame) intra_idle={intra_idle_ms:.2}ms inter_idle={inter_idle_ms:.2}ms overlap={overlap_ms:.2}ms(x{overlap_cnt}) | victory_busy={vic_busy_ms:.2}ms(sum={vic_sum:.2}ms) [{vic}] | rage_busy={rage_busy_ms:.2}ms(sum={rage_sum:.2}ms) [{rage}]",
        list_ids.len(),
        vic = vic_parts.join(", "),
        rage = rage_parts.join(", "),
    );

    tracing::info!(
        target: "victory_gpu::host",
        "GPU_XRAY_GAPS frame={frame} gaps={gap_cnt} total={total_gap_ms:.2}ms | hist: <10us={:.2}ms(x{}) 10-50us={:.2}ms(x{}) 50-200us={:.2}ms(x{}) 200us-1ms={:.2}ms(x{}) >1ms={:.2}ms(x{}) | cause: cross_list={:.2}ms(x{}) same_gUav={:.2}ms(x{}) same_sUav={:.2}ms(x{}) same_trans={:.2}ms(x{}) same_none={:.2}ms(x{})",
        b_ms[0], b_cnt[0], b_ms[1], b_cnt[1], b_ms[2], b_cnt[2], b_ms[3], b_cnt[3], b_ms[4], b_cnt[4],
        c_ms[0], c_cnt[0], c_ms[1], c_cnt[1], c_ms[2], c_cnt[2], c_ms[3], c_cnt[3], c_ms[4], c_cnt[4],
    );

    let mut pipes: Vec<_> = by_pipe.into_iter().collect();
    pipes.sort_by(|a, b| b.1.total_ms.total_cmp(&a.1.total_ms));
    let top_pipes: Vec<String> = pipes
        .into_iter()
        .take(25)
        .map(|(name, mut st)| {
            st.durs.sort_unstable_by(|a, b| a.total_cmp(b));
            let n = st.durs.len();
            let avg = st.total_ms / (n as f64);
            let p50 = st.durs[n / 2];
            let max = st.durs[n - 1];
            let pct = if busy_ms > 0.0 {
                (st.total_ms / busy_ms) * 100.0
            } else {
                0.0
            };
            format!(
                "{name}={:.2}ms({pct:.1}%,x{n},avg={avg:.3},p50={p50:.3},max={max:.3},waitB={:.2},waitA={:.2})",
                st.total_ms, st.gap_before_ms, st.gap_after_ms
            )
        })
        .collect();
    tracing::info!(
        target: "victory_gpu::host",
        "GPU_XRAY_TOP25 frame={frame} | {top}",
        top = top_pipes.join(" | "),
    );

    let mut waits: Vec<_> = wait_pairs.into_iter().collect();
    waits.sort_by(|a, b| b.1.total_ms.total_cmp(&a.1.total_ms));
    let top_waits: Vec<String> = waits
        .into_iter()
        .take(20)
        .map(|((prev, next), w)| {
            format!(
                "{prev}->{next}={:.2}ms(x{},avg={:.3},max={:.3},cross={},gU={},sU={},tr={})",
                w.total_ms,
                w.count,
                w.total_ms / (w.count as f64),
                w.max_ms,
                w.cross_cnt,
                w.g_uav,
                w.s_uav,
                w.trans,
            )
        })
        .collect();
    tracing::info!(
        target: "victory_gpu::host",
        "GPU_XRAY_TOP_WAITS frame={frame} | {waits}",
        waits = top_waits.join(" | "),
    );

    bubbles.sort_by(|a, b| b.gap_ms.total_cmp(&a.gap_ms));
    let top_bubbles: Vec<String> = bubbles
        .into_iter()
        .take(15)
        .map(|b| {
            let tag = if b.cross { "CROSS" } else { "SAME" };
            format!(
                "@{:.2}ms:{:.3}ms[{tag},gU={},sU={},tr={}]({}->{})",
                b.t_rel_ms, b.gap_ms, b.g_uav, b.s_uav, b.trans, b.prev, b.next
            )
        })
        .collect();
    tracing::info!(
        target: "victory_gpu::host",
        "GPU_XRAY_TOP_BUBBLES frame={frame} | {bub}",
        bub = top_bubbles.join(" | "),
    );
}
