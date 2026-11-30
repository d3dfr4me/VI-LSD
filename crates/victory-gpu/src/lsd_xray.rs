//! Lightweight, flag-gated runtime X-Ray (`VICTORY_LSD_XRAY=1`) for Victory-LSD.
//!
//! Zero behavior changes and zero overhead when OFF (single `OnceLock<bool>` check).
//! When ON, tracks:
//! 1. DirectStorage completions (`dstorage.rs`): direct VA vs physical-page destinations,
//!    BCPack / Zlib / Raw breakdown, and recent direct-VA write intervals.
//! 2. Texture refresh lifecycle (`texture.rs`): how many textures are immutable (change <= 1x)
//!    vs mip-streamed (2-3x) vs dynamic (4+x), how much CPU time & MB is spent re-hashing
//!    unchanged textures, and direct-VA overlap with DirectStorage.
//! 3. GPU->CPU copy-back heatmap (`shadow.rs`): top 15 shadow buffers by copy-back time /
//!    bytes compared & merged, broken down by write-combined vs cacheable and card vs host.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LSD_XRAY").is_some_and(|v| v != "0"))
}

// ---------------------------------------------------------------------------
// Phase 2A: Advisory Fence-Safe Unmap Eviction (`VICTORY_LSD_UNMAP_EVICT=1`)
// ---------------------------------------------------------------------------

pub fn unmap_evict_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LSD_UNMAP_EVICT").is_some_and(|v| v != "0"))
}

fn unmapped_queue() -> &'static Mutex<Vec<(u64, u64)>> {
    static Q: OnceLock<Mutex<Vec<(u64, u64)>>> = OnceLock::new();
    Q.get_or_init(|| Mutex::new(Vec::new()))
}

static HAS_UNMAPPED: AtomicBool = AtomicBool::new(false);

pub(crate) fn has_unmapped() -> bool {
    HAS_UNMAPPED.load(Ordering::Acquire)
}

static UNMAP_EVICT_STATS: [AtomicU64; 10] = [
    AtomicU64::new(0), // 0: shadow evicted count
    AtomicU64::new(0), // 1: shadow evicted bytes
    AtomicU64::new(0), // 2: texture evicted count
    AtomicU64::new(0), // 3: texture evicted bytes
    AtomicU64::new(0), // 4: ranges pushed
    AtomicU64::new(0), // 5: shadow candidates overlapping
    AtomicU64::new(0), // 6: tex candidates overlapping
    AtomicU64::new(0), // 7: tex rejected: still mapped
    AtomicU64::new(0), // 8: tex rejected: not used / too recent / host_wrote
    AtomicU64::new(0), // 9: tex rejected: strong_count > 1 or not evictable
];

pub(crate) fn add_unmap_diag(idx: usize, n: u64) {
    if idx < UNMAP_EVICT_STATS.len() && n > 0 {
        UNMAP_EVICT_STATS[idx].fetch_add(n, Ordering::Relaxed);
    }
}

/// Push a pure-unmapped guest VA range `[start, start + len)` (called AFTER xmem locks are dropped).
pub fn push_unmapped(start: u64, len: u64) {
    if !unmap_evict_on() || len == 0 {
        return;
    }
    UNMAP_EVICT_STATS[4].fetch_add(1, Ordering::Relaxed);
    let end = start.saturating_add(len);
    let mut q = unmapped_queue().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(last) = q.last_mut()
        && last.1 == start
    {
        last.1 = end;
        HAS_UNMAPPED.store(true, Ordering::Release);
        return;
    }
    if q.len() < 8192 {
        q.push((start, end));
        HAS_UNMAPPED.store(true, Ordering::Release);
    }
}

/// Drain and coalesce unmapped VA ranges for the fast 100 ms unmap sweep.
pub(crate) fn drain_unmapped() -> Vec<(u64, u64)> {
    let mut ranges = {
        let mut q = unmapped_queue().lock().unwrap_or_else(|e| e.into_inner());
        HAS_UNMAPPED.store(false, Ordering::Relaxed);
        if q.is_empty() {
            return Vec::new();
        }
        std::mem::take(&mut *q)
    };
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for (s, e) in ranges {
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
        } else {
            merged.push((s, e));
        }
    }
    merged
}

