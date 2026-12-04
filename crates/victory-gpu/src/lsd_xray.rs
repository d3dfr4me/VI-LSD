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
// Surgical GPU->CPU Readback Ground-Truth Probe (`VICTORY_LSD_READ_PROBE=1`)
// ---------------------------------------------------------------------------
// Arms `PAGE_GUARD` on guest pages just written by GPU copy-back (`land_card` /
// `land_back`). On first touch, Windows raises `STATUS_GUARD_PAGE_VIOLATION`
// and auto-clears `PAGE_GUARD`, preserving `PAGE_READONLY`/`PAGE_READWRITE`.
// Our VEH records the exact guest RVA (`RIP - GUEST_BASE`), access type
// (READ vs WRITE), and byte offset inside the buffer, giving ground truth on
// which GPU-written buffers the guest CPU *actually* reads.

pub fn read_probe_mode() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| {
        std::env::var("VICTORY_LSD_READ_PROBE")
            .ok()
            .and_then(|v| v.trim().parse::<u8>().ok())
            .unwrap_or(0)
    })
}

pub fn read_probe_on() -> bool {
    read_probe_mode() != 0
}

// ---------------------------------------------------------------------------
// Exact Game-Driven GPU->CPU Readback Pipeline (`VICTORY_LSD_EXACT_READBACK=1`)
// ---------------------------------------------------------------------------
// Ground truth from PAGE_GUARD read-probe + RAGE disassembly:
// 100% of GPU->CPU readbacks (13/13 buffers out of 804 GPU-written buffers)
// go through `grcBuffer::Lock` -> `ID3D12Resource::Map(sub, &D3D12_RANGE{0, sz})`
// (or `D3D12_HEAP_TYPE_READBACK`). Every other GPU-written card buffer is
// 100% GPU-only and never read by the CPU.
//
// Zero per-buffer metadata for GPU-only buffers; only the tiny set (~13-32)
// of verified readback ranges is tracked (< 1 KB RAM, ~15 ns lookup).

pub fn exact_readback_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LSD_EXACT_READBACK").is_some_and(|v| v != "0"))
}

/// Victory-LSD: snap sub-64KiB refreshes on never-GPU-written buffers to full
/// 64 KiB `watch::PAGE` boundaries so `copied.pages[p]` is recorded and static
/// level geometry / read-only buffers never re-watch or re-copy every frame.
pub fn page_snap_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LSD_PAGE_SNAP").is_some_and(|v| v != "0"))
}

// ---------------------------------------------------------------------------
// Direct Arena #2 (`stream05`, 0x0500000000..0x08ffffffff) Pipeline
// (`VICTORY_LSD_STREAM05=1`)
// ---------------------------------------------------------------------------
// Ground truth from alias-fault probe + disassembly of `game_scarlett_master.exe`:
// - Direct CPU writes to `0x05..0x08` = 0.
// - 100% of `BESIDE` invalidations (~37k/15s, ~4.3 GB/15s) came from CPU-only
//   C++ metadata writes in Arena #1 (`0x01..0x04`) sharing 64 KiB physical
//   pages with static streamed geometry (`GAME+0x4e9d2ae` `rmcDrawable::m_Flags`,
//   `GAME+0x4e9d821` `grmModel::m_Flags`, `GAME+0x4dd1d87` `pgRef::Release`).
// - Legitimate GPU-visible updates to `0x05..0x08` arrive ONLY via:
//   1. `XMemMapPhysicalPages` / `XMemMapPhysicalPagesScatter` (`title_memory_remapped`, `views_mapped`)
//   2. DirectStorage completions (`title_memory_written`)
//
// A 1 MiB lock-free `AtomicU32` per-64KiB-page generation table covers all
// 16 GiB of Arena #2 (`262,144` pages) with O(1) lookup, zero mutexes, zero
// `VirtualProtect`, and zero VEH page faults.

pub fn stream05_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LSD_STREAM05").is_some_and(|v| v != "0"))
}

pub(crate) const S05_BASE: usize = 0x05_0000_0000;
pub(crate) const S05_END: usize = 0x09_0000_0000;
const S05_PAGE_SHIFT: usize = 16; // 64 KiB
const S05_PAGES: usize = (S05_END - S05_BASE) >> S05_PAGE_SHIFT; // 262,144 pages = 1 MiB

static S05_EPOCH: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(2);

#[inline]
fn s05_gens() -> &'static [std::sync::atomic::AtomicU32] {
    static TABLE: OnceLock<Box<[std::sync::atomic::AtomicU32]>> = OnceLock::new();
    TABLE.get_or_init(|| {
        // Initialize every page to generation 1 so a fresh shadow (`copied.pages[p] == 0`)
        // always uploads once on first use, then stays clean until remapped/written.
        let mut v = Vec::with_capacity(S05_PAGES);
        for _ in 0..S05_PAGES {
            v.push(std::sync::atomic::AtomicU32::new(1));
        }
        v.into_boxed_slice()
    })
}

#[inline]
pub(crate) fn is_stream05(va: u64) -> bool {
    let a = va as usize;
    a >= S05_BASE && a < S05_END
}

/// Returns the current generation for an absolute 64 KiB page number (`va >> 16`)
/// inside Arena #2 (`0x05..0x08`).
#[inline]
pub(crate) fn s05_page_gen(abs_page: usize) -> u32 {
    let base_page = S05_BASE >> S05_PAGE_SHIFT;
    let idx = abs_page.wrapping_sub(base_page);
    if idx < S05_PAGES {
        s05_gens()[idx].load(Ordering::Acquire)
    } else {
        1
    }
}

/// Returns the maximum generation across `[start, end)` in Arena #2 (`0x05..0x08`).
#[inline]
pub(crate) fn s05_max_gen(start: usize, end: usize) -> u32 {
    let a = start.max(S05_BASE);
    let b = end.min(S05_END);
    if a >= b {
        return 1;
    }
    let gens = s05_gens();
    let first = (a - S05_BASE) >> S05_PAGE_SHIFT;
    let last = (b - 1 - S05_BASE) >> S05_PAGE_SHIFT;
    let mut mx = 1u32;
    for p in first..=last {
        let g = gens[p].load(Ordering::Acquire);
        if g > mx {
            mx = g;
        }
    }
    mx
}

/// Marks `[at, at + len)` dirty in Arena #2 (`0x05..0x08`) by stamping a fresh
/// monotonic generation on each affected 64 KiB page.
#[inline]
pub(crate) fn s05_mark_dirty(at: usize, len: usize) {
    if !stream05_on() || len == 0 {
        return;
    }
    let end = at.saturating_add(len);
    let a = at.max(S05_BASE);
    let b = end.min(S05_END);
    if a >= b {
        return;
    }
    let mut epoch = S05_EPOCH.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
    if epoch < 2 {
        // Avoid 0 ("never copied") and 1 ("initial") on wrap.
        epoch = S05_EPOCH.fetch_add(2, Ordering::AcqRel).wrapping_add(2);
    }
    let gens = s05_gens();
    let first = (a - S05_BASE) >> S05_PAGE_SHIFT;
    let last = (b - 1 - S05_BASE) >> S05_PAGE_SHIFT;
    for p in first..=last {
        gens[p].store(epoch, Ordering::Release);
    }
}

// ---------------------------------------------------------------------------
// Victory-LSD: Push-based dirty queue for `stream05` & `gfx09`
// (`VICTORY_LSD_PUSH_REFRESH=1`, default ON when `stream05` or `gfx09` is ON)
// ---------------------------------------------------------------------------
// Writers (`s05_mark_dirty`, `gfx09_mark_dirty`, `gfx09_quiet_unguard_page`)
// push dirty intervals here; `shadow::flush_lsd_push_dirty()` drains once per
// submission so clean `stream05` & `gfx09` shadows never emit `Step::Refresh`.

pub(crate) fn push_refresh_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        (stream05_on() || gfx09_on())
            && std::env::var_os("VICTORY_LSD_PUSH_REFRESH").is_none_or(|v| v != "0")
    })
}

static LSD_PUSH_HAS_DIRTY: AtomicBool = AtomicBool::new(false);
static LSD_PUSH_DIRTY: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

#[inline]
pub(crate) fn lsd_push_dirty(a: usize, b: usize) {
    if !push_refresh_on() || a >= b {
        return;
    }
    LSD_PUSH_DIRTY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((a, b));
    LSD_PUSH_HAS_DIRTY.store(true, Ordering::Release);
}

pub(crate) fn lsd_drain_push_dirty() -> Vec<(usize, usize)> {
    if !LSD_PUSH_HAS_DIRTY.swap(false, Ordering::AcqRel) {
        return Vec::new();
    }
    let mut raw = {
        let mut q = LSD_PUSH_DIRTY.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *q)
    };
    if raw.len() <= 1 {
        return raw;
    }
    raw.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(raw.len());
    for (a, b) in raw {
        if let Some(last) = merged.last_mut()
            && a <= last.1
        {
            last.1 = last.1.max(b);
        } else {
            merged.push((a, b));
        }
    }
    merged
}

/// Same as `s05_mark_dirty`, plus propagates DirectStorage writes made through
/// Arena #1 (`0x01..0x04`) physical-page aliases into their `0x05..0x08` views.
pub(crate) fn s05_mark_dirty_with_aliases(at: usize, len: usize) {
    if !stream05_on() || len == 0 {
        return;
    }
    s05_mark_dirty(at, len);
    let end = at.saturating_add(len);
    if at < S05_BASE && end > 0x01_0000_0000 {
        // Check physical-page aliases of any 64 KiB page in Arena #1.
        let mut cur = at & !0xffff;
        while cur < end {
            for alias in crate::inplace::pages_of(cur) {
                if alias >= S05_BASE && alias < S05_END {
                    s05_mark_dirty(alias, 1 << S05_PAGE_SHIFT);
                }
            }
            cur = cur.saturating_add(1 << S05_PAGE_SHIFT);
        }
    }
}

// ---------------------------------------------------------------------------
// Direct Arena #3/#4/#5/#6 (`gfx09`, 0x0900000000..0x09ffffffff) Pipeline
// (`VICTORY_LSD_GFX09=1`)
// ---------------------------------------------------------------------------
// Driven by `grcBufferLock::Unlock` (`GAME+0x4e8abd0`), `ID3D12Resource::Unmap`,
// and XMem/DirectStorage kernel write/remap hooks.
// A 256 KiB lock-free `AtomicU32` per-64KiB-page generation table covers all
// 4 GiB of `0x09..0x0a` (`65,536` pages) with O(1) lookup, zero mutexes, zero
// `VirtualProtect`, and zero `GetWriteWatch`.

pub fn gfx09_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LSD_GFX09").is_some_and(|v| v != "0"))
}

pub(crate) const GFX09_BASE: usize = 0x09_0000_0000;
pub(crate) const GFX09_END: usize = 0x0a_0000_0000;
const GFX09_PAGE_SHIFT: usize = 16; // 64 KiB
const GFX09_PAGES: usize = (GFX09_END - GFX09_BASE) >> GFX09_PAGE_SHIFT; // 65,536 pages = 256 KiB
const GFX09_4K_SHIFT: usize = 12; // 4 KiB
const GFX09_4K_PAGES: usize = (GFX09_END - GFX09_BASE) >> GFX09_4K_SHIFT; // 1,048,576 pages = 4 MiB

static GFX09_EPOCH: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x8000_0002);
// 0: unlock_calls, 1: unmap_calls, 2: kernel_calls, 3: dirty_pages
static GFX09_STATS: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

thread_local! {
    static TLS_UNLOCK_SUPPRESS_UNMAP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[inline]
pub(crate) fn gfx09_unlock_suppresses_unmap() -> bool {
    TLS_UNLOCK_SUPPRESS_UNMAP.with(|c| c.get())
}

#[inline]
fn gfx09_gens() -> &'static [std::sync::atomic::AtomicU32] {
    static TABLE: OnceLock<Box<[std::sync::atomic::AtomicU32]>> = OnceLock::new();
    TABLE.get_or_init(|| {
        // Initialize every 64 KiB page to 0 ("not yet proven Unlock/Unmap-managed"):
        // persistently-mapped or directly-written `gfx09` buffers (e.g. menu & Scaleform UI)
        // never call `Unlock`/`Unmap`, so they stay at 0 and remain on `watch.rs`.
        let mut v = Vec::with_capacity(GFX09_PAGES);
        for _ in 0..GFX09_PAGES {
            v.push(std::sync::atomic::AtomicU32::new(0));
        }
        v.into_boxed_slice()
    })
}

#[inline]
fn gfx09_4k_gens() -> &'static [std::sync::atomic::AtomicU32] {
    static TABLE: OnceLock<Box<[std::sync::atomic::AtomicU32]>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut v = Vec::with_capacity(GFX09_4K_PAGES);
        for _ in 0..GFX09_4K_PAGES {
            v.push(std::sync::atomic::AtomicU32::new(0));
        }
        v.into_boxed_slice()
    })
}

#[inline]
pub(crate) fn gfx09_4k_gen(abs_4k_page: usize) -> u32 {
    let base_page = GFX09_BASE >> GFX09_4K_SHIFT;
    let idx = abs_4k_page.wrapping_sub(base_page);
    if idx < GFX09_4K_PAGES {
        gfx09_4k_gens()[idx].load(Ordering::Acquire)
    } else {
        0
    }
}

#[inline]
pub(crate) fn is_gfx09(va: u64) -> bool {
    let a = va as usize;
    a >= GFX09_BASE && a < GFX09_END
}

#[inline]
pub(crate) fn gfx09_page_gen(abs_page: usize) -> u32 {
    let base_page = GFX09_BASE >> GFX09_PAGE_SHIFT;
    let idx = abs_page.wrapping_sub(base_page);
    if idx < GFX09_PAGES {
        gfx09_gens()[idx].load(Ordering::Acquire)
    } else {
        0
    }
}

/// Returns `true` iff every 4 KiB page in `[start, end)` lies in `gfx09` AND has
/// been proven `Unlock`/`Unmap`-managed (`4k_gen >= 0x8000_0002`, i.e. >= 2 writes).
#[inline]
pub(crate) fn gfx09_range_managed(start: usize, end: usize) -> bool {
    if !gfx09_on() || start < GFX09_BASE || end > GFX09_END || start >= end {
        return false;
    }
    let gens4k = gfx09_4k_gens();
    let first = (start - GFX09_BASE) >> GFX09_4K_SHIFT;
    let last = (end - 1 - GFX09_BASE) >> GFX09_4K_SHIFT;
    for sp in first..=last {
        if gens4k[sp].load(Ordering::Acquire) < 0x8000_0002 {
            return false;
        }
    }
    true
}

/// Returns `true` iff all 16 4 KiB pages inside the 64 KiB page `abs_64k_page`
/// are graduated `Unlock`/`Unmap`-managed.
#[inline]
pub(crate) fn gfx09_64k_all_managed(abs_64k_page: usize) -> bool {
    let start = abs_64k_page << GFX09_PAGE_SHIFT;
    gfx09_range_managed(start, start + (1 << GFX09_PAGE_SHIFT))
}

#[inline]
pub(crate) fn gfx09_max_gen(start: usize, end: usize) -> u32 {
    let a = start.max(GFX09_BASE);
    let b = end.min(GFX09_END);
    if a >= b {
        return 0;
    }
    let gens = gfx09_gens();
    let first = (a - GFX09_BASE) >> GFX09_PAGE_SHIFT;
    let last = (b - 1 - GFX09_BASE) >> GFX09_PAGE_SHIFT;
    let mut mx = 0u32;
    for p in first..=last {
        let g = gens[p].load(Ordering::Acquire);
        if g > mx {
            mx = g;
        }
    }
    mx
}

