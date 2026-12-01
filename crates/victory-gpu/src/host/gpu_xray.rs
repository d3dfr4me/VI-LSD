//! Victory-LSD opt-in hardware D3D12 GPU timestamp profiler (`VICTORY_LSD_GPU_XRAY=1`).
//!
//! Samples 1 frame every `VICTORY_LSD_GPU_XRAY_EVERY` frames (default 60, starting
//! after frame 60). During non-sampled frames, hot-path instrumentation is a single
//! `Relaxed` atomic load with zero allocations and zero D3D12 calls.
//!
//! During a sampled frame, `EndQuery(TIMESTAMP)` brackets Victory's internal GPU
//! passes and RAGE's draws/dispatches without calling `ResolveQueryData` mid-frame
//! (avoiding NVIDIA copy-engine pipeline stalls). After 2 drain frames, a single
//! `ResolveQueryData` command list resolves the entire heap and logs the breakdown
//! once the fence completes.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::Host;

const MAX_QUERIES: usize = 32_768;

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
    PresentBlit,
    RageGfx,
    RageCompute,
    RageMesh,
    RageIndirect,
}

impl Kind {
    fn is_victory(self) -> bool {
        !matches!(
            self,
            Kind::RageGfx | Kind::RageCompute | Kind::RageMesh | Kind::RageIndirect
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
            Kind::PresentBlit => "present_blit",
            Kind::RageGfx => "GFX",
            Kind::RageCompute => "CS",
            Kind::RageMesh => "MESH",
            Kind::RageIndirect => "IND",
        }
    }
}

struct SpanEntry {
    q0: u32,
    q1: u32,
    kind: Kind,
    name: String,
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
    },
    Draining {
        wait_until_frame: u64,
        captured_frame: u64,
    },
    Resolving {
        resolve_fence: u64,
        count: u32,
        captured_frame: u64,
    },
}

struct State {
    phase: Phase,
    gpu: Option<GpuObjects>,
    init_failed: bool,
}

static ENABLED: OnceLock<bool> = OnceLock::new();
static EVERY: OnceLock<u64> = OnceLock::new();
static SAMPLING: AtomicBool = AtomicBool::new(false);
static NEXT_QUERY: AtomicU32 = AtomicU32::new(0);
static HEAP_PTR: OnceLock<ID3D12QueryHeap> = OnceLock::new();
static SPANS: Mutex<Vec<SpanEntry>> = Mutex::new(Vec::new());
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

#[inline(always)]
pub(crate) fn sampling() -> bool {
    SAMPLING.load(Ordering::Relaxed)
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
    if let Ok(mut spans) = SPANS.lock() {
        spans.push(SpanEntry { q0, q1, kind, name });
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
                SAMPLING.store(true, Ordering::Release);
                state.phase = Phase::Sampling { start_frame: frame };
            }
        }
        Phase::Sampling { start_frame } => {
            if frame > start_frame {
                SAMPLING.store(false, Ordering::Release);
                state.phase = Phase::Draining {
                    wait_until_frame: frame + 2,
                    captured_frame: frame,
                };
            }
        }
        Phase::Draining {
            wait_until_frame,
            captured_frame,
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
                    report(captured_frame, count, gpu.ticks_per_ms, &stamps, &spans);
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

fn report(frame: u64, queries: u32, ticks_per_ms: f64, stamps: &[u64], spans: &[SpanEntry]) {
    let mut all_intervals: Vec<(u64, u64)> = Vec::with_capacity(spans.len());
    let mut vic_intervals: Vec<(u64, u64)> = Vec::new();
    let mut rage_intervals: Vec<(u64, u64)> = Vec::new();

    let mut by_kind: HashMap<Kind, (u32, f64)> = HashMap::new();
    let mut by_pipe: HashMap<(Kind, String), (u32, f64)> = HashMap::new();

    let mut min_t = u64::MAX;
    let mut max_t = 0u64;
    let mut valid_spans = 0u32;
    let mut invalid_spans = 0u32;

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
        valid_spans += 1;
        min_t = min_t.min(t0);
        max_t = max_t.max(t1);
        all_intervals.push((t0, t1));
        if s.kind.is_victory() {
            vic_intervals.push((t0, t1));
        } else {
            rage_intervals.push((t0, t1));
            let entry = by_pipe.entry((s.kind, s.name.clone())).or_insert((0, 0.0));
            entry.0 += 1;
            entry.1 += ms;
        }
        let kentry = by_kind.entry(s.kind).or_insert((0, 0.0));
        kentry.0 += 1;
        kentry.1 += ms;
    }

    if valid_spans == 0 {
        return;
    }

    let wall_ms = (max_t.saturating_sub(min_t)) as f64 / ticks_per_ms;
    let busy_ms = merge_busy_ticks(&mut all_intervals) as f64 / ticks_per_ms;
    let vic_busy_ms = merge_busy_ticks(&mut vic_intervals) as f64 / ticks_per_ms;
    let rage_busy_ms = merge_busy_ticks(&mut rage_intervals) as f64 / ticks_per_ms;

    let vic_kinds = [
        Kind::CardUpload,
        Kind::CardHash,
        Kind::CardCompare,
        Kind::CardFetch,
        Kind::Prelude,
        Kind::DepthTwin,
        Kind::IndirectClamp,
        Kind::AmbientGi,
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
    ];
    let mut rage_sum = 0.0f64;
    let mut rage_parts = Vec::new();
    for k in rage_kinds {
        if let Some(&(n, ms)) = by_kind.get(&k) {
            rage_sum += ms;
            rage_parts.push(format!("{}={:.2}ms(x{})", k.label(), ms, n));
        }
    }

    let mut pipes: Vec<_> = by_pipe.into_iter().collect();
    pipes.sort_by(|a, b| b.1.1.total_cmp(&a.1.1));
    let top_pipes: Vec<String> = pipes
        .into_iter()
        .take(15)
        .map(|((k, name), (n, ms))| {
            format!(
                "{}:{}={:.2}ms(x{},avg={:.3}ms)",
                k.label(),
                name,
                ms,
                n,
                ms / (n as f64)
            )
        })
        .collect();

    let saturated = if queries as usize >= MAX_QUERIES {
        " [QUERY_HEAP_FULL]"
    } else {
        ""
    };
    tracing::info!(
        target: "victory_gpu::host",
        "GPU_XRAY frame={frame} spans={valid_spans}(inv={invalid_spans}) queries={queries}/{MAX_QUERIES}{saturated} | wall={wall_ms:.2}ms busy={busy_ms:.2}ms | victory_busy={vic_busy_ms:.2}ms(sum={vic_sum:.2}ms) [{vic}] | rage_busy={rage_busy_ms:.2}ms(sum={rage_sum:.2}ms) [{rage}]",
        vic = vic_parts.join(", "),
        rage = rage_parts.join(", "),
    );
    tracing::info!(
        target: "victory_gpu::host",
        "GPU_XRAY_TOP15 frame={frame} | {top}",
        top = top_pipes.join(" | "),
    );
}