pub(crate) fn record_unmap_evict(shadows: u64, shadow_bytes: u64, textures: u64, tex_bytes: u64) {
    if shadows > 0 {
        UNMAP_EVICT_STATS[0].fetch_add(shadows, Ordering::Relaxed);
        UNMAP_EVICT_STATS[1].fetch_add(shadow_bytes, Ordering::Relaxed);
    }
    if textures > 0 {
        UNMAP_EVICT_STATS[2].fetch_add(textures, Ordering::Relaxed);
        UNMAP_EVICT_STATS[3].fetch_add(tex_bytes, Ordering::Relaxed);
    }
    static LAST_LOG: OnceLock<Mutex<Instant>> = OnceLock::new();
    let lock = LAST_LOG.get_or_init(|| Mutex::new(Instant::now()));
    if let Ok(mut last) = lock.try_lock()
        && last.elapsed() >= Duration::from_secs(15)
    {
        *last = Instant::now();
        let sc = UNMAP_EVICT_STATS[0].load(Ordering::Relaxed);
        let sb = UNMAP_EVICT_STATS[1].load(Ordering::Relaxed);
        let tc = UNMAP_EVICT_STATS[2].load(Ordering::Relaxed);
        let tb = UNMAP_EVICT_STATS[3].load(Ordering::Relaxed);
        let pushed = UNMAP_EVICT_STATS[4].load(Ordering::Relaxed);
        let s_cand = UNMAP_EVICT_STATS[5].load(Ordering::Relaxed);
        let t_cand = UNMAP_EVICT_STATS[6].load(Ordering::Relaxed);
        let t_map = UNMAP_EVICT_STATS[7].load(Ordering::Relaxed);
        let t_rec = UNMAP_EVICT_STATS[8].load(Ordering::Relaxed);
        let t_use = UNMAP_EVICT_STATS[9].load(Ordering::Relaxed);
        tracing::info!(
            target: "victory_gpu::host",
            "[LSD-UNMAP-EVICT] pushed={pushed} | shadows={sc}/{s_cand} ({:.1} MB) | tex={tc}/{t_cand} ({:.1} MB) [rej: mapped={t_map} recent/unused={t_rec} in_use={t_use}]",
            sb as f64 / (1024.0 * 1024.0),
            tb as f64 / (1024.0 * 1024.0)
        );
    }
}

// ---------------------------------------------------------------------------
// 0. Guest PE image bounds & RVA call-site profiler (Phase 1)
// ---------------------------------------------------------------------------

static GUEST_BASE: AtomicU64 = AtomicU64::new(0);
static GUEST_SIZE: AtomicU64 = AtomicU64::new(0);

pub fn set_guest_image(base: u64, size: u64) {
    GUEST_BASE.store(base, Ordering::Relaxed);
    GUEST_SIZE.store(size, Ordering::Relaxed);
    if on() {
        tracing::info!(
            target: "victory_gpu::host",
            "[LSD-XRAY][GUEST-IMAGE] base={base:#014x} size={} MB ({size:#x})",
            size >> 20
        );
    }
}

fn to_guest_rva(addr: u64) -> Option<u64> {
    let base = GUEST_BASE.load(Ordering::Relaxed);
    let size = GUEST_SIZE.load(Ordering::Relaxed);
    if base != 0 && addr >= base && addr < base.saturating_add(size) {
        Some(addr - base)
    } else {
        None
    }
}

static CALLSITE_SAMPLES: AtomicU64 = AtomicU64::new(0);