/// Marks `[at, at + len)` dirty in `0x09..0x0a` (`gfx09`).
/// `src`: 0 = Unlock, 1 = Unmap, 2 = kernel/remap.
/// State machine per 64 KiB page:
/// - `0`: never unlocked/unmapped (stays on `watch.rs`)
/// - `1`: seen 1 Unlock/Unmap (may be a one-shot init of a persistently-mapped UI buffer; stays on `watch.rs`)
/// - `>= 0x8000_0002`: seen 2+ Unlock/Unmap calls -> graduated to lock-free `gfx09` pipeline!
/// Kernel/remap (`src == 2`) only bumps already-graduated pages.
#[inline]
pub(crate) fn gfx09_mark_dirty(at: usize, len: usize, src: usize) {
    if !gfx09_on() || len == 0 {
        return;
    }
    let end = at.saturating_add(len);
    let a = at.max(GFX09_BASE);
    let b = end.min(GFX09_END);
    if a >= b {
        return;
    }
    crate::watch::gfx09_quiet_unguard_range(a, b - a);
    let mut epoch = GFX09_EPOCH.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
    if epoch < 0x8000_0002 {
        epoch = 0x8000_0002;
        GFX09_EPOCH.store(epoch, Ordering::Release);
    }
    let gens4k = gfx09_4k_gens();
    let first_4k = (a - GFX09_BASE) >> GFX09_4K_SHIFT;
    let last_4k = (b - 1 - GFX09_BASE) >> GFX09_4K_SHIFT;
    let mut marked = 0u64;
    if src < 2 {
        for sp in first_4k..=last_4k {
            let cur = gens4k[sp].load(Ordering::Acquire);
            if cur == 0 {
                // First write: mark as 1 (stays on watch.rs in case it's a one-shot startup init).
                let _ = gens4k[sp].compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire);
            } else {
                // 2nd+ write: graduate this 4 KiB page to lock-free pipeline and bump generation.
                gens4k[sp].store(epoch, Ordering::Release);
                marked += 1;
            }
        }
    } else {
        for sp in first_4k..=last_4k {
            if gens4k[sp].load(Ordering::Acquire) >= 0x8000_0002 {
                gens4k[sp].store(epoch, Ordering::Release);
                marked += 1;
            }
        }
    }
    if marked > 0 {
        if src < 3 {
            GFX09_STATS[src].fetch_add(1, Ordering::Relaxed);
        }
        GFX09_STATS[3].fetch_add(marked.div_ceil(16), Ordering::Relaxed);
        lsd_push_dirty(a, b);
    }
}

// ---------------------------------------------------------------------------
// Ground-Truth Write-Churn & Guest Writer Probe (`VICTORY_LSD_WRITE_PROBE=1`)
// ---------------------------------------------------------------------------
// Zero overhead when off. When ON:
// 1. In `watch.rs::guard()`, counts exact reasons `stream05` (0x05..0x09)
//    blocks are reported written (clean_fast, unsettled, beside, prot_uncovered,
//    foreign, left_alone, rests, newly_guarded, remapped).
// 2. In `watch.rs::on_write()`, captures top guest RIPs faulting `stream05`.
// 3. In `shadow.rs::copy_stale()`, counts `first` vs `again` pages/bytes for
//    `stream05`, and arms rate-limited `PAGE_GUARD` probes on hot `gfx09` and
//    `32b` (non-ring) buffers to capture their exact guest writer RIPs.

pub fn write_probe_mode() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| {
        std::env::var("VICTORY_LSD_WRITE_PROBE")
            .ok()
            .and_then(|v| v.trim().parse::<u8>().ok())
            .unwrap_or(0)
    })
}

pub fn write_probe_on() -> bool {
    write_probe_mode() != 0
}

// 0=clean_fast, 1=unsettled, 2=beside, 3=prot_clean, 4=prot_covered,
// 5=prot_uncovered, 6=foreign, 7=left_alone, 8=rests, 9=newly_guarded,
// 10=remapped_blocks, 11=views_mapped
static S05_GUARD_STAT: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];
// 0=first_pages, 1=again_pages, 2=window_calls, 3=buf_calls, 4=first_bytes, 5=again_bytes
static S05_STALE_STAT: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

#[inline]
pub(crate) fn s05_guard_add(idx: usize, n: u64) {
    if idx < S05_GUARD_STAT.len() {
        S05_GUARD_STAT[idx].fetch_add(n, Ordering::Relaxed);
    }
}

#[inline]
pub(crate) fn s05_stale_add(first_pages: u64, again_pages: u64, is_window: bool, bytes: u64) {
    S05_STALE_STAT[0].fetch_add(first_pages, Ordering::Relaxed);
    S05_STALE_STAT[1].fetch_add(again_pages, Ordering::Relaxed);
    S05_STALE_STAT[if is_window { 2 } else { 3 }].fetch_add(1, Ordering::Relaxed);
    if again_pages == 0 {
        S05_STALE_STAT[4].fetch_add(bytes, Ordering::Relaxed);
    } else {
        S05_STALE_STAT[5].fetch_add(bytes, Ordering::Relaxed);
    }
}

fn s05_fault_sites() -> &'static Mutex<HashMap<(u64, u64), (u64, u64)>> {
    static MAP: OnceLock<Mutex<HashMap<(u64, u64), (u64, u64)>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Called from `watch.rs::on_write` when `write_probe_on()` is true and a
/// write fault hits `0x05_0000_0000..0x09_0000_0000`.
pub(crate) fn record_s05_write_fault(rip: u64, fault_va: u64) {
    if !write_probe_on() {
        return;
    }
    let mut rva = to_guest_rva(rip).unwrap_or(0);
    let mut caller = 0u64;
    {
        use windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;
        let mut frames = [std::ptr::null_mut(); 6];
        let n = unsafe { RtlCaptureStackBackTrace(1, frames.len() as u32, frames.as_mut_ptr(), std::ptr::null_mut()) } as usize;
        for &f in &frames[..n] {
            if let Some(g) = to_guest_rva(f as u64) {
                if rva == 0 {
                    rva = g;
                } else if g != rva {
                    caller = g;
                    break;
                }
            }
        }
    }
    if let Ok(mut map) = s05_fault_sites().try_lock() {
        let e = map.entry((rva, caller)).or_insert((0, fault_va));
        e.0 = e.0.saturating_add(1);
    }
}

struct WriteProbeBuf {
    len: u64,
    arena: &'static str,
    armed_count: u32,
    last_arm_ms: u64,
    writes: HashMap<(u64, u64), (u64, u64)>, // (rva, caller) -> (hits, sample_off)
}

fn write_probe_table() -> &'static Mutex<BTreeMap<u64, WriteProbeBuf>> {
    static MAP: OnceLock<Mutex<BTreeMap<u64, WriteProbeBuf>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(BTreeMap::new()))
}

static WRITE_PROBE_VEH_INSTALLED: AtomicBool = AtomicBool::new(false);
static PROBED_32B_BASE: AtomicU64 = AtomicU64::new(0);
static PROBED_32B_END: AtomicU64 = AtomicU64::new(0);

fn write_probe_now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

fn ensure_write_probe_veh() {
    if WRITE_PROBE_VEH_INSTALLED.swap(true, Ordering::AcqRel) {
        return;
    }
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH,
        EXCEPTION_POINTERS, RtlCaptureStackBackTrace,
    };
    const STATUS_GUARD_PAGE_VIOLATION: i32 = 0x8000_0001u32 as i32;

    unsafe extern "system" fn on_write_guard(info: *mut EXCEPTION_POINTERS) -> i32 {
        let rec = unsafe { &*(*info).ExceptionRecord };
        if rec.ExceptionCode != STATUS_GUARD_PAGE_VIOLATION || rec.NumberParameters < 2 {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let access = rec.ExceptionInformation[0]; // 0=READ, 1=WRITE
        let fault_va = rec.ExceptionInformation[1] as u64;
        let rip = unsafe { (*(*info).ContextRecord).Rip };

        // Only handle guard faults in our probed title-GPU arenas (never thread stacks!).
        let b32 = PROBED_32B_BASE.load(Ordering::Relaxed);
        let e32 = PROBED_32B_END.load(Ordering::Relaxed);
        let in_probed_arena =
            (fault_va >= 0x09_0000_0000 && fault_va < 0x09_9880_0000) || (b32 != 0 && fault_va >= b32 && fault_va < e32);
        if !in_probed_arena {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        if access == 1
            && let Ok(mut map) = write_probe_table().try_lock()
            && let Some((&buf_start, entry)) = map.range_mut(..=fault_va).next_back()
            && fault_va < buf_start.saturating_add(entry.len)
        {
            let mut rva = to_guest_rva(rip);
            let mut caller = 0u64;
            let mut frames = [std::ptr::null_mut(); 6];
            let n = unsafe { RtlCaptureStackBackTrace(1, frames.len() as u32, frames.as_mut_ptr(), std::ptr::null_mut()) } as usize;
            for &f in &frames[..n] {
                if let Some(g) = to_guest_rva(f as u64) {
                    if rva.is_none() {
                        rva = Some(g);
                    } else if Some(g) != rva {
                        caller = g;
                        break;
                    }
                }
            }
            if let Some(g) = rva {
                let e = entry.writes.entry((g, caller)).or_insert((0, fault_va - buf_start));
                e.0 = e.0.saturating_add(1);
            }
        }
        // Always continue execution for guard faults we armed in probed GPU arenas.
        EXCEPTION_CONTINUE_EXECUTION
    }
    unsafe {
        AddVectoredExceptionHandler(1, Some(on_write_guard));
    }
}

/// Rate-limited `PAGE_GUARD` write probe for `gfx09` and `32b` (non-ring) buffers.
pub(crate) fn arm_write_probe(buf_start: u64, buf_len: u64, copy_from: usize, copy_to: usize, arena: &'static str) {
    if write_probe_mode() < 2 || copy_from >= copy_to {
        return;
    }
    if arena == "32b" && PROBED_32B_BASE.load(Ordering::Relaxed) == 0 {
        PROBED_32B_BASE.store(buf_start, Ordering::Relaxed);
        PROBED_32B_END.store(buf_start.saturating_add(buf_len), Ordering::Relaxed);
    }
    ensure_write_probe_veh();
    let now = write_probe_now_ms();
    let should_arm = {
        let Ok(mut map) = write_probe_table().try_lock() else {
            return;
        };
        let e = map.entry(buf_start).or_insert_with(|| WriteProbeBuf {
            len: buf_len,
            arena,
            armed_count: 0,
            last_arm_ms: 0,
            writes: HashMap::new(),
        });
        if e.armed_count >= 12 || now.saturating_sub(e.last_arm_ms) < 2000 {
            false
        } else {
            e.armed_count += 1;
            e.last_arm_ms = now;
            true
        }
    };
    if !should_arm {
        return;
    }
    // Arm PAGE_GUARD on just the first 4 KiB page of the copied range.
    let page = (copy_from & !0xfff) as *const std::ffi::c_void;
    unsafe {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_READWRITE, VirtualProtect, VirtualQuery,
        };
        let mut mbi: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
        if VirtualQuery(page, &mut mbi, std::mem::size_of_val(&mbi)) != 0
            && mbi.State == MEM_COMMIT
            && (mbi.Protect & PAGE_GUARD) == 0
            && (mbi.Protect & 0xff) == PAGE_READWRITE
        {
            let mut old = 0u32;
            VirtualProtect(page, 4096, mbi.Protect | PAGE_GUARD, &mut old);
        }
    }
}

static READBACK_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static READBACK_GEN: AtomicU64 = AtomicU64::new(0);
static READBACK_REG_LOGS: AtomicU64 = AtomicU64::new(0);
static READBACK_SKIPPED: AtomicU64 = AtomicU64::new(0);
static READBACK_ALLOWED: AtomicU64 = AtomicU64::new(0);

struct ReadbackState {
    ranges: Vec<(u64, u64)>,
    snapshot: std::sync::Arc<[(u64, u64)]>,
}

fn readback_state() -> &'static std::sync::RwLock<ReadbackState> {
    static STATE: OnceLock<std::sync::RwLock<ReadbackState>> = OnceLock::new();
    STATE.get_or_init(|| {
        std::sync::RwLock::new(ReadbackState {
            ranges: Vec::new(),
            snapshot: std::sync::Arc::from([]),
        })
    })
}

thread_local! {
    static READBACK_TLS: std::cell::RefCell<(u64, std::sync::Arc<[(u64, u64)]>)> =
        std::cell::RefCell::new((u64::MAX, std::sync::Arc::from([])));
}

#[inline]
fn with_readback_snapshot<F: FnOnce(&[(u64, u64)]) -> bool>(f: F) -> bool {
    let epoch = READBACK_GEN.load(Ordering::Acquire);
    READBACK_TLS.with(|cell| {
        let mut cache = cell.borrow_mut();
        if cache.0 != epoch {
            let r = readback_state().read().unwrap_or_else(|e| e.into_inner());
            cache.1 = std::sync::Arc::clone(&r.snapshot);
            cache.0 = READBACK_GEN.load(Ordering::Acquire);
        }
        f(&cache.1)
    })
}

/// Binary-search check on sorted, disjoint intervals: is `[start, end)` fully covered?
#[inline]
fn intervals_cover(r: &[(u64, u64)], start: u64, end: u64) -> bool {
    let idx = r.partition_point(|&(s, _)| s <= start);
    idx > 0 && r[idx - 1].1 >= end
}

/// Binary-search check on sorted, disjoint intervals: does `[start, end)` overlap any interval?
#[inline]
fn intervals_overlap(r: &[(u64, u64)], start: u64, end: u64) -> bool {
    let idx = r.partition_point(|&(_, e)| e <= start);
    idx < r.len() && r[idx].0 < end
}

fn intervals_insert(ranges: &mut Vec<(u64, u64)>, start: u64, end: u64) -> bool {
    if intervals_cover(ranges, start, end) {
        return false;
    }
    let lo = ranges.partition_point(|&(_, e)| e < start);
    let hi = ranges.partition_point(|&(s, _)| s <= end);
    if lo == hi {
        ranges.insert(lo, (start, end));
    } else {
        let merged_start = start.min(ranges[lo].0);
        let merged_end = end.max(ranges[hi - 1].1);
        ranges[lo] = (merged_start, merged_end);
        if lo + 1 < hi {
            ranges.drain(lo + 1..hi);
        }
    }
    true
}

fn intervals_remove(ranges: &mut Vec<(u64, u64)>, start: u64, end: u64) -> bool {
    let lo = ranges.partition_point(|&(_, e)| e <= start);
    let hi = ranges.partition_point(|&(s, _)| s < end);
    if lo == hi {
        return false;
    }
    let left = (ranges[lo].0 < start).then_some((ranges[lo].0, start));
    let right = (ranges[hi - 1].1 > end).then_some((end, ranges[hi - 1].1));
    match (left, right) {
        (None, None) => {
            ranges.drain(lo..hi);
        }
        (Some(only), None) | (None, Some(only)) => {
            ranges[lo] = only;
            if lo + 1 < hi {
                ranges.drain(lo + 1..hi);
            }
        }
        (Some(l), Some(r)) => {
            if hi - lo == 1 {
                ranges[lo] = l;
                ranges.insert(lo + 1, r);
            } else {
                ranges[lo] = l;
                ranges[lo + 1] = r;
                if lo + 2 < hi {
                    ranges.drain(lo + 2..hi);
                }
            }
        }
    }
    true
}

