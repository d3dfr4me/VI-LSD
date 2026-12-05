//! What a play log needs said about the start it came from: the build, the
//! switches and the PC. Written once per start under the target
//! `victory_sysinfo`, which `victory_core::logging` keeps on whatever
//! `VICTORY_LOG` says. No machine or account name is written, and the user
//! profile folder is shown as `%USERPROFILE%`.

use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIDevice, IDXGIFactory1};
use windows::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW};
use windows::core::{Interface, PCWSTR};
use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

macro_rules! say {
    ($($arg:tt)*) => { tracing::info!(target: "victory_sysinfo", $($arg)*) };
}

/// Logs the build, the command line, every `VICTORY_*` variable and the PC.
pub fn log(version: &str, commit: Option<&str>) {
    say!("build: version {version}, commit {}", commit.unwrap_or("unknown"));
    let args: Vec<String> = std::env::args_os().map(|a| private(&a.to_string_lossy())).collect();
    say!("command line: {args:?}");

    let mut flags: Vec<(String, String)> = std::env::vars_os()
        .map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()))
        .filter(|(k, _)| k.starts_with("VICTORY_") || k == "RUST_LOG")
        .collect();
    flags.sort();
    say!("flags: {} set", flags.len());
    for (name, value) in &flags {
        say!("flag {name}={}", private(value));
    }

    system();
    adapters();
    display();
    disks();
}

/// `text` with the user profile folder (it holds the account's name) hidden.
fn private(text: &str) -> String {
    let Ok(home) = std::env::var("USERPROFILE") else { return text.to_string() };
    if home.is_empty() {
        return text.to_string();
    }
    // (ASCII lowering keeps every byte where it was.)
    let (low, home) = (text.to_ascii_lowercase().replace('/', "\\"), home.to_ascii_lowercase());
    let (mut out, mut from) = (String::new(), 0);
    for (at, found) in low.match_indices(&home) {
        out.push_str(&text[from..at]);
        out.push_str("%USERPROFILE%");
        from = at + found.len();
    }
    out.push_str(&text[from..]);
    out
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// A value under `HKEY_LOCAL_MACHINE`, of the kind `flags` allows.
fn registry<const N: usize>(key: &str, name: &str, flags: u32) -> Option<[u16; N]> {
    let mut data = [0u16; N];
    let mut size = size_of_val(&data) as u32;
    // SAFETY: zero-ended names, and a buffer of the size the call is told.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            wide(key).as_ptr(),
            wide(name).as_ptr(),
            flags,
            std::ptr::null_mut(),
            data.as_mut_ptr().cast(),
            &raw mut size,
        )
    };
    (status == 0).then_some(data)
}

fn registry_text(key: &str, name: &str) -> String {
    registry::<128>(key, name, RRF_RT_REG_SZ).map_or_else(
        || "unknown".into(),
        |data| String::from_utf16_lossy(&data).trim_end_matches('\0').trim().to_string(),
    )
}

fn registry_number(key: &str, name: &str) -> Option<u32> {
    registry::<2>(key, name, RRF_RT_REG_DWORD).map(|d| u32::from(d[0]) | u32::from(d[1]) << 16)
}

/// Windows, the processor and the PC's memory.
fn system() {
    const WINDOWS: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    // 2: hardware-accelerated GPU scheduling on, 1: off.
    let scheduling = registry_number(r"SYSTEM\CurrentControlSet\Control\GraphicsDrivers", "HwSchMode");
    say!(
        "Windows: build {}.{} ({}), GPU scheduling mode {scheduling:?}",
        registry_text(WINDOWS, "CurrentBuild"),
        registry_number(WINDOWS, "UBR").unwrap_or(0),
        registry_text(WINDOWS, "DisplayVersion"),
    );
    say!(
        "CPU: {}, {} logical processors",
        registry_text(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0", "ProcessorNameString"),
        std::thread::available_parallelism().map_or(0, |n| n.get()),
    );
    // SAFETY: a structure of the size the call is told.
    let memory = unsafe {
        let mut status: MEMORYSTATUSEX = std::mem::zeroed();
        status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        (GlobalMemoryStatusEx(&raw mut status) != 0).then_some(status)
    };
    if let Some(m) = memory {
        say!(
            "RAM: {} MB, {} MB free; commit limit (RAM and page file) {} MB, {} MB free",
            m.ullTotalPhys >> 20,
            m.ullAvailPhys >> 20,
            m.ullTotalPageFile >> 20,
            m.ullAvailPageFile >> 20,
        );
    }
}

/// Every graphics adapter, with its memory and driver.
fn adapters() {
    // SAFETY: plain DXGI queries.
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            say!("GPU: no DXGI factory");
            return;
        };
        for i in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(i) else { break };
            let Ok(d) = adapter.GetDesc1() else { continue };
            let len = d.Description.iter().position(|&c| c == 0).unwrap_or(d.Description.len());
            let driver = adapter.CheckInterfaceSupport(&IDXGIDevice::IID).map_or_else(
                |_| "unknown".into(),
                |v| format!("{}.{}.{}.{}", v >> 48, (v >> 32) & 0xffff, (v >> 16) & 0xffff, v & 0xffff),
            );
            say!(
                "GPU {i}: {}, vendor {:04x} device {:04x}, {} MB of its own, {} MB shared, driver {driver}{}",
                String::from_utf16_lossy(&d.Description[..len]),
                d.VendorId,
                d.DeviceId,
                d.DedicatedVideoMemory >> 20,
                d.SharedSystemMemory >> 20,
                // DXGI_ADAPTER_FLAG_SOFTWARE
                if d.Flags & 2 != 0 { " (software)" } else { "" },
            );
        }
    }
}

/// The primary display's mode.
fn display() {
    let mut mode = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
    // SAFETY: a structure of the size it says; no name: the primary display.
    if unsafe { EnumDisplaySettingsW(PCWSTR::null(), ENUM_CURRENT_SETTINGS, &mut mode) }.as_bool() {
        say!("display: {}x{} at {} Hz", mode.dmPelsWidth, mode.dmPelsHeight, mode.dmDisplayFrequency);
    }
}

/// Free space where the game, the cache, the data and the log are.
fn disks() {
    for name in ["VICTORY_GAME_DIR", "VICTORY_CACHE_DIR", "VICTORY_DATA_DIR", "VICTORY_LOG_FILE"] {
        let Some(path) = std::env::var_os(name) else { continue };
        let path = std::path::PathBuf::from(path);
        // The first of the path and its parents that is a folder there.
        let Some(folder) = path.ancestors().find(|p| p.is_dir()) else { continue };
        let (mut free, mut total) = (0u64, 0u64);
        // SAFETY: a zero-ended path, and two numbers to write.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide(&folder.to_string_lossy()).as_ptr(),
                &raw mut free,
                &raw mut total,
                std::ptr::null_mut(),
            )
        };
        if ok != 0 {
            say!("disk of {name}: {} GB free of {} GB", free >> 30, total >> 30);
        }
    }
}