fn callsite_map() -> &'static Mutex<HashMap<(&'static str, Vec<u64>), u64>> {
    static MAP: OnceLock<Mutex<HashMap<(&'static str, Vec<u64>), u64>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Capture guest RVA call stack at an HLE / D3D12X boundary (flag-gated, sampled after warm-up).
pub fn record_callsite(tag: &'static str) {
    if !on() {
        return;
    }
    let n = CALLSITE_SAMPLES.fetch_add(1, Ordering::Relaxed);
    // Capture 100% of early boot/setup calls, then sample 1-in-64 to keep X-Ray overhead negligible.
    if n >= 4096 && (n & 63) != 0 {
        return;
    }
    let mut frames = [std::ptr::null_mut(); 14];
    let captured = unsafe {
        windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace(
            1,
            frames.len() as u32,
            frames.as_mut_ptr(),
            std::ptr::null_mut(),
        )
    } as usize;
    let mut rvas = Vec::with_capacity(6);
    for &f in &frames[..captured] {
        if let Some(rva) = to_guest_rva(f as u64) {
            rvas.push(rva);
            if rvas.len() >= 6 {
                break;
            }
        }
    }
    if rvas.is_empty() {
        return;
    }
    let mut map = callsite_map().lock().unwrap_or_else(|e| e.into_inner());
    if map.len() < 4096 {
        *map.entry((tag, rvas)).or_insert(0) += 1;
    } else if let Some(v) = map.get_mut(&(tag, rvas)) {
        *v += 1;
    }
}

// ---------------------------------------------------------------------------
// 1. DirectStorage telemetry
// ---------------------------------------------------------------------------

const DS_ZLIB: u64 = 1;
const DS_BCPACK: u64 = 0xf << 1;
const DS_PAGE_DEST: u64 = 1 << 21;
const DS_MEM_SRC: u64 = 1 << 22;

static DS_REQS: AtomicU64 = AtomicU64::new(0);
static DS_BYTES: AtomicU64 = AtomicU64::new(0);
static DS_BCPACK_REQS: AtomicU64 = AtomicU64::new(0);
static DS_BCPACK_BYTES: AtomicU64 = AtomicU64::new(0);
static DS_ZLIB_REQS: AtomicU64 = AtomicU64::new(0);
static DS_PAGE_REQS: AtomicU64 = AtomicU64::new(0);
static DS_PAGE_BYTES: AtomicU64 = AtomicU64::new(0);
static DS_VA_REQS: AtomicU64 = AtomicU64::new(0);
static DS_VA_BYTES: AtomicU64 = AtomicU64::new(0);
static DS_MEM_SRC_REQS: AtomicU64 = AtomicU64::new(0);

/// Recent direct-VA writes from DirectStorage: `start_va -> end_va`.
fn ds_va_ranges() -> &'static Mutex<BTreeMap<u64, u64>> {
    static MAP: OnceLock<Mutex<BTreeMap<u64, u64>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(BTreeMap::new()))
}

pub fn record_dstorage(dest: u64, size: u64, options: u64) {
    if !on() {
        return;
    }
    DS_REQS.fetch_add(1, Ordering::Relaxed);
    DS_BYTES.fetch_add(size, Ordering::Relaxed);
    if options & DS_BCPACK != 0 {
        DS_BCPACK_REQS.fetch_add(1, Ordering::Relaxed);
        DS_BCPACK_BYTES.fetch_add(size, Ordering::Relaxed);
    }
    if options & DS_ZLIB != 0 {
        DS_ZLIB_REQS.fetch_add(1, Ordering::Relaxed);
    }
    if options & DS_MEM_SRC != 0 {
        DS_MEM_SRC_REQS.fetch_add(1, Ordering::Relaxed);
    }
    if options & DS_PAGE_DEST != 0 {
        DS_PAGE_REQS.fetch_add(1, Ordering::Relaxed);
        DS_PAGE_BYTES.fetch_add(size, Ordering::Relaxed);
    } else if dest != 0 && size != 0 {
        DS_VA_REQS.fetch_add(1, Ordering::Relaxed);
        DS_VA_BYTES.fetch_add(size, Ordering::Relaxed);
        let mut map = ds_va_ranges().lock().unwrap_or_else(|e| e.into_inner());
        if map.len() > 65_536 {
            map.clear();
        }
        let end = dest.saturating_add(size);
        map.entry(dest).and_modify(|e| *e = (*e).max(end)).or_insert(end);
    }
}

fn overlaps_ds_va(start: u64, size: u64) -> bool {
    let end = start.saturating_add(size);
    let map = ds_va_ranges().lock().unwrap_or_else(|e| e.into_inner());
    if let Some((&_k, &v)) = map.range(..=start).next_back()
        && v > start
    {
        return true;
    }
    if let Some((&k, _)) = map.range(start..end).next()
        && k < end
    {
        return true;
    }
    false
}