/// Register a guest VA range `[start, start + len)` that the title explicitly
/// declared for CPU readback (`ID3D12Resource::Map` with non-empty read range
/// or `D3D12_HEAP_TYPE_READBACK`).
pub(crate) fn register_readback_range(start: u64, len: u64, source: &'static str) {
    if !exact_readback_on() || start == 0 || len == 0 {
        return;
    }
    let end = start.saturating_add(len);
    if READBACK_COUNT.load(Ordering::Acquire) > 0
        && with_readback_snapshot(|r| intervals_cover(r, start, end))
    {
        return;
    }
    let count = {
        let mut w = readback_state().write().unwrap_or_else(|e| e.into_inner());
        if !intervals_insert(&mut w.ranges, start, end) {
            return;
        }
        w.snapshot = std::sync::Arc::from(w.ranges.as_slice());
        let count = w.ranges.len();
        READBACK_COUNT.store(count, Ordering::Release);
        READBACK_GEN.fetch_add(1, Ordering::Release);
        count
    };
    let n = READBACK_REG_LOGS.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 16 || n.is_power_of_two() {
        tracing::info!(
            target: "victory_gpu::host",
            "[LSD-READBACK] registered {source}: va={start:#012x} len={}KB (total_ranges={count}, reg#{n})",
            len >> 10,
        );
    } else {
        tracing::debug!(
            target: "victory_gpu::host",
            "[LSD-READBACK] registered {source}: va={start:#012x} len={}KB (total_ranges={count})",
            len >> 10,
        );
    }
}

/// Unregister a guest VA range `[start, start + len)` when its backing
/// readback `Resource` is released so freed VAs do not leak or cause stale
/// readback false positives when reused.
pub(crate) fn unregister_readback_range(start: u64, len: u64) {
    if READBACK_COUNT.load(Ordering::Acquire) == 0 || start == 0 || len == 0 {
        return;
    }
    let end = start.saturating_add(len);
    if !with_readback_snapshot(|r| intervals_overlap(r, start, end)) {
        return;
    }
    let mut w = readback_state().write().unwrap_or_else(|e| e.into_inner());
    if !intervals_remove(&mut w.ranges, start, end) {
        return;
    }
    w.snapshot = std::sync::Arc::from(w.ranges.as_slice());
    READBACK_COUNT.store(w.ranges.len(), Ordering::Release);
    READBACK_GEN.fetch_add(1, Ordering::Release);
}

/// Returns `true` if `[start, start + len)` overlaps any registered CPU-readback range.
#[inline]
pub(crate) fn overlaps_readback(start: u64, len: u64) -> bool {
    if READBACK_COUNT.load(Ordering::Acquire) == 0 || len == 0 {
        return false;
    }
    let end = start.saturating_add(len);
    with_readback_snapshot(|r| intervals_overlap(r, start, end))
}

/// Returns `true` if the entire buffer `[start, start + len)` is covered by a
/// registered CPU-readback range (`D3D12_HEAP_TYPE_READBACK` or `grcReadbackBuffer`).
/// Dedicated readback buffers bypass `Card` VRAM and use cached L0 `shared_buffer`
/// directly for zero-wait GPU->CPU DMA (no GPU compare shader or 2nd fetch round-trip).
#[inline]
pub(crate) fn covers_readback(start: u64, len: u64) -> bool {
    if READBACK_COUNT.load(Ordering::Acquire) == 0 || len == 0 {
        return false;
    }
    let end = start.saturating_add(len);
    with_readback_snapshot(|r| intervals_cover(r, start, end))
}

#[inline]
pub(crate) fn note_readback_decision(allowed: bool) {
    if allowed {
        READBACK_ALLOWED.fetch_add(1, Ordering::Relaxed);
    } else {
        READBACK_SKIPPED.fetch_add(1, Ordering::Relaxed);
    }
    static LAST: OnceLock<Mutex<Instant>> = OnceLock::new();
    let lock = LAST.get_or_init(|| Mutex::new(Instant::now()));
    if let Ok(mut last) = lock.try_lock()
        && last.elapsed() >= Duration::from_secs(15)
    {
        *last = Instant::now();
        let ranges = READBACK_COUNT.load(Ordering::Relaxed);
        let skip = READBACK_SKIPPED.load(Ordering::Relaxed);
        let allow = READBACK_ALLOWED.load(Ordering::Relaxed);
        tracing::info!(
            target: "victory_gpu::host",
            "[LSD-READBACK] ranges={ranges} | gpu_writes: skipped={skip} allowed={allow}"
        );
    }
}

static ORIG_GRC_BUF_LOCK: AtomicU64 = AtomicU64::new(0);
static ORIG_GRC_READBACK_COPY: AtomicU64 = AtomicU64::new(0);
static ORIG_GRC_BUF_UNLOCK: AtomicU64 = AtomicU64::new(0);

#[inline]
unsafe fn register_grc_buffer(buf: *const u8, source: &'static str) {
    if buf.is_null() {
        return;
    }
    // Layout verified from `game_scarlett_master.exe` +0x51216a3..+0x5121723:
    //   [buf + 0x08] u32: element count
    //   [buf + 0x0c] u16: stride (bits 0..11, mask 0xfff)
    //   [buf + 0x10] u16: flags (0x2040 => add [buf+0x14] offset)
    //   [buf + 0x14] u32: optional offset
    //   [buf + 0x38] u64: guest VA
    let count = unsafe { *(buf.add(0x08) as *const u32) };
    let stride = unsafe { (*(buf.add(0x0c) as *const u16) & 0xfff) as u32 };
    let len = (count as u64).saturating_mul(stride as u64);
    let flags = unsafe { *(buf.add(0x10) as *const u16) };
    let base_va = unsafe { *(buf.add(0x38) as *const u64) };
    let extra = if (flags & 0x2040) != 0 {
        unsafe { *(buf.add(0x14) as *const u32) as u64 }
    } else {
        0
    };
    let va = base_va.saturating_add(extra);
    if va != 0 && len > 0 {
        register_readback_range(va, len, source);
    }
}

extern "C" fn lsd_grc_buf_lock_hook(lock: *mut u8) -> u8 {
    let orig_addr = ORIG_GRC_BUF_LOCK.load(Ordering::Relaxed) as usize;
    let orig: extern "C" fn(*mut u8) -> u8 = unsafe { std::mem::transmute(orig_addr) };
    let ok = orig(lock);
    if ok != 0 && !lock.is_null() {
        // [lock + 0x3c] == m_ReadOnly (1 for CPU readback lock)
        let read_only = unsafe { *lock.add(0x3c) };
        if read_only != 0 {
            let va = unsafe { *(lock as *const u64) };
            let len = unsafe { *(lock.add(0x18) as *const u32) } as u64;
            if va != 0 && len > 0 {
                register_readback_range(va, len, "GRC_LOCK_READ");
            }
        }
    }
    ok
}

extern "C" fn lsd_grc_readback_copy_hook(rb: *const u8, cmd_list: usize) {
    if !rb.is_null() {
        // Register the active grcBuffer* slot BEFORE Frame 0 submits to GPU!
        // `rb` holds up to 8 `grcBuffer*` pointers at [rb + slot*8]; slot index at [rb + 0x50] & 7.
        let slot = (unsafe { *(rb.add(0x50) as *const u32) } & 7) as usize;
        let buf = unsafe { *(rb.add(slot * 8) as *const *const u8) };
        unsafe { register_grc_buffer(buf, "GRC_RB_COPY") };
    }
    let orig_addr = ORIG_GRC_READBACK_COPY.load(Ordering::Relaxed) as usize;
    let orig: extern "C" fn(*const u8, usize) = unsafe { std::mem::transmute(orig_addr) };
    orig(rb, cmd_list);
}

extern "C" fn lsd_grc_buf_unlock_hook(lock: *mut u8) {
    let mut suppress_unmap = false;
    if !lock.is_null() {
        // [lock + 0x3c] == grcLockFlags bitmask: bit 0 (0x1) = grcsRead, bit 1 (0x2) = grcsWrite.
        // Note: `0x5` (0x1 | 0x4) at 0x3a0138e is a persistently-locked vertex ring (writes while
        // locked and only unlocks on wrap), so it MUST stay on `GetWriteWatch` (`is_read_only = true`).
        let lock_flags = unsafe { *lock.add(0x3c) };
        let is_read_only = (lock_flags & 1) != 0 && (lock_flags & 2) == 0;
        let va = unsafe { *(lock as *const u64) };
        let len = unsafe { *(lock.add(0x18) as *const u32) } as u64;
        if is_read_only {
            if exact_readback_on() && va != 0 && len > 0 {
                register_readback_range(va, len, "GRC_UNLOCK_READ");
            }
            // Read-only lock: `Unlock` passes NULL pWrittenRange to `Unmap`, which
            // must NOT be treated as a full-resource write!
            suppress_unmap = true;
        } else if gfx09_on() {
            // Mark/graduate strictly interior 4 KiB pages fully owned by this buffer
            // regardless of `m_Resource`, because `ID3D12Resource::Unmap` does not see
            // sub-buffers whose parent resource has `r.data() == NULL` or different VA.
            // Keep `suppress_unmap = false` so `Unmap` still handles small `< 4 KiB` buffers.
            if va != 0 && len > 0 {
                let lo = (va as usize).next_multiple_of(4096);
                let hi = (va as usize).saturating_add(len as usize) & !4095;
                if hi > lo {
                    gfx09_mark_dirty(lo, hi - lo, 0);
                }
            }
            suppress_unmap = false;
        }
    }
    let prev = TLS_UNLOCK_SUPPRESS_UNMAP.with(|c| {
        let p = c.get();
        c.set(suppress_unmap);
        p
    });
    let orig_addr = ORIG_GRC_BUF_UNLOCK.load(Ordering::Relaxed) as usize;
    let orig: extern "C" fn(*mut u8) = unsafe { std::mem::transmute(orig_addr) };
    orig(lock);
    TLS_UNLOCK_SUPPRESS_UNMAP.with(|c| c.set(prev));
}

fn install_readback_hooks(base: u64, size: u64) {
    const RVA_LOCK: u64 = 0x5121690;
    const RVA_COPY: u64 = 0x53f1950;
    const RVA_UNLOCK: u64 = 0x4e8abd0;
    const RVA_UNLOCK_ORIG: u64 = 0x4e8abe0;
    const LOCK_PROLOGUE: [u8; 12] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53];
    const COPY_PROLOGUE: [u8; 12] = [0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x28, 0x8b, 0x71, 0x50];
    const UNLOCK_THUNK: [u8; 16] = [
        0xe9, 0x0b, 0x00, 0x00, 0x00, 0xcc, 0xcc, 0xcc,
        0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
    ];
    // 0x4e8abe0: mov r8, rcx; mov rcx, [rcx+0x10]; test rcx, rcx; jne +1; ret
    const UNLOCK_ORIG_PROLOGUE: [u8; 13] = [
        0x49, 0x89, 0xc8, 0x48, 0x8b, 0x49, 0x10, 0x48, 0x85, 0xc9, 0x75, 0x01, 0xc3,
    ];
    if size <= RVA_COPY + 16 {
        return;
    }
    unsafe {
        use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualProtect,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;

        let p_lock = (base + RVA_LOCK) as *mut u8;
        let p_copy = (base + RVA_COPY) as *mut u8;
        let p_unlock = (base + RVA_UNLOCK) as *mut u8;
        let p_unlock_orig = (base + RVA_UNLOCK_ORIG) as *mut u8;

        let ok_lock = std::slice::from_raw_parts(p_lock, 12) == LOCK_PROLOGUE;
        let ok_copy = std::slice::from_raw_parts(p_copy, 12) == COPY_PROLOGUE;
        let ok_unlock = std::slice::from_raw_parts(p_unlock, 16) == UNLOCK_THUNK;
        let ok_unlock_orig = std::slice::from_raw_parts(p_unlock_orig, 13) == UNLOCK_ORIG_PROLOGUE;
        if !ok_lock || !ok_copy || !ok_unlock || !ok_unlock_orig {
            tracing::warn!(
                target: "victory_gpu::host",
                "[LSD-READBACK] prologue mismatch (lock={ok_lock} copy={ok_copy} unlock={ok_unlock} unlock_orig={ok_unlock_orig}), skipping RAGE hooks"
            );
            return;
        }

        // Allocate one 4 KiB RWX trampoline page for the 3 prologue-stolen hooks.
        let tramp = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as *mut u8;
        if tramp.is_null() {
            tracing::warn!(target: "victory_gpu::host", "[LSD-READBACK] VirtualAlloc trampoline failed");
            return;
        }
        let write_jmp = |dst: *mut u8, target: u64| {
            dst.write(0x48);
            dst.add(1).write(0xb8);
            std::ptr::copy_nonoverlapping(target.to_le_bytes().as_ptr(), dst.add(2), 8);
            dst.add(10).write(0xff);
            dst.add(11).write(0xe0);
        };
        // Trampoline 0 (offset 0x00): LOCK_PROLOGUE (12B) + jmp (base + RVA_LOCK + 12)
        std::ptr::copy_nonoverlapping(LOCK_PROLOGUE.as_ptr(), tramp, 12);
        write_jmp(tramp.add(12), base + RVA_LOCK + 12);
        // Trampoline 1 (offset 0x40): COPY_PROLOGUE (12B) + jmp (base + RVA_COPY + 12)
        std::ptr::copy_nonoverlapping(COPY_PROLOGUE.as_ptr(), tramp.add(0x40), 12);
        write_jmp(tramp.add(0x40 + 12), base + RVA_COPY + 12);
        // Trampoline 2 (offset 0x80): UNLOCK_ORIG_PROLOGUE (13B) + jmp (base + RVA_UNLOCK_ORIG + 13)
        std::ptr::copy_nonoverlapping(UNLOCK_ORIG_PROLOGUE.as_ptr(), tramp.add(0x80), 13);
        write_jmp(tramp.add(0x80 + 13), base + RVA_UNLOCK_ORIG + 13);
        FlushInstructionCache(GetCurrentProcess(), tramp.cast(), 256);

        ORIG_GRC_BUF_LOCK.store(tramp as u64, Ordering::Release);
        ORIG_GRC_READBACK_COPY.store(tramp.add(0x40) as u64, Ordering::Release);
        ORIG_GRC_BUF_UNLOCK.store(tramp.add(0x80) as u64, Ordering::Release);

        let patch12 = |dst: *mut u8, target: usize| -> bool {
            let mut old = 0u32;
            if VirtualProtect(dst.cast(), 12, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
                return false;
            }
            write_jmp(dst, target as u64);
            let mut tmp = 0u32;
            VirtualProtect(dst.cast(), 12, old, &mut tmp);
            FlushInstructionCache(GetCurrentProcess(), dst.cast(), 12);
            true
        };

        let a = patch12(p_lock, lsd_grc_buf_lock_hook as *const () as usize);
        let b = patch12(p_copy, lsd_grc_readback_copy_hook as *const () as usize);
        let c = patch12(p_unlock, lsd_grc_buf_unlock_hook as *const () as usize);
        // Redirect direct callers of 0x4e8abe0 -> 0x4e8abd0 (`jmp -0x15` = e9 eb ff ff ff)
        let d = {
            let mut old = 0u32;
            if VirtualProtect(p_unlock_orig.cast(), 5, PAGE_EXECUTE_READWRITE, &mut old) != 0 {
                let rel_jmp: [u8; 5] = [0xe9, 0xeb, 0xff, 0xff, 0xff];
                std::ptr::copy_nonoverlapping(rel_jmp.as_ptr(), p_unlock_orig, 5);
                let mut tmp = 0u32;
                VirtualProtect(p_unlock_orig.cast(), 5, old, &mut tmp);
                FlushInstructionCache(GetCurrentProcess(), p_unlock_orig.cast(), 5);
                true
            } else {
                false
            }
        };
        tracing::info!(
            target: "victory_gpu::host",
            "[LSD-READBACK] installed RAGE readback hooks (lock={a} copy={b} unlock={c} unlock_orig={d}) at +0x5121690, +0x53f1950, +0x4e8abd0/+0x4e8abe0"
        );
    }
}

