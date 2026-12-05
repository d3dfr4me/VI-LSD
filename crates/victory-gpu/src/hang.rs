//! The hang watchdog (on unless `VICTORY_LSD_HANG_WATCH=0`): while no frame
//! has been presented for a second, says once a second what the process was
//! doing, at warn level so that a play session's log has it too.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, INVALID_HANDLE_VALUE, LocalFree};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetThreadDescription, GetThreadTimes, OpenThread,
    THREAD_QUERY_LIMITED_INFORMATION,
};

/// Presents so far.
static PRESENTS: AtomicU64 = AtomicU64::new(0);

/// Notes a present, and starts the watching thread with the first.
pub(crate) fn presented() {
    if PRESENTS.fetch_add(1, Relaxed) == 0 && std::env::var_os("VICTORY_LSD_HANG_WATCH").is_none_or(|v| v != "0") {
        let _ = std::thread::Builder::new().name("victory-hang".into()).spawn(watch);
    }
}

/// A thread's id, name and processor time so far, in 100 ns.
fn threads() -> Vec<(u32, String, u64)> {
    let mut out = Vec::new();
    // SAFETY: a snapshot of the system's threads, walked with an entry of the
    // size it asks for; each handle opened is closed, and the name freed.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return out;
        }
        let process = GetCurrentProcessId();
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        let mut more = Thread32First(snapshot, &raw mut entry);
        while more != 0 {
            if entry.th32OwnerProcessID == process {
                let thread = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, entry.th32ThreadID);
                if !thread.is_null() {
                    let mut t: [FILETIME; 4] = std::mem::zeroed();
                    let [made, ended, kernel, user] = &mut t;
                    if GetThreadTimes(thread, made, ended, kernel, user) != 0 {
                        let ticks = |f: &FILETIME| u64::from(f.dwHighDateTime) << 32 | u64::from(f.dwLowDateTime);
                        let mut name = String::new();
                        let mut text: *mut u16 = std::ptr::null_mut();
                        if GetThreadDescription(thread, &raw mut text) >= 0 && !text.is_null() {
                            let len = (0..256).take_while(|&i| *text.add(i) != 0).count();
                            name = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
                            LocalFree(text.cast());
                        }
                        out.push((entry.th32ThreadID, name, ticks(kernel) + ticks(user)));
                    }
                    CloseHandle(thread);
                }
            }
            more = Thread32Next(snapshot, &raw mut entry);
        }
        CloseHandle(snapshot);
    }
    out
}

/// Page faults so far, working set in MB, and the PC's free memory in MB.
fn memory() -> (u32, u64, u64) {
    // SAFETY: structures of the sizes the calls are told.
    unsafe {
        let mut counters: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        K32GetProcessMemoryInfo(GetCurrentProcess(), &raw mut counters, size_of::<PROCESS_MEMORY_COUNTERS>() as u32);
        let mut status: MEMORYSTATUSEX = std::mem::zeroed();
        status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        GlobalMemoryStatusEx(&raw mut status);
        (counters.PageFaultCount, counters.WorkingSetSize as u64 >> 20, status.ullAvailPhys >> 20)
    }
}

fn watch() {
    const STEP: Duration = Duration::from_millis(250);
    let (mut seen, mut since) = (PRESENTS.load(Relaxed), Instant::now());
    // While hung: the last sample, and when it was taken.
    let mut last: Option<(Instant, Vec<(u32, String, u64)>, u32, u64)> = None;
    loop {
        std::thread::sleep(STEP);
        let now = PRESENTS.load(Relaxed);
        if now != seen {
            if last.take().is_some() {
                tracing::warn!("[LSD-HANG] over: no frame for {:.1} s", since.elapsed().as_secs_f64());
            }
            (seen, since) = (now, Instant::now());
            continue;
        }
        if since.elapsed() < Duration::from_millis(750) {
            continue;
        }
        let Some((at, before, faults_before, drawn_before)) = &last else {
            last = Some((Instant::now(), threads(), memory().0, crate::draw::drawn()));
            continue;
        };
        if at.elapsed() < Duration::from_secs(1) {
            continue;
        }
        let secs = at.elapsed().as_secs_f64();
        let after = threads();
        let (faults, working, free) = memory();
        let drawn = crate::draw::drawn();
        let mut busy: Vec<(u64, &str, u32)> = after
            .iter()
            .filter_map(|(id, name, t)| {
                let was = before.iter().find(|(b, ..)| b == id).map_or(0, |b| b.2);
                (*t > was).then_some((t - was, name.as_str(), *id))
            })
            .collect();
        busy.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        let all: u64 = busy.iter().map(|b| b.0).sum();
        let top: Vec<String> = busy
            .iter()
            .take(8)
            .map(|&(t, name, id)| {
                let name = if name.is_empty() { format!("thread {id}") } else { name.to_string() };
                // (100 ns units: of one processor, in percent.)
                format!("{name}={:.0}%", t as f64 / secs / 1e5)
            })
            .collect();
        tracing::warn!(
            "[LSD-HANG] {:.1} s without a frame: processors busy {:.1}, page faults {:.0}/s, working set {working} MB, \
             free memory {free} MB, draws {:.0}/s | {}",
            since.elapsed().as_secs_f64(),
            all as f64 / secs / 1e7,
            f64::from(faults.wrapping_sub(*faults_before)) / secs,
            drawn.saturating_sub(*drawn_before) as f64 / secs,
            top.join(" ")
        );
        last = Some((Instant::now(), after, faults, drawn));
    }
}