// ---------------------------------------------------------------------------
// 2. Texture refresh / immutability telemetry
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub(crate) enum TexPath {
    Watched,
    PartialHash,
    SoftHash,
    DirectHash,
}

#[derive(Default)]
struct TexStat {
    size: u64,
    watched_detiles: u32,
    hashes: u32,
    changes: u32,
    wasted_hash_bytes: u64,
    hash_us: u64,
    ds_hit: bool,
}

fn tex_stats() -> &'static Mutex<HashMap<u64, TexStat>> {
    static MAP: OnceLock<Mutex<HashMap<u64, TexStat>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn record_texture(start: u64, size: u64, path: TexPath, changed: bool, elapsed_us: u64) {
    if !on() {
        return;
    }
    let ds_hit = overlaps_ds_va(start, size);
    let mut map = tex_stats().lock().unwrap_or_else(|e| e.into_inner());
    let entry = map.entry(start).or_insert_with(|| TexStat {
        size,
        ds_hit,
        ..Default::default()
    });
    entry.size = entry.size.max(size);
    if ds_hit {
        entry.ds_hit = true;
    }
    match path {
        TexPath::Watched => {
            entry.watched_detiles = entry.watched_detiles.saturating_add(1);
            entry.changes = entry.changes.saturating_add(1);
            entry.hash_us = entry.hash_us.saturating_add(elapsed_us);
        }
        TexPath::PartialHash | TexPath::SoftHash | TexPath::DirectHash => {
            entry.hashes = entry.hashes.saturating_add(1);
            entry.hash_us = entry.hash_us.saturating_add(elapsed_us);
            if changed {
                entry.changes = entry.changes.saturating_add(1);
            } else {
                entry.wasted_hash_bytes = entry.wasted_hash_bytes.saturating_add(size);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 3. GPU -> CPU copy-back VA heatmap
// ---------------------------------------------------------------------------

#[derive(Default)]
struct BackStat {
    len: u64,
    wc: bool,
    card: bool,
    calls: u64,
    compared_bytes: u64,
    written_bytes: u64,
    elapsed_us: u64,
}

fn back_stats() -> &'static Mutex<HashMap<u64, BackStat>> {
    static MAP: OnceLock<Mutex<HashMap<u64, BackStat>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn record_copy_back(
    start: u64,
    len: u64,
    wc: bool,
    card: bool,
    compared_bytes: u64,
    written_bytes: u64,
    elapsed_us: u64,
) {
    if !on() {
        return;
    }
    let mut map = back_stats().lock().unwrap_or_else(|e| e.into_inner());
    let entry = map.entry(start).or_insert_with(|| BackStat {
        len,
        wc,
        card,
        ..Default::default()
    });
    entry.len = entry.len.max(len);
    entry.wc = wc;
    entry.card = card;
    entry.calls = entry.calls.saturating_add(1);
    entry.compared_bytes = entry.compared_bytes.saturating_add(compared_bytes);
    entry.written_bytes = entry.written_bytes.saturating_add(written_bytes);
    entry.elapsed_us = entry.elapsed_us.saturating_add(elapsed_us);
}

// ---------------------------------------------------------------------------
// 4. Giant cacheable buffer (174 MiB) 1 MiB offset heatmap
// ---------------------------------------------------------------------------

#[derive(Default)]
struct GiantBucket {
    calls: u64,
    cmp_bytes: u64,
    merged_bytes: u64,
}

fn giant_buckets() -> &'static Mutex<HashMap<u32, GiantBucket>> {
    static MAP: OnceLock<Mutex<HashMap<u32, GiantBucket>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn record_giant_back_piece(len: u64, wc: bool, lo: usize, hi: usize, merged: u64) {
    if !on() || wc || len < (100 << 20) {
        return;
    }
    let mb_idx = (lo >> 20) as u32;
    let mut map = giant_buckets().lock().unwrap_or_else(|e| e.into_inner());
    let entry = map.entry(mb_idx).or_default();
    entry.calls = entry.calls.saturating_add(1);
    entry.cmp_bytes = entry.cmp_bytes.saturating_add(hi.saturating_sub(lo) as u64);
    entry.merged_bytes = entry.merged_bytes.saturating_add(merged);
}

// ---------------------------------------------------------------------------
// 5. CPU -> GPU copy-up (Shadow::take_all) VA heatmap
// ---------------------------------------------------------------------------

#[derive(Default)]
struct UpStat {
    len: u64,
    wc: bool,
    card: bool,
    calls: u64,
    bytes: u64,
    elapsed_us: u64,
}

fn up_stats() -> &'static Mutex<HashMap<u64, UpStat>> {
    static MAP: OnceLock<Mutex<HashMap<u64, UpStat>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn record_copy_up(start: u64, len: u64, wc: bool, card: bool, bytes: u64, elapsed_us: u64) {
    if !on() || bytes == 0 {
        return;
    }
    let mut map = up_stats().lock().unwrap_or_else(|e| e.into_inner());
    let entry = map.entry(start).or_insert_with(|| UpStat {
        len,
        wc,
        card,
        ..Default::default()
    });
    entry.len = entry.len.max(len);
    entry.wc = wc;
    entry.card = card;
    entry.calls = entry.calls.saturating_add(1);
    entry.bytes = entry.bytes.saturating_add(bytes);
    entry.elapsed_us = entry.elapsed_us.saturating_add(elapsed_us);
}

/// Log large `XMemVirtualAlloc` calls with raw caller return addresses (resolved against guest image).
pub fn record_big_alloc(base: u64, size: u64, flags: u64, protect: u32) {
    if !on() || size < (32 << 20) {
        return;
    }
    let mut frames = [std::ptr::null_mut(); 8];
    let n = unsafe {
        windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace(
            1,
            frames.len() as u32,
            frames.as_mut_ptr(),
            std::ptr::null_mut(),
        )
    } as usize;
    let mut stack = String::new();
    for &f in &frames[..n] {
        let addr = f as u64;
        if let Some(rva) = to_guest_rva(addr) {
            stack.push_str(&format!(" GAME+{rva:#x}"));
        } else {
            stack.push_str(&format!(" {addr:#x}"));
        }
    }
    tracing::info!(
        target: "victory_gpu::host",
        "[LSD-XRAY][BIG-ALLOC] base={base:#012x} size={} MB flags={flags:#x} prot={protect:#x} stack=[{stack}]",
        size >> 20
    );
}

// ---------------------------------------------------------------------------
// Periodic reporter (called from host.rs frame-rate ticker; prints every 15s)
// ---------------------------------------------------------------------------

pub(crate) fn maybe_report() {
    if !on() {
        return;
    }
    static LAST: OnceLock<Mutex<Instant>> = OnceLock::new();
    let lock = LAST.get_or_init(|| Mutex::new(Instant::now()));
    {
        let mut last = lock.lock().unwrap_or_else(|e| e.into_inner());
        if last.elapsed() < Duration::from_secs(15) {
            return;
        }
        *last = Instant::now();
    }

    // 1. DirectStorage summary
    let ds_reqs = DS_REQS.load(Ordering::Relaxed);
    let ds_mb = DS_BYTES.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
    let ds_bc_reqs = DS_BCPACK_REQS.load(Ordering::Relaxed);
    let ds_bc_mb = DS_BCPACK_BYTES.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
    let ds_zlib = DS_ZLIB_REQS.load(Ordering::Relaxed);
    let ds_page_reqs = DS_PAGE_REQS.load(Ordering::Relaxed);
    let ds_page_mb = DS_PAGE_BYTES.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
    let ds_va_reqs = DS_VA_REQS.load(Ordering::Relaxed);
    let ds_va_mb = DS_VA_BYTES.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
    let ds_mem_src = DS_MEM_SRC_REQS.load(Ordering::Relaxed);

    tracing::info!(
        target: "victory_gpu::host",
        "[LSD-XRAY][DSTORAGE] reqs={ds_reqs} ({ds_mb:.1} MB) | bcpack={ds_bc_reqs} ({ds_bc_mb:.1} MB) zlib={ds_zlib} mem_src={ds_mem_src} | page_dest={ds_page_reqs} ({ds_page_mb:.1} MB) direct_va={ds_va_reqs} ({ds_va_mb:.1} MB)"
    );

    // 2. Texture immutability & wasted hash summary
    {
        let map = tex_stats().lock().unwrap_or_else(|e| e.into_inner());
        let total = map.len();
        let mut immut_01 = 0usize;
        let mut mip_23 = 0usize;
        let mut dyn_4p = 0usize;
        let mut ds_hits = 0usize;
        let mut total_hashes = 0u64;
        let mut total_changes = 0u64;
        let mut total_watched = 0u64;
        let mut wasted_bytes = 0u64;
        let mut total_us = 0u64;
        let mut top_dyn: Vec<(u64, u64, u32, u32, u64)> = Vec::new();
        for (&va, s) in map.iter() {
            if s.changes <= 1 {
                immut_01 += 1;
            } else if s.changes <= 3 {
                mip_23 += 1;
            } else {
                dyn_4p += 1;
                top_dyn.push((va, s.size, s.changes, s.hashes, s.hash_us));
            }
            if s.ds_hit {
                ds_hits += 1;
            }
            total_hashes += u64::from(s.hashes);
            total_changes += u64::from(s.changes);
            total_watched += u64::from(s.watched_detiles);
            wasted_bytes += s.wasted_hash_bytes;
            total_us += s.hash_us;
        }
        tracing::info!(
            target: "victory_gpu::host",
            "[LSD-XRAY][TEXTURES] unique={total} (immut<=1x:{immut_01}, mip2-3x:{mip_23}, dyn4+x:{dyn_4p}, ds_va_hit:{ds_hits}) | hashes={total_hashes} changes={total_changes} watched={total_watched} | wasted_hash={:.1} MB total_time={:.1} ms",
            wasted_bytes as f64 / (1024.0 * 1024.0),
            total_us as f64 / 1000.0
        );
        top_dyn.sort_by(|a, b| b.4.cmp(&a.4));
        if !top_dyn.is_empty() {
            let mut s = String::new();
            for (va, sz, chg, hsh, us) in top_dyn.iter().take(5) {
                s.push_str(&format!(
                    " {va:#x}({}KB chg={chg} hsh={hsh} {:.1}ms)",
                    sz >> 10,
                    *us as f64 / 1000.0
                ));
            }
            tracing::info!(target: "victory_gpu::host", "[LSD-XRAY][TEX-HOT-DYN]{s}");
        }
    }

    // 3. Copy-back Top-15 VA heatmap
    {
        let map = back_stats().lock().unwrap_or_else(|e| e.into_inner());
        let mut rows: Vec<(u64, u64, bool, bool, u64, u64, u64, u64)> = map
            .iter()
            .map(|(&va, s)| {
                (
                    va,
                    s.len,
                    s.wc,
                    s.card,
                    s.calls,
                    s.compared_bytes,
                    s.written_bytes,
                    s.elapsed_us,
                )
            })
            .collect();
        let total_us: u64 = rows.iter().map(|r| r.7).sum();
        let total_cmp: u64 = rows.iter().map(|r| r.5).sum();
        let total_wr: u64 = rows.iter().map(|r| r.6).sum();
        rows.sort_by(|a, b| b.7.cmp(&a.7).then_with(|| b.5.cmp(&a.5)));
        tracing::info!(
            target: "victory_gpu::host",
            "[LSD-XRAY][COPYBACK] buffers={} total_time={:.1} ms compared={:.1} MB merged_to_guest={:.1} MB",
            rows.len(),
            total_us as f64 / 1000.0,
            total_cmp as f64 / (1024.0 * 1024.0),
            total_wr as f64 / (1024.0 * 1024.0)
        );
        for (i, (va, len, wc, card, calls, cmp, wr, us)) in rows.iter().take(12).enumerate() {
            let kind = match (*wc, *card) {
                (true, true) => "WC+CARD",
                (true, false) => "WC+HOST",
                (false, true) => "CACH+CARD",
                (false, false) => "CACH+HOST",
            };
            tracing::info!(
                target: "victory_gpu::host",
                "[LSD-XRAY][BACK #{:02}] va={va:#012x} len={:>7} KB {kind:<9} calls={calls:<6} time={:>7.1} ms cmp={:>7.1} MB merged={:>6.1} MB",
                i + 1,
                len >> 10,
                *us as f64 / 1000.0,
                *cmp as f64 / (1024.0 * 1024.0),
                *wr as f64 / (1024.0 * 1024.0)
            );
        }
    }

    // 4. Giant buffer (>=100 MiB cacheable) 1 MiB offset breakdown
    {
        let map = giant_buckets().lock().unwrap_or_else(|e| e.into_inner());
        if !map.is_empty() {
            let mut rows: Vec<(u32, u64, u64, u64)> = map
                .iter()
                .map(|(&mb, b)| (mb, b.calls, b.cmp_bytes, b.merged_bytes))
                .collect();
            rows.sort_by(|a, b| b.2.cmp(&a.2));
            let mut top = String::new();
            for (mb, calls, cmp, mrg) in rows.iter().take(12) {
                top.push_str(&format!(
                    " +{mb}MB(c={calls} cmp={:.1}M mrg={:.1}M)",
                    *cmp as f64 / (1024.0 * 1024.0),
                    *mrg as f64 / (1024.0 * 1024.0)
                ));
            }
            tracing::info!(
                target: "victory_gpu::host",
                "[LSD-XRAY][GIANT-OFFSETS] active_1MB_buckets={}/{}{top}",
                rows.len(),
                rows.iter().map(|r| r.0).max().unwrap_or(0) + 1
            );
        }
    }

    // 5. CPU -> GPU copy-up Top-12 VA heatmap
    {
        let map = up_stats().lock().unwrap_or_else(|e| e.into_inner());
        let mut rows: Vec<(u64, u64, bool, bool, u64, u64, u64)> = map
            .iter()
            .map(|(&va, s)| (va, s.len, s.wc, s.card, s.calls, s.bytes, s.elapsed_us))
            .collect();
        let total_us: u64 = rows.iter().map(|r| r.6).sum();
        let total_mb: f64 = rows.iter().map(|r| r.5).sum::<u64>() as f64 / (1024.0 * 1024.0);
        rows.sort_by(|a, b| b.6.cmp(&a.6).then_with(|| b.5.cmp(&a.5)));
        tracing::info!(
            target: "victory_gpu::host",
            "[LSD-XRAY][COPYUP] buffers={} total_time={:.1} ms copied={:.1} MB",
            rows.len(),
            total_us as f64 / 1000.0,
            total_mb
        );
        for (i, (va, len, wc, card, calls, bytes, us)) in rows.iter().take(12).enumerate() {
            let kind = match (*wc, *card) {
                (true, true) => "WC+CARD",
                (true, false) => "WC+HOST",
                (false, true) => "CACH+CARD",
                (false, false) => "CACH+HOST",
            };
            tracing::info!(
                target: "victory_gpu::host",
                "[LSD-XRAY][UP   #{:02}] va={va:#012x} len={:>7} KB {kind:<9} calls={calls:<6} time={:>7.1} ms copied={:>7.1} MB",
                i + 1,
                len >> 10,
                *us as f64 / 1000.0,
                *bytes as f64 / (1024.0 * 1024.0)
            );
        }
    }

    // 6. Phase 1 RVA call-site summary (top 6 unique guest stacks per HLE tag)
    {
        let map = callsite_map().lock().unwrap_or_else(|e| e.into_inner());
        let mut by_tag: HashMap<&'static str, Vec<(&Vec<u64>, u64)>> = HashMap::new();
        for ((tag, rvas), &hits) in map.iter() {
            by_tag.entry(*tag).or_default().push((rvas, hits));
        }
        let mut tags: Vec<&'static str> = by_tag.keys().copied().collect();
        tags.sort_unstable();
        for tag in tags {
            let mut entries = by_tag.remove(tag).unwrap_or_default();
            entries.sort_by(|a, b| b.1.cmp(&a.1));
            for (i, (rvas, hits)) in entries.iter().take(6).enumerate() {
                let mut chain = String::new();
                for r in rvas.iter() {
                    if !chain.is_empty() {
                        chain.push_str(" <- ");
                    }
                    chain.push_str(&format!("+{r:#x}"));
                }
                tracing::info!(
                    target: "victory_gpu::host",
                    "[LSD-XRAY][RVA][{tag:<15}] #{:02} hits={hits:<6} {chain}",
                    i + 1
                );
            }
        }
    }
}