#[derive(Default)]
struct ReadProbeEntry {
    len: u64,
    wc: bool,
    card: bool,
    armed: u32,
    merges: u64,
    merged_bytes: u64,
    guest_reads: u64,
    guest_writes: u64,
    host_clears: u64,
    first_read_rva: u64,
    first_read_off: u64,
    first_read_caller: u64,
    first_write_rva: u64,
}

fn probe_table() -> &'static Mutex<BTreeMap<u64, ReadProbeEntry>> {
    static MAP: OnceLock<Mutex<BTreeMap<u64, ReadProbeEntry>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(BTreeMap::new()))
}

static PROBE_VEH_INSTALLED: AtomicBool = AtomicBool::new(false);

fn ensure_read_probe_veh() {
    if PROBE_VEH_INSTALLED.swap(true, Ordering::AcqRel) {
        return;
    }
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH,
        EXCEPTION_POINTERS, RtlCaptureStackBackTrace,
    };
    const STATUS_GUARD_PAGE_VIOLATION: i32 = 0x8000_0001u32 as i32;

    unsafe extern "system" fn on_guard_probe(info: *mut EXCEPTION_POINTERS) -> i32 {
        let rec = unsafe { &*(*info).ExceptionRecord };
        if rec.ExceptionCode != STATUS_GUARD_PAGE_VIOLATION || rec.NumberParameters < 2 {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let access = rec.ExceptionInformation[0]; // 0 = READ, 1 = WRITE
        let fault_va = rec.ExceptionInformation[1] as u64;
        let rip = unsafe { (*(*info).ContextRecord).Rip };

        // Determine if this fault is from guest game code (direct RIP or caller of memcpy/memmove).
        let mut guest_rva = to_guest_rva(rip);
        let mut caller_rva = 0u64;
        if guest_rva.is_none() {
            let mut frames = [std::ptr::null_mut(); 6];
            let n = unsafe { RtlCaptureStackBackTrace(1, frames.len() as u32, frames.as_mut_ptr(), std::ptr::null_mut()) } as usize;
            for &f in &frames[..n] {
                if let Some(rva) = to_guest_rva(f as u64) {
                    if guest_rva.is_none() {
                        guest_rva = Some(rva);
                    } else {
                        caller_rva = rva;
                        break;
                    }
                }
            }
        } else {
            let mut frames = [std::ptr::null_mut(); 5];
            let n = unsafe { RtlCaptureStackBackTrace(1, frames.len() as u32, frames.as_mut_ptr(), std::ptr::null_mut()) } as usize;
            let first = guest_rva.unwrap();
            for &f in &frames[..n] {
                if let Some(rva) = to_guest_rva(f as u64)
                    && rva != first
                {
                    caller_rva = rva;
                    break;
                }
            }
        }

        if let Ok(mut map) = probe_table().try_lock() {
            if let Some((&buf_start, entry)) = map.range_mut(..=fault_va).next_back()
                && fault_va < buf_start.saturating_add(entry.len)
            {
                if let Some(rva) = guest_rva {
                    if access == 0 {
                        let first = entry.guest_reads == 0;
                        entry.guest_reads = entry.guest_reads.saturating_add(1);
                        if first {
                            entry.first_read_rva = rva;
                            entry.first_read_off = fault_va - buf_start;
                            entry.first_read_caller = caller_rva;
                            let kind = match (entry.wc, entry.card) {
                                (true, true) => "WC+CARD",
                                (true, false) => "WC+HOST",
                                (false, true) => "CACH+CARD",
                                (false, false) => "CACH+HOST",
                            };
                            tracing::info!(
                                target: "victory_gpu::host",
                                "[LSD-READ-PROBE][GUEST-READ] buf={buf_start:#012x} len={}KB {kind} off={:#x} (va={fault_va:#012x}) rip=GAME+{rva:#x} caller=GAME+{caller_rva:#x}",
                                entry.len >> 10,
                                fault_va - buf_start,
                            );
                        }
                    } else {
                        entry.guest_writes = entry.guest_writes.saturating_add(1);
                        if entry.first_write_rva == 0 {
                            entry.first_write_rva = rva;
                        }
                    }
                } else {
                    entry.host_clears = entry.host_clears.saturating_add(1);
                }
            }
        }
        EXCEPTION_CONTINUE_EXECUTION
    }

    unsafe {
        AddVectoredExceptionHandler(1, Some(on_guard_probe));
    }
    tracing::info!(target: "victory_gpu::host", "[LSD-READ-PROBE] installed PAGE_GUARD VEH");
}

/// Called right after GPU copy-back merges bytes into guest `[write_va, write_va + write_len)`.
pub(crate) fn arm_read_probe(buf_start: u64, buf_len: u64, wc: bool, card: bool, write_va: u64, write_len: u64, merged: u64) {
    let mode = read_probe_mode();
    if mode == 0 || merged == 0 || write_len == 0 {
        return;
    }
    // Mode 2: focus exclusively on `WC+CARD < 16 KB` buffers with high re-arm budget
    // so host clears (`hclr`) can never mask a guest CPU read.
    if mode == 2 && (!wc || !card || buf_len >= 16 * 1024) {
        return;
    }
    ensure_read_probe_veh();
    let max_arms = if mode == 2 { 512 } else { 8 };
    let should_arm = {
        let mut map = probe_table().lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(buf_start).or_insert_with(|| ReadProbeEntry {
            len: buf_len,
            wc,
            card,
            ..Default::default()
        });
        entry.len = entry.len.max(buf_len);
        entry.wc = wc;
        entry.card = card;
        entry.merges = entry.merges.saturating_add(1);
        entry.merged_bytes = entry.merged_bytes.saturating_add(merged);
        if entry.guest_reads == 0 && entry.armed < max_arms {
            entry.armed += 1;
            true
        } else {
            false
        }
    };
    if !should_arm {
        return;
    }
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_READONLY, PAGE_READWRITE,
        VirtualProtect, VirtualQuery,
    };
    let page_start = write_va & !0xfff;
    let page_end = (write_va.saturating_add(write_len.min(64 * 1024)).saturating_add(0xfff)) & !0xfff;
    let mut cur = page_start;
    while cur < page_end {
        let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let q = unsafe { VirtualQuery(cur as *const _, &mut mbi, std::mem::size_of_val(&mbi)) };
        if q == 0 || mbi.State != MEM_COMMIT {
            break;
        }
        let region_end = (mbi.BaseAddress as u64).saturating_add(mbi.RegionSize as u64);
        let step_end = page_end.min(region_end);
        let base_prot = mbi.Protect & !PAGE_GUARD;
        if (mbi.Protect & PAGE_GUARD) == 0 && (base_prot == PAGE_READWRITE || base_prot == PAGE_READONLY) {
            let mut old = 0u32;
            unsafe {
                VirtualProtect(
                    cur as *const _,
                    (step_end - cur) as usize,
                    mbi.Protect | PAGE_GUARD,
                    &mut old,
                );
            }
        }
        cur = step_end;
    }
}

fn report_read_probe() {
    if !read_probe_on() {
        return;
    }
    let map = probe_table().lock().unwrap_or_else(|e| e.into_inner());
    let total = map.len();
    let mut readers: Vec<(u64, u64, bool, bool, u64, u64, u64, u64, u64, u64)> = Vec::new();
    let mut non_readers: Vec<(u64, u64, bool, bool, u64, u64, u64, u64, u64)> = Vec::new();
    for (&va, e) in map.iter() {
        if e.guest_reads > 0 {
            readers.push((
                va,
                e.len,
                e.wc,
                e.card,
                e.merges,
                e.merged_bytes,
                e.guest_reads,
                e.first_read_off,
                e.first_read_rva,
                e.first_read_caller,
            ));
        } else {
            non_readers.push((
                va,
                e.len,
                e.wc,
                e.card,
                e.merges,
                e.merged_bytes,
                e.guest_writes,
                e.host_clears,
                e.first_write_rva,
            ));
        }
    }
    tracing::info!(
        target: "victory_gpu::host",
        "[LSD-READ-PROBE][SUMMARY] probed_buffers={total} | GUEST_READERS={} | NEVER_READ={}",
        readers.len(),
        non_readers.len(),
    );
    readers.sort_by(|a, b| b.4.cmp(&a.4));
    for (i, (va, len, wc, card, merges, mbytes, greads, off, rva, caller)) in readers.iter().enumerate() {
        let kind = match (*wc, *card) {
            (true, true) => "WC+CARD",
            (true, false) => "WC+HOST",
            (false, true) => "CACH+CARD",
            (false, false) => "CACH+HOST",
        };
        tracing::info!(
            target: "victory_gpu::host",
            "[LSD-READ-PROBE][READER #{:02}] va={va:#012x} len={:>6}KB {kind:<9} merges={merges:<5} mrg={:>5.1}MB reads={greads} off={off:#x} rip=GAME+{rva:#x} caller=GAME+{caller:#x}",
            i + 1,
            len >> 10,
            *mbytes as f64 / (1024.0 * 1024.0),
        );
    }
    non_readers.sort_by(|a, b| b.4.cmp(&a.4));
    let limit = if read_probe_mode() == 2 { 64 } else { 15 };
    for (i, (va, len, wc, card, merges, mbytes, gwrites, hclears, wrva)) in non_readers.iter().take(limit).enumerate() {
        let kind = match (*wc, *card) {
            (true, true) => "WC+CARD",
            (true, false) => "WC+HOST",
            (false, true) => "CACH+CARD",
            (false, false) => "CACH+HOST",
        };
        tracing::info!(
            target: "victory_gpu::host",
            "[LSD-READ-PROBE][GPUONLY#{:02}] va={va:#012x} len={:>6}KB {kind:<9} merges={merges:<5} mrg={:>5.1}MB gwr={gwrites} hclr={hclears} wr_rip=GAME+{wrva:#x}",
            i + 1,
            len >> 10,
            *mbytes as f64 / (1024.0 * 1024.0),
        );
    }
}

// ---------------------------------------------------------------------------
// Phase 2A: Advisory Fence-Safe Unmap Eviction (`VICTORY_LSD_UNMAP_EVICT=1`)
// ---------------------------------------------------------------------------

pub fn unmap_evict_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LSD_UNMAP_EVICT").is_some_and(|v| v != "0"))
}

fn unmapped_queue() -> &'static Mutex<Vec<(u64, u64, u64)>> {
    static Q: OnceLock<Mutex<Vec<(u64, u64, u64)>>> = OnceLock::new();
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
    AtomicU64::new(0), // 7: tex rejected: still mapped (newer than unmap)
    AtomicU64::new(0), // 8: tex rejected: too recent / host_wrote
    AtomicU64::new(0), // 9: tex rejected: strong_count > 1 or not evictable
];

pub(crate) fn add_unmap_diag(idx: usize, n: u64) {
    if idx < UNMAP_EVICT_STATS.len() && n > 0 {
        UNMAP_EVICT_STATS[idx].fetch_add(n, Ordering::Relaxed);
    }
}

/// Push an unmapped or in-place remapped guest VA range `[start, start + len)`
/// (called AFTER xmem locks are dropped), stamped with the current `moment()`.
pub fn push_unmapped(start: u64, len: u64) {
    if !unmap_evict_on() || len == 0 {
        return;
    }
    UNMAP_EVICT_STATS[4].fetch_add(1, Ordering::Relaxed);
    let end = start.saturating_add(len);
    let moment = crate::host::moment();
    let mut q = unmapped_queue().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(last) = q.last_mut()
        && last.1 == start
    {
        last.1 = end;
        last.2 = last.2.max(moment);
        HAS_UNMAPPED.store(true, Ordering::Release);
        return;
    }
    if q.len() < 16_384 {
        q.push((start, end, moment));
        HAS_UNMAPPED.store(true, Ordering::Release);
    }
}

/// Drain and coalesce unmapped VA ranges `(start, end, unmap_moment)` for the fast 100 ms unmap sweep.
pub(crate) fn drain_unmapped() -> Vec<(u64, u64, u64)> {
    let mut ranges = {
        let mut q = unmapped_queue().lock().unwrap_or_else(|e| e.into_inner());
        HAS_UNMAPPED.store(false, Ordering::Relaxed);
        if q.is_empty() {
            return Vec::new();
        }
        std::mem::take(&mut *q)
    };
    ranges.sort_unstable_by_key(|&(s, e, _)| (s, e));
    let mut merged: Vec<(u64, u64, u64)> = Vec::with_capacity(ranges.len());
    for (s, e, m) in ranges {
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
            last.2 = last.2.max(m);
        } else {
            merged.push((s, e, m));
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
    if ring_hook_on() {
        install_ring_hooks(base, size);
    }
    if frame_heap_on() {
        install_frame_heap_hook(base, size);
    }
    if exact_readback_on() || gfx09_on() {
        install_readback_hooks(base, size);
    }
}

// ---------------------------------------------------------------------------
// Hook #1B: Direct RAGE Per-Frame Ring Allocator Hook (`VICTORY_LSD_RING_HOOK=1`)
// ---------------------------------------------------------------------------

pub fn ring_hook_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LSD_RING_HOOK").is_some_and(|v| v != "0"))
}

/// Victory-LSD (`VICTORY_LSD_RING_ALIGN_256=1`): round Region 3 ring allocator
/// alignment up to 256 bytes at the source in `game_scarlett_master.exe` so
/// CBVs satisfy PC D3D12 256B alignment natively without dynamic table copies.
fn ring_align_256_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LSD_RING_ALIGN_256").is_some_and(|v| v == "1"))
}

static RING_HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);
static ORIG_RING_1: AtomicU64 = AtomicU64::new(0);
static ORIG_RING_2: AtomicU64 = AtomicU64::new(0);
static ORIG_RING_3: AtomicU64 = AtomicU64::new(0);
static RING_BASE_GLOBAL: AtomicU64 = AtomicU64::new(0);
static RING_SIZE_GLOBAL: AtomicU64 = AtomicU64::new(0);
static RING_BASE_CACHED: AtomicU64 = AtomicU64::new(0);
static RING_SIZE_CACHED: AtomicU64 = AtomicU64::new(0);
static RING_HAS_DIRTY: AtomicBool = AtomicBool::new(false);

// 1024 * 64 * 4096 = 256 MiB coverage (8 KiB total, L1-resident).
const RING_WORDS: usize = 1024;
static RING_DIRTY: [AtomicU64; RING_WORDS] = [const { AtomicU64::new(0) }; RING_WORDS];

struct TlsRingDirty {
    words: [u64; RING_WORDS],
    has_dirty: bool,
    has_closed: bool,
    lo_w: usize,
    hi_w: usize,
}

impl TlsRingDirty {
    const fn new() -> Self {
        Self {
            words: [0u64; RING_WORDS],
            has_dirty: false,
            has_closed: false,
            lo_w: RING_WORDS,
            hi_w: 0,
        }
    }
}

thread_local! {
    static TLS_RING_DIRTY: std::cell::RefCell<TlsRingDirty> = const { std::cell::RefCell::new(TlsRingDirty::new()) };
}

// 0: allocs, 1: alloc_bytes, 2: flushes, 3: flushed_bytes, 4: skipped_refreshes, 5: tls_publishes, 6: direct_allocs
static RING_STATS: [AtomicU64; 7] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

