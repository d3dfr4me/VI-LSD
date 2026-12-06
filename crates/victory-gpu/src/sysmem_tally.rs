//! Victory-LSD (`VICTORY_LSD_RAM_XRAY=1`): bytes alive of the card buffers we
//! make in the PC's memory (upload, shared, read-back), so the RAM X-ray can
//! tell them apart from what the driver keeps there itself (DXGI's non-local
//! usage less these). Each buffer carries a small COM token as private data;
//! D3D12 releases it when the buffer is destroyed, wherever that happens, and
//! the token takes its bytes off the tally. Off: nothing is attached.

use std::ffi::c_void;
use std::collections::HashMap;
use std::panic::Location;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
use windows::core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface};

/// Kinds tallied: upload, shared (custom L0 write-back), read-back.
pub(crate) const UPLOAD: usize = 0;
pub(crate) const SHARED: usize = 1;
pub(crate) const READBACK: usize = 2;
const KINDS: usize = 3;

static BYTES: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
static COUNT: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];

/// Bytes and count alive by the place that asked for them (kind, file, line).
type Site = (usize, &'static str, u32);
static SITES: Mutex<Option<HashMap<Site, (u64, u64)>>> = Mutex::new(None);

fn site_add(site: Site, bytes: u64) {
    let mut sites = SITES.lock().unwrap_or_else(|e| e.into_inner());
    let e = sites.get_or_insert_with(HashMap::new).entry(site).or_default();
    e.0 += bytes;
    e.1 += 1;
}

fn site_sub(site: Site, bytes: u64) {
    let mut sites = SITES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(e) = sites.as_mut().and_then(|m| m.get_mut(&site)) {
        e.0 = e.0.saturating_sub(bytes);
        e.1 = e.1.saturating_sub(1);
    }
}

/// Private-data key of the token ({5c1f3a8e-7d2b-4e61-9a0c-3b8d6f2e4a17}).
const KEY: GUID = GUID::from_u128(0x5c1f3a8e_7d2b_4e61_9a0c_3b8d6f2e4a17);

fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LSD_RAM_XRAY").is_some_and(|v| v == "1"))
}

#[repr(C)]
struct Token {
    vtbl: *const IUnknown_Vtbl,
    refs: AtomicU32,
    kind: usize,
    bytes: u64,
    site: Site,
}

static VTBL: IUnknown_Vtbl = IUnknown_Vtbl {
    QueryInterface: query_interface,
    AddRef: add_ref,
    Release: release,
};

unsafe extern "system" fn query_interface(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return HRESULT(0x8000_4003u32 as i32); // E_POINTER
    }
    // SAFETY: D3D12 passes a valid IID pointer.
    if !iid.is_null() && unsafe { *iid } == IUnknown::IID {
        // SAFETY: `this` is a live token.
        unsafe {
            add_ref(this);
            *out = this;
        }
        return HRESULT(0);
    }
    // SAFETY: checked non-null.
    unsafe { *out = std::ptr::null_mut() };
    HRESULT(0x8000_4002u32 as i32) // E_NOINTERFACE
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: `this` is a live token.
    let token = unsafe { &*(this as *const Token) };
    token.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: `this` is a live token.
    let token = unsafe { &*(this as *const Token) };
    let left = token.refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        BYTES[token.kind].fetch_sub(token.bytes, Ordering::Relaxed);
        COUNT[token.kind].fetch_sub(1, Ordering::Relaxed);
        site_sub(token.site, token.bytes);
        // SAFETY: made by `Box::into_raw` in `track`; the last reference.
        drop(unsafe { Box::from_raw(this as *mut Token) });
    }
    left
}

/// Tallies `buffer`, of `size` bytes asked for, as `kind` until it is
/// destroyed. Committed buffers take whole 64 KiB pieces.
/// `site`: where the helper that made it was called from.
pub(crate) fn track(buffer: &ID3D12Resource, kind: usize, size: u64, site: &'static Location<'static>) {
    if !on() || kind >= KINDS {
        return;
    }
    let bytes = size.max(1).next_multiple_of(64 << 10);
    let site = (kind, site.file(), site.line());
    site_add(site, bytes);
    let token = Box::into_raw(Box::new(Token {
        vtbl: &VTBL,
        refs: AtomicU32::new(1),
        kind,
        bytes,
        site,
    }));
    BYTES[kind].fetch_add(bytes, Ordering::Relaxed);
    COUNT[kind].fetch_add(1, Ordering::Relaxed);
    // SAFETY: a COM object with one reference, which `unknown` owns from here.
    let unknown = unsafe { IUnknown::from_raw(token.cast()) };
    // SAFETY: plain call on a live buffer; D3D12 takes its own reference and
    // releases it when the buffer goes. If it refuses, dropping `unknown`
    // takes the bytes off again.
    let _ = unsafe { buffer.SetPrivateDataInterface(&KEY, &unknown) };
}

/// Bytes and count alive per kind: upload, shared, read-back.
pub(crate) fn alive() -> [(u64, u64); KINDS] {
    std::array::from_fn(|k| (BYTES[k].load(Ordering::Relaxed), COUNT[k].load(Ordering::Relaxed)))
}

/// The `n` places holding the most bytes alive, as `kind@file:line=MB/count`.
pub(crate) fn top_sites(n: usize) -> String {
    const NAMES: [&str; KINDS] = ["up", "sh", "rb"];
    let sites = SITES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(map) = sites.as_ref() else {
        return String::new();
    };
    let mut v: Vec<(&Site, &(u64, u64))> = map.iter().filter(|(_, e)| e.0 > 0).collect();
    v.sort_unstable_by(|a, b| b.1.0.cmp(&a.1.0));
    v.iter()
        .take(n)
        .map(|((k, file, line), (bytes, count))| {
            let file = file.rsplit(['/', '\\']).next().unwrap_or(file);
            format!("{}@{file}:{line}={}MB/{count}", NAMES[*k], bytes >> 20)
        })
        .collect::<Vec<_>>()
        .join(" ")
}