pub(crate) fn add_ring_skipped_refresh() {
    RING_STATS[4].fetch_add(1, Ordering::Relaxed);
}

#[inline(always)]
fn load_ring_bounds() -> (usize, usize) {
    let base = RING_BASE_CACHED.load(Ordering::Acquire) as usize;
    let size = RING_SIZE_CACHED.load(Ordering::Acquire) as usize;
    if size != 0 {
        return (base, size);
    }
    let bp = RING_BASE_GLOBAL.load(Ordering::Relaxed) as *const u64;
    let sp = RING_SIZE_GLOBAL.load(Ordering::Relaxed) as *const u64;
    if bp.is_null() || sp.is_null() {
        return (0, 0);
    }
    // SAFETY: valid guest .bss addresses inside mapped PE image.
    let b = unsafe { std::ptr::read_volatile(bp) };
    let s = unsafe { std::ptr::read_volatile(sp) };
    if b != 0 && s != 0 && s <= (RING_WORDS * 64 * 4096) as u64 {
        RING_BASE_CACHED.store(b, Ordering::Release);
        RING_SIZE_CACHED.store(s, Ordering::Release);
        tracing::info!(
            target: "victory_gpu::host",
            "[LSD-RING-HOOK] detected Region 3 ring: base={b:#010x} size={:.1} MiB ({s:#x})",
            s as f64 / (1024.0 * 1024.0)
        );
        return (b as usize, s as usize);
    }
    (0, 0)
}

#[inline(always)]
fn mark_global_dirty(lo_page: usize, hi_page: usize, lo_w: usize, hi_w: usize) {
    if lo_w == hi_w {
        let count = (hi_page - lo_page) + 1;
        let mask = if count >= 64 { u64::MAX } else { ((1u64 << count) - 1) << (lo_page & 63) };
        RING_DIRTY[lo_w].fetch_or(mask, Ordering::Release);
    } else {
        let lo_mask = u64::MAX << (lo_page & 63);
        RING_DIRTY[lo_w].fetch_or(lo_mask, Ordering::Release);
        for w in (lo_w + 1)..hi_w {
            RING_DIRTY[w].store(u64::MAX, Ordering::Release);
        }
        let hi_bits = (hi_page & 63) + 1;
        let hi_mask = if hi_bits >= 64 { u64::MAX } else { (1u64 << hi_bits) - 1 };
        RING_DIRTY[hi_w].fetch_or(hi_mask, Ordering::Release);
    }
    RING_HAS_DIRTY.store(true, Ordering::Release);
}

#[inline(always)]
fn mark_ring_dirty(ptr: usize, size: u32) {
    if ptr == 0 || size == 0 {
        return;
    }
    let (rbase, rsize) = load_ring_bounds();
    if rsize == 0 || ptr < rbase {
        return;
    }
    let off = ptr - rbase;
    if off >= rsize {
        return;
    }
    let end = (off + size as usize).min(rsize);
    let lo_page = off >> 12;
    let hi_page = (end - 1) >> 12;
    let lo_w = lo_page >> 6;
    let hi_w = (hi_page >> 6).min(RING_WORDS - 1);
    let direct = TLS_RING_DIRTY.with(|cell| {
        let mut tls = cell.borrow_mut();
        if lo_w == hi_w {
            let count = (hi_page - lo_page) + 1;
            let mask = if count >= 64 { u64::MAX } else { ((1u64 << count) - 1) << (lo_page & 63) };
            tls.words[lo_w] |= mask;
        } else {
            let lo_mask = u64::MAX << (lo_page & 63);
            tls.words[lo_w] |= lo_mask;
            for w in (lo_w + 1)..hi_w {
                tls.words[w] = u64::MAX;
            }
            let hi_bits = (hi_page & 63) + 1;
            let hi_mask = if hi_bits >= 64 { u64::MAX } else { (1u64 << hi_bits) - 1 };
            tls.words[hi_w] |= hi_mask;
        }
        tls.has_dirty = true;
        if lo_w < tls.lo_w {
            tls.lo_w = lo_w;
        }
        if hi_w > tls.hi_w {
            tls.hi_w = hi_w;
        }
        !tls.has_closed
    });
    if direct {
        mark_global_dirty(lo_page, hi_page, lo_w, hi_w);
        RING_STATS[6].fetch_add(1, Ordering::Relaxed);
    }
    RING_STATS[0].fetch_add(1, Ordering::Relaxed);
    RING_STATS[1].fetch_add(size as u64, Ordering::Relaxed);
}

/// Called from `ID3D12GraphicsCommandList::Close()` on the recording thread:
/// all writes to this thread's Region 3 ring allocations are now complete, so
/// publish them atomically into global `RING_DIRTY` for the next submission.
#[inline]
pub(crate) fn publish_tls_ring_dirty() {
    publish_tls_fh_dirty();
    if !RING_HOOK_INSTALLED.load(Ordering::Relaxed) {
        return;
    }
    TLS_RING_DIRTY.with(|cell| {
        let mut tls = cell.borrow_mut();
        tls.has_closed = true;
        if !tls.has_dirty {
            return;
        }
        let lo = tls.lo_w;
        let hi = tls.hi_w.min(RING_WORDS - 1);
        for w in lo..=hi {
            let m = tls.words[w];
            if m != 0 {
                tls.words[w] = 0;
                RING_DIRTY[w].fetch_or(m, Ordering::Release);
            }
        }
        tls.has_dirty = false;
        tls.lo_w = RING_WORDS;
        tls.hi_w = 0;
        RING_HAS_DIRTY.store(true, Ordering::Release);
        RING_STATS[5].fetch_add(1, Ordering::Relaxed);
    });
}

extern "C" fn lsd_ring_hook_1(ctx: usize, size: u32, align: u32) -> usize {
    let orig_addr = ORIG_RING_1.load(Ordering::Relaxed) as usize;
    let align = if ring_align_256_on() { align.max(256) } else { align };
    // SAFETY: valid guest function at image_base + 0x4d9f410 with Win64 ABI.
    let orig: extern "C" fn(usize, u32, u32) -> usize = unsafe { std::mem::transmute(orig_addr) };
    let ptr = orig(ctx, size, align);
    mark_ring_dirty(ptr, size);
    ptr
}

extern "C" fn lsd_ring_hook_2(ctx: usize, size: u32, align: u32) -> usize {
    let orig_addr = ORIG_RING_2.load(Ordering::Relaxed) as usize;
    let align = if ring_align_256_on() { align.max(256) } else { align };
    // SAFETY: valid guest function at image_base + 0x4e32450 with Win64 ABI.
    let orig: extern "C" fn(usize, u32, u32) -> usize = unsafe { std::mem::transmute(orig_addr) };
    let ptr = orig(ctx, size, align);
    mark_ring_dirty(ptr, size);
    ptr
}

extern "C" fn lsd_ring_hook_3(ctx: usize, size: u32) -> usize {
    let orig_addr = ORIG_RING_3.load(Ordering::Relaxed) as usize;
    // SAFETY: valid guest function at image_base + 0x517a470 with Win64 ABI (2 args: ctx, size).
    let orig: extern "C" fn(usize, u32) -> usize = unsafe { std::mem::transmute(orig_addr) };
    let ptr = orig(ctx, size);
    mark_ring_dirty(ptr, size);
    ptr
}

fn install_ring_hooks(base: u64, size: u64) {
    const RVA_1: u64 = 0x4d9f400;
    const RVA_1_ORIG: u64 = 0x4d9f410;
    const RVA_2: u64 = 0x4e32440;
    const RVA_2_ORIG: u64 = 0x4e32450;
    const RVA_3: u64 = 0x517a460;
    const RVA_3_ORIG: u64 = 0x517a470;
    const RVA_RING_BASE: u64 = 0x75df1b8;
    const RVA_RING_SIZE: u64 = 0x75df1d0;
    const EXPECTED: [u8; 16] = [
        0xe9, 0x0b, 0x00, 0x00, 0x00, 0xcc, 0xcc, 0xcc,
        0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
    ];
    if size <= RVA_RING_SIZE + 8 {
        tracing::warn!(target: "victory_gpu::host", "[LSD-RING-HOOK] image too small ({size:#x}), skipping");
        return;
    }
    unsafe {
        let p1 = (base + RVA_1) as *mut u8;
        let p2 = (base + RVA_2) as *mut u8;
        let p3 = (base + RVA_3) as *mut u8;
        let s1 = std::slice::from_raw_parts(p1, 16);
        let s2 = std::slice::from_raw_parts(p2, 16);
        let s3 = std::slice::from_raw_parts(p3, 16);
        if s1 != EXPECTED || s2 != EXPECTED || s3 != EXPECTED {
            tracing::warn!(
                target: "victory_gpu::host",
                "[LSD-RING-HOOK] unexpected stock bytes at +0x4d9f400 / +0x4e32440 / +0x517a460, refusing to patch"
            );
            return;
        }
        ORIG_RING_1.store(base + RVA_1_ORIG, Ordering::Release);
        ORIG_RING_2.store(base + RVA_2_ORIG, Ordering::Release);
        ORIG_RING_3.store(base + RVA_3_ORIG, Ordering::Release);
        RING_BASE_GLOBAL.store(base + RVA_RING_BASE, Ordering::Release);
        RING_SIZE_GLOBAL.store(base + RVA_RING_SIZE, Ordering::Release);

        let patch_one = |dst: *mut u8, target: usize| -> bool {
            let mut old: u32 = 0;
            let ok = windows_sys::Win32::System::Memory::VirtualProtect(
                dst.cast(),
                16,
                windows_sys::Win32::System::Memory::PAGE_EXECUTE_READWRITE,
                &mut old,
            );
            if ok == 0 {
                return false;
            }
            // mov rax, imm64; jmp rax (12 bytes)
            let mut code = [0x90u8; 16];
            code[0] = 0x48;
            code[1] = 0xb8;
            code[2..10].copy_from_slice(&(target as u64).to_le_bytes());
            code[10] = 0xff;
            code[11] = 0xe0;
            std::ptr::copy_nonoverlapping(code.as_ptr(), dst, 16);
            let mut _tmp: u32 = 0;
            windows_sys::Win32::System::Memory::VirtualProtect(dst.cast(), 16, old, &mut _tmp);
            windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache(
                windows_sys::Win32::System::Threading::GetCurrentProcess(),
                dst.cast(),
                16,
            );
            true
        };
        if patch_one(p1, lsd_ring_hook_1 as *const () as usize)
            && patch_one(p2, lsd_ring_hook_2 as *const () as usize)
            && patch_one(p3, lsd_ring_hook_3 as *const () as usize)
        {
            RING_HOOK_INSTALLED.store(true, Ordering::Release);
            tracing::info!(
                target: "victory_gpu::host",
                "[LSD-RING-HOOK] installed 3 detours at +0x4d9f400, +0x4e32440, +0x517a460 (base={base:#014x})"
            );
        } else {
            tracing::warn!(target: "victory_gpu::host", "[LSD-RING-HOOK] VirtualProtect failed");
        }
    }
}

/// Returns `Some((ring_base, ring_end))` when the RAGE ring hook is active and
/// Region 3 has been initialized by the title.
#[inline]
pub(crate) fn ring_range() -> Option<(usize, usize)> {
    if !RING_HOOK_INSTALLED.load(Ordering::Relaxed) {
        return None;
    }
    let size = RING_SIZE_CACHED.load(Ordering::Acquire) as usize;
    if size == 0 {
        return None;
    }
    let base = RING_BASE_CACHED.load(Ordering::Acquire) as usize;
    Some((base, base + size))
}

/// Drain dirty 4 KiB page runs published by closed command lists (single-pass,
/// zero double-flush amplification). Returns `Some(ring_base)`.
pub(crate) fn drain_ring_dirty(out: &mut Vec<(usize, usize)>) -> Option<usize> {
    out.clear();
    let (rbase, rend) = ring_range()?;
    let rsize = rend.saturating_sub(rbase);
    if rsize == 0 {
        return None;
    }
    if !RING_HAS_DIRTY.swap(false, Ordering::AcqRel) {
        return Some(rbase);
    }
    let words = ((rsize + 4095) >> 12).div_ceil(64).min(RING_WORDS);
    let mut run_start: Option<usize> = None;
    let mut run_end: usize = 0;
    let mut flushed_bytes: u64 = 0;
    for w in 0..words {
        let mut mask = RING_DIRTY[w].swap(0, Ordering::AcqRel);
        if mask == 0 {
            if let Some(s) = run_start.take() {
                let len = (run_end - s).min(rsize - s);
                if len > 0 {
                    out.push((s, len));
                    flushed_bytes += len as u64;
                }
            }
            continue;
        }
        let base_page = w * 64;
        while mask != 0 {
            let bit = mask.trailing_zeros() as usize;
            let page = base_page + bit;
            let off = page << 12;
            let end = (off + 4096).min(rsize);
            if let Some(s) = run_start {
                if off == run_end {
                    run_end = end;
                } else {
                    let len = run_end - s;
                    out.push((s, len));
                    flushed_bytes += len as u64;
                    run_start = Some(off);
                    run_end = end;
                }
            } else {
                run_start = Some(off);
                run_end = end;
            }
            mask &= mask - 1;
        }
    }
    if let Some(s) = run_start.take() {
        let len = (run_end - s).min(rsize - s);
        if len > 0 {
            out.push((s, len));
            flushed_bytes += len as u64;
        }
    }
    if flushed_bytes > 0 {
        RING_STATS[2].fetch_add(1, Ordering::Relaxed);
        RING_STATS[3].fetch_add(flushed_bytes, Ordering::Relaxed);
    }
    static LAST_LOG: OnceLock<Mutex<Instant>> = OnceLock::new();
    let lock = LAST_LOG.get_or_init(|| Mutex::new(Instant::now()));
    if let Ok(mut last) = lock.try_lock()
        && last.elapsed() >= Duration::from_secs(15)
    {
        *last = Instant::now();
        let allocs = RING_STATS[0].load(Ordering::Relaxed);
        let ab = RING_STATS[1].load(Ordering::Relaxed);
        let flushes = RING_STATS[2].load(Ordering::Relaxed);
        let fb = RING_STATS[3].load(Ordering::Relaxed);
        let skipped = RING_STATS[4].load(Ordering::Relaxed);
        let pubs = RING_STATS[5].load(Ordering::Relaxed);
        let direct = RING_STATS[6].load(Ordering::Relaxed);
        tracing::info!(
            target: "victory_gpu::host",
            "[LSD-RING-HOOK] allocs={allocs} ({:.1} MB) | flushes={flushes} ({:.1} MB) | skipped={skipped} | tls_pub={pubs} direct={direct}",
            ab as f64 / (1024.0 * 1024.0),
            fb as f64 / (1024.0 * 1024.0),
        );
    }
    Some(rbase)
}

// ---------------------------------------------------------------------------
// Hook #1C: Direct RAGE `grcFrameHeap` + `sysMemFlushCache` Pipeline (`VICTORY_LSD_FRAME_HEAP=1`)
// ---------------------------------------------------------------------------
// Uses `rage::grcFrameHeap::Flip` (`GAME+0x26784b0`) once on first flip to discover
// the ring slots for `h1` (2x18M), `h2` (3x2.5M), and `h3` (3x10M) (8 slots = 73.5 MiB),
// and hooks `rage::sysMemFlushCache(addr, len)` (`GAME+0x4e4b670`) — RAGE's exact Xbox
// `clwb` cache-writeback barrier — to mark only CPU-written slices dirty in `FH_DIRTY`.
// Never blindly overwrites GPU-written buffers on `Flip`/`Allocate`, and `flush_ring_dirty`
// splits around `shadow.pending` (zero popping, 1x upload bandwidth, zero per-alloc hook).

pub fn frame_heap_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LSD_FRAME_HEAP").is_some_and(|v| v != "0"))
}

static FH_HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);
static ORIG_FH_FLIP: AtomicU64 = AtomicU64::new(0);
static FH_TABLE_GLOBAL: AtomicU64 = AtomicU64::new(0);
static FH_SIZES_GLOBAL: AtomicU64 = AtomicU64::new(0);
static FH_COUNTS_GLOBAL: AtomicU64 = AtomicU64::new(0);
static FH_ANCHOR: AtomicU64 = AtomicU64::new(0);
static FH_REGIONS_INIT: AtomicBool = AtomicBool::new(false);
static FH_HAS_DIRTY: AtomicBool = AtomicBool::new(false);

const FH_MAX_HEAPS: usize = 6;
const FH_MAX_RINGS: usize = 3;
const FH_MAX_REGIONS: usize = FH_MAX_HEAPS * FH_MAX_RINGS;
// Sub-heaps explicitly flushed via `rage::sysMemFlushCache` (`h1`, `h2`, `h3` = 73.5 MiB).
const FH_ENABLED_MASK: u32 = (1 << 1) | (1 << 2) | (1 << 3);
static FH_REGIONS: [(AtomicU64, AtomicU64); FH_MAX_REGIONS] = [
    (AtomicU64::new(0), AtomicU64::new(0)),
    (AtomicU64::new(0), AtomicU64::new(0)),
    (AtomicU64::new(0), AtomicU64::new(0)),
    (AtomicU64::new(0), AtomicU64::new(0)),
    (AtomicU64::new(0), AtomicU64::new(0)),
    (AtomicU64::new(0), AtomicU64::new(0)),
    (AtomicU64::new(0), AtomicU64::new(0)),
    (AtomicU64::new(0), AtomicU64::new(0)),
    (AtomicU64::new(0), AtomicU64::new(0)),
    (AtomicU64::new(0), AtomicU64::new(0)),
    (AtomicU64::new(0), AtomicU64::new(0)),
    (AtomicU64::new(0), AtomicU64::new(0)),
    (AtomicU64::new(0), AtomicU64::new(0)),
    (AtomicU64::new(0), AtomicU64::new(0)),
    (AtomicU64::new(0), AtomicU64::new(0)),
    (AtomicU64::new(0), AtomicU64::new(0)),
    (AtomicU64::new(0), AtomicU64::new(0)),
    (AtomicU64::new(0), AtomicU64::new(0)),
];

// 1024 * 64 * 4096 = 256 MiB coverage (8 KiB total, L1-resident).
const FH_WORDS: usize = 1024;
static FH_DIRTY: [AtomicU64; FH_WORDS] = [const { AtomicU64::new(0) }; FH_WORDS];

// 0: flips, 1: published_bytes, 2: flushes, 3: flushed_bytes, 4: skipped_refreshes, 5: sys_flush_cache_hits
static FH_STATS: [AtomicU64; 6] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];

#[inline(always)]
fn fh_mark_dirty_range(anchor: usize, addr: usize, len: usize) {
    if len == 0 || addr < anchor {
        return;
    }
    let max_span = FH_WORDS * 64 * 4096;
    let off = addr - anchor;
    if off >= max_span {
        return;
    }
    let end = (off + len).min(max_span);
    let lo_page = off >> 12;
    let hi_page = (end - 1) >> 12;
    let lo_w = lo_page >> 6;
    let hi_w = (hi_page >> 6).min(FH_WORDS - 1);
    if lo_w == hi_w {
        let count = (hi_page - lo_page) + 1;
        let mask = if count >= 64 { u64::MAX } else { ((1u64 << count) - 1) << (lo_page & 63) };
        FH_DIRTY[lo_w].fetch_or(mask, Ordering::Release);
    } else {
        let lo_mask = u64::MAX << (lo_page & 63);
        FH_DIRTY[lo_w].fetch_or(lo_mask, Ordering::Release);
        for w in (lo_w + 1)..hi_w {
            FH_DIRTY[w].store(u64::MAX, Ordering::Release);
        }
        let hi_bits = (hi_page & 63) + 1;
        let hi_mask = if hi_bits >= 64 { u64::MAX } else { (1u64 << hi_bits) - 1 };
        FH_DIRTY[hi_w].fetch_or(hi_mask, Ordering::Release);
    }
    FH_HAS_DIRTY.store(true, Ordering::Release);
    FH_STATS[1].fetch_add(len as u64, Ordering::Relaxed);
}

#[cold]
fn fh_init_regions() {
    let table = FH_TABLE_GLOBAL.load(Ordering::Relaxed) as *const u64;
    let sizes = FH_SIZES_GLOBAL.load(Ordering::Relaxed) as *const u32;
    let counts = FH_COUNTS_GLOBAL.load(Ordering::Relaxed) as *const u32;
    if table.is_null() || sizes.is_null() || counts.is_null() {
        return;
    }
    let mut min_base = u64::MAX;
    let mut found: [(u64, u64, u8); FH_MAX_REGIONS] = [(0, 0, 0xff); FH_MAX_REGIONS];
    let mut n_reg = 0usize;
    let mut desc = String::new();
    let mut slots_desc = String::new();
    unsafe {
        for i in 0..FH_MAX_HEAPS {
            let sz = std::ptr::read_volatile(sizes.add(i)) as u64;
            let cnt = (std::ptr::read_volatile(counts.add(i)) as usize).min(FH_MAX_RINGS);
            if sz == 0 || cnt == 0 {
                continue;
            }
            if !desc.is_empty() {
                desc.push_str(", ");
            }
            desc.push_str(&format!("h{i}:{cnt}x{:.1}M", sz as f64 / (1024.0 * 1024.0)));
            for k in 0..cnt {
                let b = std::ptr::read_volatile(table.add(i * FH_MAX_RINGS + k));
                if !slots_desc.is_empty() {
                    slots_desc.push(' ');
                }
                slots_desc.push_str(&format!("h{i}[{k}]={b:#x}"));
                if b != 0 && b < 0x1_0000_0000 {
                    if b < min_base {
                        min_base = b;
                    }
                    if n_reg < FH_MAX_REGIONS {
                        found[n_reg] = (b, b + sz, i as u8);
                        n_reg += 1;
                    }
                }
            }
        }
    }
    if n_reg == 0 || min_base == u64::MAX {
        return;
    }
    let anchor = min_base & !0x00ff_ffff; // 16 MiB aligned anchor
    let max_span = (FH_WORDS * 64 * 4096) as u64;
    FH_ANCHOR.store(anchor, Ordering::Release);
    let mut stored = 0usize;
    let mut total_bytes = 0u64;
    for &(b, e, hi) in &found[..n_reg] {
        if (FH_ENABLED_MASK & (1u32 << hi)) == 0 {
            continue;
        }
        if b >= anchor && e - anchor <= max_span {
            FH_REGIONS[stored].0.store(b, Ordering::Release);
            FH_REGIONS[stored].1.store(e, Ordering::Release);
            total_bytes += e - b;
            stored += 1;
        }
    }
    FH_REGIONS_INIT.store(true, Ordering::Release);
    tracing::info!(
        target: "victory_gpu::host",
        "[LSD-FRAME-HEAP] registered {stored} ring slots ({:.1} MiB total: {desc}, anchor={anchor:#010x}) | slots: {slots_desc}",
        total_bytes as f64 / (1024.0 * 1024.0)
    );
}

#[inline(always)]
fn fh_mark_if_overlaps_regions(anchor: usize, addr: usize, len: usize) -> bool {
    let end = addr.saturating_add(len);
    let mut hit = false;
    for r in &FH_REGIONS {
        let e = r.1.load(Ordering::Relaxed) as usize;
        if e == 0 {
            break;
        }
        let b = r.0.load(Ordering::Relaxed) as usize;
        if addr < e && end > b {
            let lo = addr.max(b);
            let hi = end.min(e);
            if hi > lo {
                fh_mark_dirty_range(anchor, lo, hi - lo);
                hit = true;
            }
        }
    }
    hit
}

extern "C" fn lsd_frame_heap_flip_hook() {
    if !FH_REGIONS_INIT.load(Ordering::Relaxed) {
        fh_init_regions();
    }
    FH_STATS[0].fetch_add(1, Ordering::Relaxed);
    let orig_addr = ORIG_FH_FLIP.load(Ordering::Relaxed) as usize;
    let orig: extern "C" fn() = unsafe { std::mem::transmute(orig_addr) };
    orig();
}

/// Replaces `rage::sysMemFlushCache(void* addr, size_t len)` (`GAME+0x4e4b670`).
/// On x86-64 PC, PCIe DMA is cache-coherent so `clwb` is a no-op; we use RAGE's
/// exact cache-writeback barrier to publish completed CPU writes directly to `FH_DIRTY`.
extern "C" fn lsd_sys_flush_cache_hook(addr: usize, len: usize) {
    if len == 0 || addr == 0 {
        return;
    }
    if FH_REGIONS_INIT.load(Ordering::Acquire) {
        let anchor = FH_ANCHOR.load(Ordering::Relaxed) as usize;
        if anchor != 0 && fh_mark_if_overlaps_regions(anchor, addr, len) {
            FH_STATS[5].fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[inline]
fn publish_tls_fh_dirty() {
    // No-op: `rage::sysMemFlushCache` publishes completed CPU writes directly.
}

fn install_frame_heap_hook(base: u64, size: u64) {
    const RVA_FH_FLIP: u64 = 0x26784b0;
    const RVA_FH_TABLE: u64 = 0x77ae1d0;
    const RVA_FH_SIZES: u64 = 0x77ae260;
    const RVA_FH_COUNTS: u64 = 0x77ae280;
    const RVA_FH_IDX0: u64 = 0x77ae304;
    // 1426784b0: movzbl 0x5135e4d(%rip), %eax  (7B -> 0x1477ae304)
    // 1426784b7: xorl   %edx, %edx             (2B)
    // 1426784b9: leaq   0x5135d10(%rip), %rcx  (7B -> 0x1477ae1d0)
    const PROLOGUE: [u8; 16] = [
        0x0f, 0xb6, 0x05, 0x4d, 0x5e, 0x13, 0x05,
        0x31, 0xd2,
        0x48, 0x8d, 0x0d, 0x10, 0x5d, 0x13, 0x05,
    ];
    if size <= RVA_FH_IDX0 + 64 {
        return;
    }
    unsafe {
        use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualProtect,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;

        let p = (base + RVA_FH_FLIP) as *mut u8;
        if std::slice::from_raw_parts(p, 16) != PROLOGUE {
            tracing::warn!(target: "victory_gpu::host", "[LSD-FRAME-HEAP] prologue mismatch at +0x26784b0, skipping");
            return;
        }
        let tramp = VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as *mut u8;
        if tramp.is_null() {
            return;
        }
        // Relocated prologue (38 bytes):
        //   48 b8 <base+IDX0>   mov rax, base+0x77ae304
        //   0f b6 00            movzx eax, byte ptr [rax]
        //   31 d2               xor edx, edx
        //   48 b9 <base+TABLE>  mov rcx, base+0x77ae1d0
        //   49 ba <resume>      mov r10, base+0x26784c0
        //   41 ff e2            jmp r10
        let mut t = tramp;
        t.write(0x48); t.add(1).write(0xb8);
        std::ptr::copy_nonoverlapping((base + RVA_FH_IDX0).to_le_bytes().as_ptr(), t.add(2), 8);
        t = t.add(10);
        t.write(0x0f); t.add(1).write(0xb6); t.add(2).write(0x00);
        t = t.add(3);
        t.write(0x31); t.add(1).write(0xd2);
        t = t.add(2);
        t.write(0x48); t.add(1).write(0xb9);
        std::ptr::copy_nonoverlapping((base + RVA_FH_TABLE).to_le_bytes().as_ptr(), t.add(2), 8);
        t = t.add(10);
        t.write(0x49); t.add(1).write(0xba);
        std::ptr::copy_nonoverlapping((base + RVA_FH_FLIP + 16).to_le_bytes().as_ptr(), t.add(2), 8);
        t = t.add(10);
        t.write(0x41); t.add(1).write(0xff); t.add(2).write(0xe2);
        FlushInstructionCache(GetCurrentProcess(), tramp.cast(), 64);

        ORIG_FH_FLIP.store(tramp as u64, Ordering::Release);
        FH_TABLE_GLOBAL.store(base + RVA_FH_TABLE, Ordering::Release);
        FH_SIZES_GLOBAL.store(base + RVA_FH_SIZES, Ordering::Release);
        FH_COUNTS_GLOBAL.store(base + RVA_FH_COUNTS, Ordering::Release);

        let mut old = 0u32;
        if VirtualProtect(p.cast(), 16, PAGE_EXECUTE_READWRITE, &mut old) != 0 {
            let target = lsd_frame_heap_flip_hook as *const () as u64;
            p.write(0x48);
            p.add(1).write(0xb8);
            std::ptr::copy_nonoverlapping(target.to_le_bytes().as_ptr(), p.add(2), 8);
            p.add(10).write(0xff);
            p.add(11).write(0xe0);
            for k in 12..16 {
                p.add(k).write(0x90);
            }
            let mut tmp = 0u32;
            VirtualProtect(p.cast(), 16, old, &mut tmp);
            FlushInstructionCache(GetCurrentProcess(), p.cast(), 16);
            FH_HOOK_INSTALLED.store(true, Ordering::Release);
            tracing::info!(
                target: "victory_gpu::host",
                "[LSD-FRAME-HEAP] installed Flip-init detour at +0x26784b0 (base={base:#014x})"
            );
        }

        // Hook `rage::sysMemFlushCache` (`GAME+0x4e4b670`, 30-byte `clwb` cache-writeback
        // loop called by `grcFrameHeap::Flush`, skinning jobs, and 25+ other RAGE writers).
        const RVA_FLUSH_CACHE: u64 = 0x4e4b670;
        const FC_PROLOGUE: [u8; 16] = [
            0x48, 0x8d, 0x44, 0x0a, 0xff,
            0x48, 0x83, 0xe1, 0xc0,
            0x0f, 0x1f, 0x80, 0x00, 0x00, 0x00, 0x00,
        ];
        let pfc = (base + RVA_FLUSH_CACHE) as *mut u8;
        if std::slice::from_raw_parts(pfc, 16) == FC_PROLOGUE {
            let mut old_fc = 0u32;
            if VirtualProtect(pfc.cast(), 16, PAGE_EXECUTE_READWRITE, &mut old_fc) != 0 {
                let target_fc = lsd_sys_flush_cache_hook as *const () as u64;
                pfc.write(0x48);
                pfc.add(1).write(0xb8);
                std::ptr::copy_nonoverlapping(target_fc.to_le_bytes().as_ptr(), pfc.add(2), 8);
                pfc.add(10).write(0xff);
                pfc.add(11).write(0xe0);
                for k in 12..16 {
                    pfc.add(k).write(0x90);
                }
                let mut tmp_fc = 0u32;
                VirtualProtect(pfc.cast(), 16, old_fc, &mut tmp_fc);
                FlushInstructionCache(GetCurrentProcess(), pfc.cast(), 16);
                tracing::info!(
                    target: "victory_gpu::host",
                    "[LSD-FRAME-HEAP] installed sysMemFlushCache detour at +0x4e4b670"
                );
            }
        } else {
            tracing::warn!(target: "victory_gpu::host", "[LSD-FRAME-HEAP] prologue mismatch at +0x4e4b670");
        }
    }
}

/// Trims `[from, to)` against all active `grcFrameHeap` regions inside the 174 MiB
/// giant heap. Returns `None` if the entire range is covered by hooked `grcFrameHeap`
/// rings (so `watch::writes` / `GetWriteWatch` can be skipped completely), or
/// `Some((new_from, new_to))` for any uncovered remainder.
#[inline]
pub(crate) fn fh_trim_range(mut from: usize, mut to: usize) -> Option<(usize, usize)> {
    if !FH_REGIONS_INIT.load(Ordering::Acquire) || from >= to {
        return Some((from, to));
    }
    let mut trimmed = false;
    for _ in 0..2 {
        for r in &FH_REGIONS {
            let e = r.1.load(Ordering::Relaxed) as usize;
            if e == 0 {
                continue;
            }
            let b = r.0.load(Ordering::Relaxed) as usize;
            if from >= b && to <= e {
                FH_STATS[4].fetch_add(1, Ordering::Relaxed);
                return None;
            }
            if from < e && to > b {
                if from >= b {
                    from = e;
                    trimmed = true;
                } else if to <= e {
                    to = b;
                    trimmed = true;
                }
                if from >= to {
                    FH_STATS[4].fetch_add(1, Ordering::Relaxed);
                    return None;
                }
            }
        }
    }
    if trimmed {
        FH_STATS[4].fetch_add(1, Ordering::Relaxed);
    }
    Some((from, to))
}

/// Snapshot of active `grcFrameHeap` (`h1..h3`) intervals, sorted and merged.
#[inline]
pub(crate) fn fh_regions_snapshot(out: &mut [(usize, usize); 20]) -> usize {
    if !FH_REGIONS_INIT.load(Ordering::Acquire) {
        return 0;
    }
    let mut n = 0usize;
    for r in &FH_REGIONS {
        let e = r.1.load(Ordering::Relaxed) as usize;
        if e == 0 {
            continue;
        }
        let b = r.0.load(Ordering::Relaxed) as usize;
        if b < e && n < out.len() {
            out[n] = (b, e);
            n += 1;
        }
    }
    sort_and_merge_ranges(out, n)
}

/// Returns all permanently-mapped Guest RAM intervals inside the 178 MiB low-32-bit
/// giant heap that can be streamed directly Guest RAM -> D3D12 `UPLOAD` in `send::take()`
/// without touching `shadow.data` (`Region 3` ring + `grcFrameHeap` `h1..h3`), sorted and merged.
#[inline]
pub(crate) fn giant_direct_ranges() -> ([(usize, usize); 20], usize) {
    let mut out = [(0usize, 0usize); 20];
    let mut n = 0usize;
    if ring_hook_on()
        && let Some((b, e)) = ring_range()
        && b < e
    {
        out[n] = (b, e);
        n += 1;
    }
    if frame_heap_on() && FH_REGIONS_INIT.load(Ordering::Acquire) {
        for r in &FH_REGIONS {
            let e = r.1.load(Ordering::Relaxed) as usize;
            if e == 0 {
                continue;
            }
            let b = r.0.load(Ordering::Relaxed) as usize;
            if b < e && n < out.len() {
                out[n] = (b, e);
                n += 1;
            }
        }
    }
    let merged = sort_and_merge_ranges(&mut out, n);
    (out, merged)
}

#[inline]
fn sort_and_merge_ranges(arr: &mut [(usize, usize)], n: usize) -> usize {
    if n <= 1 {
        return n;
    }
    // Insertion sort on <= 20 items (zero allocation, branch-friendly).
    for i in 1..n {
        let key = arr[i];
        let mut j = i;
        while j > 0 && arr[j - 1].0 > key.0 {
            arr[j] = arr[j - 1];
            j -= 1;
        }
        arr[j] = key;
    }
    let mut w = 0usize;
    for i in 1..n {
        if arr[i].0 <= arr[w].1 {
            if arr[i].1 > arr[w].1 {
                arr[w].1 = arr[i].1;
            }
        } else {
            w += 1;
            arr[w] = arr[i];
        }
    }
    w + 1
}

pub(crate) fn drain_fh_dirty(out: &mut Vec<(usize, usize)>) -> Option<usize> {
    out.clear();
    if !FH_REGIONS_INIT.load(Ordering::Acquire) {
        return None;
    }
    let anchor = FH_ANCHOR.load(Ordering::Acquire) as usize;
    if anchor == 0 {
        return None;
    }
    if !FH_HAS_DIRTY.swap(false, Ordering::AcqRel) {
        return Some(anchor);
    }
    let max_span = FH_WORDS * 64 * 4096;
    let mut run_start: Option<usize> = None;
    let mut run_end: usize = 0;
    let mut flushed_bytes: u64 = 0;
    for w in 0..FH_WORDS {
        let mut mask = FH_DIRTY[w].swap(0, Ordering::AcqRel);
        if mask == 0 {
            if let Some(s) = run_start.take() {
                let len = (run_end - s).min(max_span - s);
                if len > 0 {
                    out.push((s, len));
                    flushed_bytes += len as u64;
                }
            }
            continue;
        }
        let base_page = w * 64;
        while mask != 0 {
            let bit = mask.trailing_zeros() as usize;
            let page = base_page + bit;
            let off = page << 12;
            let end = (off + 4096).min(max_span);
            if let Some(s) = run_start {
                if off == run_end {
                    run_end = end;
                } else {
                    let len = run_end - s;
                    out.push((s, len));
                    flushed_bytes += len as u64;
                    run_start = Some(off);
                    run_end = end;
                }
            } else {
                run_start = Some(off);
                run_end = end;
            }
            mask &= mask - 1;
        }
    }
    if let Some(s) = run_start.take() {
        let len = (run_end - s).min(max_span - s);
        if len > 0 {
            out.push((s, len));
            flushed_bytes += len as u64;
        }
    }
    if flushed_bytes > 0 {
        FH_STATS[2].fetch_add(1, Ordering::Relaxed);
        FH_STATS[3].fetch_add(flushed_bytes, Ordering::Relaxed);
    }
    static LAST_LOG: OnceLock<Mutex<Instant>> = OnceLock::new();
    let lock = LAST_LOG.get_or_init(|| Mutex::new(Instant::now()));
    if let Ok(mut last) = lock.try_lock()
        && last.elapsed() >= Duration::from_secs(15)
    {
        *last = Instant::now();
        let flips = FH_STATS[0].load(Ordering::Relaxed);
        let pb = FH_STATS[1].load(Ordering::Relaxed);
        let flushes = FH_STATS[2].load(Ordering::Relaxed);
        let fb = FH_STATS[3].load(Ordering::Relaxed);
        let skipped = FH_STATS[4].load(Ordering::Relaxed);
        let fc = FH_STATS[5].load(Ordering::Relaxed);
        tracing::info!(
            target: "victory_gpu::host",
            "[LSD-FRAME-HEAP] flips={flips} fc={fc} pub={:.1}MB | flushes={flushes} ({:.1}MB) | skipped={skipped}",
            pb as f64 / (1024.0 * 1024.0),
            fb as f64 / (1024.0 * 1024.0),
        );
    }
    Some(anchor)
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

pub fn callsite_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_LSD_XRAY").ok().as_deref() == Some("2"))
}

/// Capture guest RVA call stack at an HLE / D3D12X boundary (only when `VICTORY_LSD_XRAY=2`).
pub fn record_callsite(tag: &'static str) {
    if !callsite_on() {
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

// 0: watch_us, 1: watch_calls, 2: copy_stale_us, 3: copy_stale_calls, 4: not_watched_us, 5: not_watched_calls, 6: not_watched_bytes
static UPDATE_PROF: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

#[inline]
pub(crate) fn record_update_prof(watch_us: u64, stale_us: u64, nw_us: u64, nw_bytes: u64) {
    if watch_us > 0 {
        UPDATE_PROF[0].fetch_add(watch_us, Ordering::Relaxed);
        UPDATE_PROF[1].fetch_add(1, Ordering::Relaxed);
    }
    if stale_us > 0 {
        UPDATE_PROF[2].fetch_add(stale_us, Ordering::Relaxed);
        UPDATE_PROF[3].fetch_add(1, Ordering::Relaxed);
    }
    if nw_bytes > 0 || nw_us > 0 {
        UPDATE_PROF[4].fetch_add(nw_us, Ordering::Relaxed);
        UPDATE_PROF[5].fetch_add(1, Ordering::Relaxed);
        UPDATE_PROF[6].fetch_add(nw_bytes, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------------------
// Refresh-front & push-skip diagnostic counters (zero overhead when XRAY off)
// ---------------------------------------------------------------------------
static RF_PROF: [AtomicU64; 9] = [
    AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0),
    AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0),
    AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0),
];
static PUSH_SKIP_PROF: [AtomicU64; 10] = [
    AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0),
    AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0),
];

fn rf_top_table() -> &'static Mutex<HashMap<u64, (u64, u64, u64)>> {
    static MAP: OnceLock<Mutex<HashMap<u64, (u64, u64, u64)>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

#[inline]
pub(crate) fn record_rf_prof(
    filt_us: u64,
    ask_us: u64,
    wide_us: u64,
    dirty_spans: u64,
    due_tex: u64,
    tex_sum_us: u64,
    span_sum_us: u64,
    max_item_us: u64,
) {
    RF_PROF[0].fetch_add(filt_us, Ordering::Relaxed);
    RF_PROF[1].fetch_add(ask_us, Ordering::Relaxed);
    RF_PROF[2].fetch_add(wide_us, Ordering::Relaxed);
    RF_PROF[3].fetch_add(dirty_spans, Ordering::Relaxed);
    RF_PROF[4].fetch_add(due_tex, Ordering::Relaxed);
    RF_PROF[5].fetch_add(1, Ordering::Relaxed);
    RF_PROF[6].fetch_add(tex_sum_us, Ordering::Relaxed);
    RF_PROF[7].fetch_add(span_sum_us, Ordering::Relaxed);
    RF_PROF[8].fetch_add(max_item_us, Ordering::Relaxed);
}

#[inline]
pub(crate) fn record_rf_span(va: u64, len: u64, elapsed_us: u64) {
    if elapsed_us >= 15
        && let Ok(mut map) = rf_top_table().try_lock()
    {
        let e = map.entry(va).or_insert((len, 0, 0));
        e.1 += 1;
        e.2 += elapsed_us;
    }
}

#[inline]
pub(crate) fn add_ps_prof(idx: usize) {
    if on() && idx < PUSH_SKIP_PROF.len() {
        PUSH_SKIP_PROF[idx].fetch_add(1, Ordering::Relaxed);
    }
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
    if !on() && !read_probe_on() {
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

    report_read_probe();
    if !on() {
        return;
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

    // 5. CPU -> GPU copy-up Top-12 VA heatmap (windowed per 15s interval so steady-state gameplay is crystal clear)
    {
        let mut map = up_stats().lock().unwrap_or_else(|e| e.into_inner());
        let mut rows: Vec<(u64, u64, bool, bool, u64, u64, u64)> = map
            .iter()
            .map(|(&va, s)| (va, s.len, s.wc, s.card, s.calls, s.bytes, s.elapsed_us))
            .collect();
        map.clear();
        let total_us: u64 = rows.iter().map(|r| r.6).sum();
        let total_mb: f64 = rows.iter().map(|r| r.5).sum::<u64>() as f64 / (1024.0 * 1024.0);
        // Arena breakdown: [0]=32bit(<4GB), [1]=stream(0x05..0x09), [2]=gfx_09(0x09..0x0a), [3]=wc_0a(>=0x0a), [4]=other
        let mut arena_us = [0u64; 5];
        let mut arena_bytes = [0u64; 5];
        let mut arena_calls = [0u64; 5];
        for &(va, _len, _wc, _card, calls, bytes, us) in &rows {
            let idx = if va < 0x1_0000_0000 {
                0
            } else if va >= 0x5_0000_0000 && va < 0x9_0000_0000 {
                1
            } else if va >= 0x9_0000_0000 && va < 0xa_0000_0000 {
                2
            } else if va >= 0xa_0000_0000 && va < 0xc_0000_0000 {
                3
            } else {
                4
            };
            arena_us[idx] += us;
            arena_bytes[idx] += bytes;
            arena_calls[idx] += calls;
        }
        rows.sort_by(|a, b| b.6.cmp(&a.6).then_with(|| b.5.cmp(&a.5)));
        let w_us = UPDATE_PROF[0].swap(0, Ordering::Relaxed);
        let w_c = UPDATE_PROF[1].swap(0, Ordering::Relaxed);
        let s_us = UPDATE_PROF[2].swap(0, Ordering::Relaxed);
        let s_c = UPDATE_PROF[3].swap(0, Ordering::Relaxed);
        let nw_us = UPDATE_PROF[4].swap(0, Ordering::Relaxed);
        let nw_c = UPDATE_PROF[5].swap(0, Ordering::Relaxed);
        let nw_b = UPDATE_PROF[6].swap(0, Ordering::Relaxed);
        tracing::info!(
            target: "victory_gpu::host",
            "[LSD-XRAY][UPDATE-15S] watch={:.1}ms(c={w_c}) stale={:.1}ms(c={s_c}) not_watched={:.1}ms(c={nw_c}, {:.1}MB)",
            w_us as f64 / 1000.0,
            s_us as f64 / 1000.0,
            nw_us as f64 / 1000.0,
            nw_b as f64 / (1024.0 * 1024.0),
        );
        let rf_filt = RF_PROF[0].swap(0, Ordering::Relaxed);
        let rf_ask = RF_PROF[1].swap(0, Ordering::Relaxed);
        let rf_wide = RF_PROF[2].swap(0, Ordering::Relaxed);
        let rf_sp = RF_PROF[3].swap(0, Ordering::Relaxed);
        let rf_tx = RF_PROF[4].swap(0, Ordering::Relaxed);
        let rf_fl = RF_PROF[5].swap(0, Ordering::Relaxed);
        let rf_tx_sum = RF_PROF[6].swap(0, Ordering::Relaxed);
        let rf_sp_sum = RF_PROF[7].swap(0, Ordering::Relaxed);
        let rf_max_sum = RF_PROF[8].swap(0, Ordering::Relaxed);
        tracing::info!(
            target: "victory_gpu::host",
            "[LSD-XRAY][RF-15S] flushes={rf_fl} filter={:.1}ms ask_ahead={:.1}ms wide={:.1}ms (dirty_spans={rf_sp}, due_tex={rf_tx}) | tex_sum={:.1}ms span_sum={:.1}ms sum_max_item={:.1}ms",
            rf_filt as f64 / 1000.0,
            rf_ask as f64 / 1000.0,
            rf_wide as f64 / 1000.0,
            rf_tx_sum as f64 / 1000.0,
            rf_sp_sum as f64 / 1000.0,
            rf_max_sum as f64 / 1000.0,
        );
        if let Ok(mut map) = rf_top_table().lock() {
            let mut rf_rows: Vec<(u64, u64, u64, u64)> = map
                .drain()
                .map(|(va, (len, calls, us))| (va, len, calls, us))
                .collect();
            rf_rows.sort_unstable_by(|a, b| b.3.cmp(&a.3));
            for (i, (va, len, calls, us)) in rf_rows.iter().take(10).enumerate() {
                tracing::info!(
                    target: "victory_gpu::host",
                    "[LSD-XRAY][RF-TOP #{:02}] va={va:#012x} len={:7} KB calls={calls:<6} time={:7.1} ms",
                    i + 1,
                    len / 1024,
                    *us as f64 / 1000.0,
                );
            }
        }
        let ps: [u64; 10] = std::array::from_fn(|i| PUSH_SKIP_PROF[i].swap(0, Ordering::Relaxed));
        tracing::info!(
            target: "victory_gpu::host",
            "[LSD-XRAY][PS-15S] hit={} place={} writ={} pend={} s05_gen={} g09_gen={} g09_ung={} g09_unc={} oth_arena={} title_wr={}",
            ps[0], ps[1], ps[2], ps[3], ps[4], ps[5], ps[6], ps[7], ps[8], ps[9],
        );
        tracing::info!(
            target: "victory_gpu::host",
            "[LSD-XRAY][COPYUP-15S] buffers={} total_time={:.1} ms copied={:.1} MB | 32b={:.1}ms({:.0}MB,c={}) stream05={:.1}ms({:.0}MB,c={}) gfx09={:.1}ms({:.0}MB,c={}) wc0a={:.1}ms({:.0}MB,c={}) oth={:.1}ms",
            rows.len(),
            total_us as f64 / 1000.0,
            total_mb,
            arena_us[0] as f64 / 1000.0, arena_bytes[0] as f64 / (1024.0 * 1024.0), arena_calls[0],
            arena_us[1] as f64 / 1000.0, arena_bytes[1] as f64 / (1024.0 * 1024.0), arena_calls[1],
            arena_us[2] as f64 / 1000.0, arena_bytes[2] as f64 / (1024.0 * 1024.0), arena_calls[2],
            arena_us[3] as f64 / 1000.0, arena_bytes[3] as f64 / (1024.0 * 1024.0), arena_calls[3],
            arena_us[4] as f64 / 1000.0,
        );
        if gfx09_on() {
            let g_ul = GFX09_STATS[0].swap(0, Ordering::Relaxed);
            let g_um = GFX09_STATS[1].swap(0, Ordering::Relaxed);
            let g_kn = GFX09_STATS[2].swap(0, Ordering::Relaxed);
            let g_pg = GFX09_STATS[3].swap(0, Ordering::Relaxed);
            tracing::info!(
                target: "victory_gpu::host",
                "[LSD-GFX09-15S] unlock={g_ul} unmap={g_um} kernel={g_kn} dirty_64k_pages={g_pg} ({:.1} MB)",
                (g_pg * 65536) as f64 / (1024.0 * 1024.0),
            );
        }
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

    // 5B. Ground-truth write-churn & guest writer probe dump (`VICTORY_LSD_WRITE_PROBE=1`)
    if write_probe_on() {
        let g: [u64; 12] = std::array::from_fn(|i| S05_GUARD_STAT[i].swap(0, Ordering::Relaxed));
        let s: [u64; 6] = std::array::from_fn(|i| S05_STALE_STAT[i].swap(0, Ordering::Relaxed));
        tracing::info!(
            target: "victory_gpu::host",
            "[LSD-WPROBE][S05-GUARD] clean_fast={} unsettled={} beside={} prot_clean={} prot_cov={} prot_UNCOV={} foreign={} left_alone={} RESTS={} new_guard={} remapped={} views_map={}",
            g[0], g[1], g[2], g[3], g[4], g[5], g[6], g[7], g[8], g[9], g[10], g[11]
        );
        tracing::info!(
            target: "victory_gpu::host",
            "[LSD-WPROBE][S05-STALE] first_pg={} again_pg={} win_calls={} buf_calls={} first_MB={:.1} again_MB={:.1}",
            s[0], s[1], s[2], s[3],
            s[4] as f64 / (1024.0 * 1024.0),
            s[5] as f64 / (1024.0 * 1024.0),
        );
        if let Ok(mut map) = s05_fault_sites().lock() {
            let mut sites: Vec<((u64, u64), (u64, u64))> = map.drain().collect();
            sites.sort_by(|a, b| b.1.0.cmp(&a.1.0));
            for (i, ((rva, caller), (hits, va))) in sites.iter().take(25).enumerate() {
                tracing::info!(
                    target: "victory_gpu::host",
                    "[LSD-WPROBE][S05-FAULT #{:02}] hits={hits:<6} rip=GAME+{rva:#x} caller=GAME+{caller:#x} sample_va={va:#012x}",
                    i + 1
                );
            }
        }
        if let Ok(map) = write_probe_table().lock() {
            let mut rows: Vec<(&'static str, u64, u64, u64, u64, u64, u64)> = Vec::new();
            for (&buf_start, e) in map.iter() {
                for (&(rva, caller), &(hits, off)) in e.writes.iter() {
                    rows.push((e.arena, buf_start, e.len, off, rva, caller, hits));
                }
            }
            rows.sort_by(|a, b| b.6.cmp(&a.6));
            for (i, (arena, va, len, off, rva, caller, hits)) in rows.iter().filter(|r| r.0 == "32b").take(10).enumerate() {
                tracing::info!(
                    target: "victory_gpu::host",
                    "[LSD-WPROBE][{arena:<5} #{:02}] buf={va:#012x} len={}KB off={off:#x} hits={hits:<4} rip=GAME+{rva:#x} caller=GAME+{caller:#x}",
                    i + 1, len >> 10
                );
            }
            for (i, (arena, va, len, off, rva, caller, hits)) in rows.iter().filter(|r| r.0 != "32b").take(20).enumerate() {
                tracing::info!(
                    target: "victory_gpu::host",
                    "[LSD-WPROBE][{arena:<5} #{:02}] buf={va:#012x} len={}KB off={off:#x} hits={hits:<4} rip=GAME+{rva:#x} caller=GAME+{caller:#x}",
                    i + 1, len >> 10
                );
            }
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

/// Victory-LSD (`VICTORY_LSD_HEAP_WRITER_PROBE=1`): rate-limited `PAGE_GUARD` VEH
/// probe on the shader-visible descriptor heap to enumerate the exact guest RIPs /
/// callers that raw-write descriptors into placed shader-visible heaps.
pub(crate) fn heap_writer_probe_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LSD_HEAP_WRITER_PROBE").is_some_and(|v| v == "1"))
}

static HEAP_PROBE_START: AtomicU64 = AtomicU64::new(0);
static HEAP_PROBE_END: AtomicU64 = AtomicU64::new(0);
static HEAP_PROBE_VEH_INSTALLED: AtomicBool = AtomicBool::new(false);
static HEAP_PROBE_ARMED: AtomicU64 = AtomicU64::new(0);
static HEAP_PROBE_LAST_ARM_MS: AtomicU64 = AtomicU64::new(0);
static HEAP_PROBE_LAST_LOG_MS: AtomicU64 = AtomicU64::new(0);
static HEAP_PROBE_TOTAL_HITS: AtomicU64 = AtomicU64::new(0);
static HEAP_PROBE_READ_HITS: AtomicU64 = AtomicU64::new(0);

fn heap_writer_table() -> &'static Mutex<HashMap<(u64, u64, u64), (u64, u64)>> {
    static MAP: OnceLock<Mutex<HashMap<(u64, u64, u64), (u64, u64)>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn ensure_heap_writer_veh() {
    if HEAP_PROBE_VEH_INSTALLED.swap(true, Ordering::AcqRel) {
        return;
    }
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH,
        EXCEPTION_POINTERS, RtlCaptureStackBackTrace,
    };
    const STATUS_ACCESS_VIOLATION: i32 = 0xC000_0005u32 as i32;

    unsafe extern "system" fn on_heap_guard(info: *mut EXCEPTION_POINTERS) -> i32 {
        let rec = unsafe { &*(*info).ExceptionRecord };
        if rec.ExceptionCode != STATUS_ACCESS_VIOLATION || rec.NumberParameters < 2 {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let access = rec.ExceptionInformation[0]; // 0=READ, 1=WRITE
        if access != 1 {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let fault_va = rec.ExceptionInformation[1] as u64;
        let hs = HEAP_PROBE_START.load(Ordering::Relaxed);
        let he = HEAP_PROBE_END.load(Ordering::Relaxed);
        if hs == 0 || fault_va < hs || fault_va >= he {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        // Immediately restore PAGE_READWRITE on this 4 KiB page so execution continues.
        let page = (fault_va & !0xfff) as *const std::ffi::c_void;
        let mut old = 0u32;
        unsafe {
            use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};
            VirtualProtect(page, 4096, PAGE_READWRITE, &mut old);
        }
        HEAP_PROBE_TOTAL_HITS.fetch_add(1, Ordering::Relaxed);
        let rip = unsafe { (*(*info).ContextRecord).Rip };
        let rip_rva = to_guest_rva(rip).unwrap_or(0);
        let mut c1 = 0u64;
        let mut c2 = 0u64;
        let mut frames = [std::ptr::null_mut(); 10];
        let n = unsafe { RtlCaptureStackBackTrace(1, frames.len() as u32, frames.as_mut_ptr(), std::ptr::null_mut()) } as usize;
        for &f in &frames[..n] {
            if let Some(g) = to_guest_rva(f as u64) {
                if g == rip_rva {
                    continue;
                }
                if c1 == 0 {
                    c1 = g;
                } else if g != c1 {
                    c2 = g;
                    break;
                }
            }
        }
        if let Ok(mut map) = heap_writer_table().try_lock() {
            let slot = (fault_va - hs) / 32;
            let e = map.entry((rip_rva, c1, c2)).or_insert((0, slot));
            e.0 = e.0.saturating_add(1);
        }
        EXCEPTION_CONTINUE_EXECUTION
    }
    unsafe {
        AddVectoredExceptionHandler(1, Some(on_heap_guard));
    }
    tracing::info!(target: "victory_gpu::host", "[LSD-HEAP-WRITERS] installed PAGE_READONLY VEH");
}

pub(crate) fn probe_heap_writers(heap_start: u64, heap_end: u64, dirty_ranges: &[(usize, usize)]) {
    if !heap_writer_probe_on() || dirty_ranges.is_empty() {
        return;
    }
    // Track the primary CBV/SRV/UAV shader-visible heap (largest heap).
    let prev_s = HEAP_PROBE_START.load(Ordering::Relaxed);
    let prev_e = HEAP_PROBE_END.load(Ordering::Relaxed);
    if heap_end.saturating_sub(heap_start) > prev_e.saturating_sub(prev_s) {
        HEAP_PROBE_START.store(heap_start, Ordering::Relaxed);
        HEAP_PROBE_END.store(heap_end, Ordering::Relaxed);
    }
    if HEAP_PROBE_START.load(Ordering::Relaxed) != heap_start {
        return;
    }
    ensure_heap_writer_veh();
    let now = write_probe_now_ms();
    let last_arm = HEAP_PROBE_LAST_ARM_MS.load(Ordering::Relaxed);
    if now.saturating_sub(last_arm) >= 200
        && HEAP_PROBE_LAST_ARM_MS
            .compare_exchange(last_arm, now, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    {
        let seq = HEAP_PROBE_ARMED.fetch_add(1, Ordering::Relaxed) as usize;
        // Arm up to 8 dirty 4 KiB pages per 200ms window as PAGE_READONLY (zero read faults!).
        let step = (dirty_ranges.len() / 8).max(1);
        let mut armed = 0usize;
        for idx in (0..dirty_ranges.len()).step_by(step) {
            if armed >= 8 {
                break;
            }
            let (ra, _) = dirty_ranges[(idx + seq) % dirty_ranges.len()];
            let page = (ra & !0xfff) as *const std::ffi::c_void;
            unsafe {
                use windows_sys::Win32::System::Memory::{
                    MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_READONLY, PAGE_READWRITE, VirtualProtect,
                    VirtualQuery,
                };
                let mut mbi: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
                if VirtualQuery(page, &mut mbi, std::mem::size_of_val(&mbi)) != 0
                    && mbi.State == MEM_COMMIT
                    && (mbi.Protect & PAGE_GUARD) == 0
                    && (mbi.Protect & 0xff) == PAGE_READWRITE
                {
                    let mut old = 0u32;
                    if VirtualProtect(page, 4096, PAGE_READONLY, &mut old) != 0 {
                        armed += 1;
                    }
                }
            }
        }
    }
    let last_log = HEAP_PROBE_LAST_LOG_MS.load(Ordering::Relaxed);
    if now.saturating_sub(last_log) >= 10_000
        && HEAP_PROBE_LAST_LOG_MS
            .compare_exchange(last_log, now, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    {
        let total_w = HEAP_PROBE_TOTAL_HITS.load(Ordering::Relaxed);
        let total_r = HEAP_PROBE_READ_HITS.load(Ordering::Relaxed);
        let mut rows: Vec<(u64, u64, u64, u64, u64)> = {
            let map = heap_writer_table().lock().unwrap_or_else(|e| e.into_inner());
            map.iter().map(|(&(r, c1, c2), &(hits, slot))| (hits, r, c1, c2, slot)).collect()
        };
        rows.sort_by(|a, b| b.0.cmp(&a.0));
        tracing::info!(
            target: "victory_gpu::host",
            "[LSD-HEAP-WRITERS] heap={heap_start:#012x}..{heap_end:#012x} unique_stacks={} write_hits={total_w} read_hits={total_r}",
            rows.len()
        );
        for (i, (hits, r, c1, c2, slot)) in rows.iter().take(20).enumerate() {
            tracing::info!(
                target: "victory_gpu::host",
                "[LSD-HEAP-WRITERS] #{:02} hits={hits:<5} rip=+{r:#x} <- +{c1:#x} <- +{c2:#x} sample_slot={slot}",
                i + 1
            );
        }
    }
}

#[cfg(test)]
mod readback_tests {
    use super::*;

    #[test]
    fn interval_insert_overlap_cover_remove() {
        let mut r = Vec::new();
        assert!(!intervals_overlap(&r, 10, 20));
        assert!(!intervals_cover(&r, 10, 20));

        // Insert disjoint intervals out of order
        assert!(intervals_insert(&mut r, 100, 200));
        assert!(intervals_insert(&mut r, 10, 20));
        assert!(intervals_insert(&mut r, 50, 60));
        assert_eq!(r, vec![(10, 20), (50, 60), (100, 200)]);

        // Duplicate/subrange insert is a no-op
        assert!(!intervals_insert(&mut r, 12, 18));
        assert!(!intervals_insert(&mut r, 100, 200));

        // Overlap & cover boundary checks
        assert!(intervals_overlap(&r, 19, 25));
        assert!(!intervals_overlap(&r, 20, 50));
        assert!(intervals_overlap(&r, 45, 51));
        assert!(intervals_cover(&r, 10, 20));
        assert!(intervals_cover(&r, 120, 180));
        assert!(!intervals_cover(&r, 15, 25));
        assert!(!intervals_cover(&r, 5, 20));

        // Touching coalesce
        assert!(intervals_insert(&mut r, 20, 50));
        assert_eq!(r, vec![(10, 60), (100, 200)]);

        // Multi-interval bridge
        assert!(intervals_insert(&mut r, 55, 110));
        assert_eq!(r, vec![(10, 200)]);

        // Split middle
        assert!(intervals_remove(&mut r, 50, 100));
        assert_eq!(r, vec![(10, 50), (100, 200)]);
        assert!(!intervals_overlap(&r, 50, 100));
        assert!(intervals_overlap(&r, 49, 51));
        assert!(intervals_overlap(&r, 99, 101));

        // Trim left & right across gap
        assert!(intervals_remove(&mut r, 40, 120));
        assert_eq!(r, vec![(10, 40), (120, 200)]);

        // No-op remove in gap
        assert!(!intervals_remove(&mut r, 40, 120));

        // Remove all
        assert!(intervals_remove(&mut r, 0, 300));
        assert!(r.is_empty());
    }
}
