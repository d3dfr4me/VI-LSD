# VIctoryLSD launcher (native WPF, themed views and live operation status)
# Writes lsd-settings.json in the repository root.
Add-Type -AssemblyName PresentationFramework
Add-Type -AssemblyName PresentationCore
Add-Type -AssemblyName WindowsBase

Add-Type -TypeDefinition @"
using System;
using System.Collections.Concurrent;
using System.Collections.Generic;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text;

public static class WinDarkMode {
    [DllImport("dwmapi.dll", PreserveSig = true)]
    public static extern int DwmSetWindowAttribute(IntPtr hwnd, int attr, ref int attrValue, int attrSize);
    public static void Enable(IntPtr hwnd) {
        int useDark = 1;
        if (DwmSetWindowAttribute(hwnd, 20, ref useDark, sizeof(int)) != 0) {
            DwmSetWindowAttribute(hwnd, 19, ref useDark, sizeof(int));
        }
    }
}

public static class ModernFolderPicker {
    [ComImport, Guid("DC1C5A9C-E88A-4dde-A5A1-60F82A20AEF7")]
    private class FileOpenDialogCom {}

    [ComImport, Guid("42f85136-db7e-439c-85f1-e4075d135fc8"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    private interface IFileOpenDialog {
        [PreserveSig] int Show(IntPtr parent);
        void SetFileTypes(uint cFileTypes, IntPtr rgFilterSpec);
        void SetFileTypeIndex(uint iFileType);
        void GetFileTypeIndex(out uint piFileType);
        void Advise(IntPtr pfde, out uint pdwCookie);
        void Unadvise(uint dwCookie);
        void SetOptions(uint fos);
        void GetOptions(out uint pfos);
        void SetDefaultFolder(IShellItem psi);
        void SetFolder(IShellItem psi);
        void GetFolder(out IShellItem ppsi);
        void GetCurrentSelection(out IShellItem ppsi);
        void SetFileName([MarshalAs(UnmanagedType.LPWStr)] string pszName);
        void GetFileName([MarshalAs(UnmanagedType.LPWStr)] out string pszName);
        void SetTitle([MarshalAs(UnmanagedType.LPWStr)] string pszTitle);
        void SetOkButtonLabel([MarshalAs(UnmanagedType.LPWStr)] string pszText);
        void SetFileNameLabel([MarshalAs(UnmanagedType.LPWStr)] string pszLabel);
        void GetResult(out IShellItem ppsi);
    }

    [ComImport, Guid("43826D1E-E718-42EE-BC55-A1E261C37BFE"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    private interface IShellItem {
        void BindToHandler(IntPtr pbc, ref Guid bhid, ref Guid riid, out IntPtr ppv);
        void GetParent(out IShellItem ppsi);
        void GetDisplayName(uint sigdnName, [MarshalAs(UnmanagedType.LPWStr)] out string ppszName);
        void GetAttributes(uint sfgaoMask, out uint psfgaoAttribs);
        void Compare(IShellItem psi, uint hint, out int piOrder);
    }

    [DllImport("shell32.dll", CharSet = CharSet.Unicode, PreserveSig = true)]
    private static extern int SHCreateItemFromParsingName(string pszPath, IntPtr pbc, ref Guid riid, out IShellItem ppv);

    public static string Pick(IntPtr owner, string initialDir, string title) {
        var dlg = (IFileOpenDialog)new FileOpenDialogCom();
        uint opts;
        dlg.GetOptions(out opts);
        dlg.SetOptions(opts | 0x20u | 0x40u); // FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM
        if (!string.IsNullOrEmpty(title)) dlg.SetTitle(title);
        if (!string.IsNullOrEmpty(initialDir) && System.IO.Directory.Exists(initialDir)) {
            Guid iid = new Guid("43826D1E-E718-42EE-BC55-A1E261C37BFE");
            IShellItem folder;
            if (SHCreateItemFromParsingName(initialDir, IntPtr.Zero, ref iid, out folder) == 0 && folder != null) {
                dlg.SetFolder(folder);
            }
        }
        if (dlg.Show(owner) == 0) {
            IShellItem item;
            dlg.GetResult(out item);
            string path;
            item.GetDisplayName(0x80058000u, out path); // SIGDN_FILESYSPATH
            return path;
        }
        return null;
    }
}

public class AsyncProcessRunner {
    private Process _proc;
    private readonly ConcurrentQueue<string> _queue = new ConcurrentQueue<string>();
    private volatile bool _stdoutClosed = true;
    private volatile bool _stderrClosed = true;
    public bool IsRunning {
        get {
            try { return _proc != null && (!_proc.HasExited || !_stdoutClosed || !_stderrClosed); }
            catch { return false; }
        }
    }
    public bool HasPendingOutput { get { return !_queue.IsEmpty; } }
    public int? ExitCode {
        get { try { return _proc != null && _proc.HasExited ? (int?)_proc.ExitCode : null; } catch { return null; } }
    }
    public void Start(string fileName, string arguments, string workingDir) {
        if (IsRunning) throw new InvalidOperationException("Another operation is already running.");
        if (_proc != null) { _proc.Dispose(); _proc = null; }
        string discarded;
        while (_queue.TryDequeue(out discarded)) {}
        var psi = new ProcessStartInfo {
            FileName = fileName, Arguments = arguments, WorkingDirectory = workingDir,
            UseShellExecute = false, CreateNoWindow = true,
            RedirectStandardOutput = true, RedirectStandardError = true,
            StandardOutputEncoding = Encoding.UTF8, StandardErrorEncoding = Encoding.UTF8
        };
        psi.EnvironmentVariables["PYTHONUNBUFFERED"] = "1";
        var process = new Process { StartInfo = psi };
        process.OutputDataReceived += (s, e) => { if (e.Data == null) _stdoutClosed = true; else _queue.Enqueue(e.Data); };
        process.ErrorDataReceived += (s, e) => { if (e.Data == null) _stderrClosed = true; else _queue.Enqueue("[ERR] " + e.Data); };
        _stdoutClosed = false; _stderrClosed = false;
        try {
            process.Start(); _proc = process;
            process.BeginOutputReadLine(); process.BeginErrorReadLine();
        } catch {
            _stdoutClosed = true; _stderrClosed = true;
            try { if (_proc != null && !_proc.HasExited) _proc.Kill(); } catch {}
            process.Dispose(); _proc = null;
            throw;
        }
    }
    public string Drain() {
        if (_queue.IsEmpty) return null;
        var sb = new StringBuilder();
        string line;
        int count = 0;
        while (count < 200 && _queue.TryDequeue(out line)) { sb.AppendLine(line); count++; }
        return sb.Length > 0 ? sb.ToString() : null;
    }
    public void Stop() {
        if (_proc == null || _proc.HasExited) return;
        // Request cancellation without blocking WPF's dispatcher/animations.
        using (var killer = Process.Start(new ProcessStartInfo {
            FileName = "taskkill.exe", Arguments = "/T /F /PID " + _proc.Id,
            UseShellExecute = false, CreateNoWindow = true,
            RedirectStandardOutput = true, RedirectStandardError = true
        })) {}
    }
}

public static class CpuInfo {
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GetLogicalProcessorInformationEx(int relationshipType, IntPtr buffer, ref uint returnLength);

    public static int GetPhysicalCoreCount() {
        try {
            uint len = 0;
            GetLogicalProcessorInformationEx(0, IntPtr.Zero, ref len); // RelationProcessorCore = 0
            if (len > 0) {
                IntPtr buf = Marshal.AllocHGlobal((int)len);
                try {
                    if (GetLogicalProcessorInformationEx(0, buf, ref len)) {
                        int count = 0;
                        long offset = 0;
                        while (offset < len) {
                            IntPtr cur = new IntPtr(buf.ToInt64() + offset);
                            int rel = Marshal.ReadInt32(cur, 0);
                            int size = Marshal.ReadInt32(cur, 4);
                            if (size <= 0) break;
                            if (rel == 0) count++;
                            offset += size;
                        }
                        if (count > 0) return count;
                    }
                } finally {
                    Marshal.FreeHGlobal(buf);
                }
            }
        } catch {}
        return Math.Max(2, Environment.ProcessorCount / 2);
    }
}
"@

$RepoRoot     = $PSScriptRoot
$SettingsPath = Join-Path $RepoRoot "lsd-settings.json"
$ExamplePath  = Join-Path $RepoRoot "lsd-settings.example.json"
$ChampPath    = Join-Path $RepoRoot "champ.txt"

$DefaultChampText = @"
# VIctoryLSD --champ settings (KEY=VALUE, one per line; empty value unsets)
# Lines starting with # (or text after #) are comments.

# === Frame Pacing & Window ===
# Minimum frame interval in microseconds (1000 = ~1 ms floor, uncapped feel)
VICTORY_FRAME_INTERVAL_US=1000
# Show live uptime + FPS/draws in the window title bar
VICTORY_CAPTION_UPTIME=1

# === VRAM Budget, Card Pools & Eviction ===
# *_PERCENT values are shares of the VRAM limit: what Windows currently allows,
# or VICTORY_VRAM_LIMIT_MB if set.
# Do not retain freed title allocations
VICTORY_KEEP_FREED=0
# Title memory window granularity in KiB
VICTORY_WINDOW_KB=128
# Cache hot title buffers on the GPU card (min 64 KiB, 1024 MiB cap)
VICTORY_CARD_BUFFERS=1
VICTORY_CARD_BUFFERS_MIN_KB=64
VICTORY_CARD_BUFFERS_MB=1024
# ReBAR/BAR window budget for LOOSE windows (overridden to 0 when LOOSE-in-RAM is on)
VICTORY_WINDOWS_BAR_MB=2048
# Max % of card budget used by textures before eviction kicks in
VICTORY_TEXTURE_ROOM_PERCENT=97
# Reserved card headroom for render targets + settle window (ms)
VICTORY_CARD_ROOM_FOR_TARGETS_MB=512
VICTORY_CARD_ROOM_FOR_TARGETS_SETTLE_MS=20000
# Evict idle texture slots under VRAM pressure (High/Low % set by preset or override)
VICTORY_SLOT_EVICT=1
# Periodically trim idle D3D12 command allocators every 10s
VICTORY_ALLOCATOR_TRIM=1
VICTORY_ALLOCATOR_TRIM_S=10
# Pack small buffers tightly under VRAM budget
VICTORY_BUDGET_PACK=1
# Wait for residency only on textures (avoids plain-buffer MakeResident stalls)
VICTORY_WAIT_RESIDENT=textures
# Cap recycled upload pool at 64 MiB (trims under RAM pressure)
VICTORY_UPLOAD_POOL_MB=64

# === Command Recording, Relay & Submission ===
# Background pipeline compilation worker threads
VICTORY_PIPELINE_WORKERS=4
# Raise helper thread priority (2 = above normal / high)
VICTORY_HELPER_PRIORITY=2
# Parallel thin command-list recording (5 worker threads)
VICTORY_THIN=1
VICTORY_THIN_THREADS=5
# Split/join parts & relay threads for command submission
VICTORY_JOIN_PARTS=4
VICTORY_RELAY=2
VICTORY_RELAY_COPY=1
# Wide copy-back path, rehashed card runs, and coalesced copies
VICTORY_WIDE_BACK=1
VICTORY_CARD_REHASH_RUNS=1
VICTORY_JOIN_COPIES=1
VICTORY_CARD_STEPS=2
VICTORY_CARD_AWAKE=1
# Indirect draw windowing & batching
VICTORY_INDIRECT_WINDOW=1
VICTORY_INDIRECT_BATCH=2
# Overlap uploads ahead of submission and show after present
VICTORY_UPLOAD_AHEAD=1
VICTORY_SHOW_AFTER=1
# Dedicated mapping thread
VICTORY_MAP_THREADS=1

# === Buffers, Staging & Copy-Back ===
# Keep write-combined shader writes on the card (>= 64 KiB, skip CPU copy-back)
VICTORY_WC_NO_BACK=1
VICTORY_WC_NO_BACK_MIN_KB=64
# Keep page-mapping copies without extra Windows views
VICTORY_SOFT_VIEWS=copies
# Do not pre-allocate buffers ahead of use
VICTORY_BUFFERS_AHEAD=0

# === Texture Pool & Uploads ===
# Pooled texture suballocation + non-blocking upload catchup
VICTORY_TEXTURE_POOL=1
VICTORY_RIPE_BLOCKS=0
VICTORY_TEXTURE_NO_WAIT=1
VICTORY_TEXTURE_CATCHUP=1
VICTORY_TEXTURE_STAGE_MS=16
VICTORY_LEVELS_ON_DEMAND=0
VICTORY_PRELUDE_UPLOADS=1
VICTORY_SHOW_NEW_LATER=1
# 4 KiB small-texture packing (big VRAM savings on 8 GB cards)
VICTORY_POOL_SMALL=1
VICTORY_TABLED_REREAD=1
VICTORY_QUEUE_HOST_TEXTURES=0

# === Descriptor Heap Sync ===
# Fast fine-grained in-place descriptor heap synchronization at submit
VICTORY_HEAP_SYNC_FIRST=1
VICTORY_SYNC_IN_PLACE=1
VICTORY_SPANS_QUICK=1
VICTORY_SYNC_FINE=1
VICTORY_HEAP_SYNC_AT_SUBMIT=1

# === Lighting, Shaders & Ray Tracing ===
# Ambient lighting approximation (replaces expensive RT passes)
VICTORY_AMBIENT=0.8
VICTORY_AMBIENT_MOST=4.0
VICTORY_AMBIENT_SETTLE=0
VICTORY_AMBIENT_REFLECT=0
VICTORY_AMBIENT_SPECULAR=1
VICTORY_AMBIENT_AIR=1.5
# Preserve console early-Z depth test
VICTORY_EARLY_DEPTH=1
# Skip decal heap defrag + heat-haze shaders
VICTORY_LEAVE_OUT=02384a60fda6f2d0,731a39171b568298
# Record used pipelines for `VIctoryLSD warm --used`
VICTORY_PIPELINE_BOOK=1
# Disable BVH raytrace hits; keep dead/gather-copy flags off
VICTORY_BVH_NO_HIT=1
VICTORY_RT_SKIP_DEAD=0
VICTORY_RT_SKIP_GATHER_COPY=0
# Disable expensive water light pass
VICTORY_WATER_LIGHT=0
# Use static samplers in pipeline library
VICTORY_LIBRARY_STATIC_SAMPLERS=1

# === VIctoryLSD Memory & Working-Set Trim ===
# Skip copy-back on giant 32-bit GPU heaps
VICTORY_LSD_GIANT_NO_BACK=all
# Texture hash cooldown & cadence (reduces CPU re-hashing)
VICTORY_LSD_TEX_COOL_FRAMES=2
VICTORY_LSD_TEX_HASH_EVERY=64
# Unmap eviction (0 on 8 GB+ champ; enabled automatically on < 8 GB preset)
VICTORY_LSD_UNMAP_EVICT=0
# Trim idle texture pools & offload COM drops to async reaper thread
VICTORY_LSD_TEX_POOL_TRIM=1
VICTORY_LSD_ASYNC_BURY=1
# BAR room cap % for LOOSE windows
VICTORY_LSD_BAR_ROOM_PERCENT=91
# Deduplicate LOOSE mappings & lazily allocate/decommit/trim staging
VICTORY_LSD_DEDUP_LOOSE=1
VICTORY_LSD_LAZY_STAGING=1
VICTORY_LSD_STAGING_DECOMMIT=1
VICTORY_LSD_STAGING_TRIM=1
# Lazy host command lists + trim idle list/prelude/send spare pools
VICTORY_LSD_LAZY_LIST_HOST=1
VICTORY_LSD_IDLE_LIST_CAP=64
VICTORY_LSD_PRELUDE_CAP=32
VICTORY_LSD_SEND_SPARE_MB=64
# Compact shader, DXIL, NVPH, and process heaps
VICTORY_LSD_SHADER_TRIM=1
VICTORY_LSD_DXIL_TRIM=1
VICTORY_LSD_NVPH_TRIM=1
VICTORY_LSD_HEAP_TRIM=1

# === VIctoryLSD GPU & CPU Performance Stack ===
# Ring hook, direct grcFrameHeap upload, smart barriers, dynamic mesh opt
VICTORY_LSD_RING_HOOK=1
VICTORY_LSD_FRAME_HEAP=1
VICTORY_LSD_SMART_BARRIERS=1
VICTORY_LSD_DYN_MESH=1
VICTORY_SEND_BAR=1
# Fast listed paths, submit thread priority, async prelude, work stealing
VICTORY_LSD_FAST_LISTED=1
VICTORY_LSD_SUBMIT_PRIO=1
VICTORY_LSD_ASYNC_PRELUDE=1
VICTORY_LSD_SUBMIT_STEAL=1
# Direct L0 readback, lock-free stream05, 4 KiB gfx09 sub-page tracking
VICTORY_LSD_EXACT_READBACK=1
VICTORY_LSD_STREAM05=1
VICTORY_LSD_GFX09=1
# Loose slot eviction, fast dynamic drops, indirect batch retention, direct cache
VICTORY_LSD_LOOSE_SLOT_EVICT=1
VICTORY_LSD_FAST_DYNAMIC_DROP=1
VICTORY_LSD_KEEP_INDIRECT_BATCH=1
VICTORY_LSD_DIRECT_CACHE=1
"@

function Load-ChampText {
    if (-not (Test-Path $ChampPath)) {
        [System.IO.File]::WriteAllText($ChampPath, ($DefaultChampText.TrimEnd() + "`n"), [System.Text.UTF8Encoding]::new($false))
    }
    return [System.IO.File]::ReadAllText($ChampPath, [System.Text.UTF8Encoding]::new($false))
}

function Test-WorkDirOutsideRepo([string]$candidatePath) {
    if ([string]::IsNullOrWhiteSpace($candidatePath)) { return $false }
    try {
        $normRepo = [System.IO.Path]::GetFullPath($RepoRoot).TrimEnd('\', '/')
        $normWork = [System.IO.Path]::GetFullPath($candidatePath.Trim()).TrimEnd('\', '/')
    } catch {
        return $false
    }
    if ($normWork.Equals($normRepo, [System.StringComparison]::OrdinalIgnoreCase)) {
        return $false
    }
    if ($normWork.StartsWith($normRepo + "\", [System.StringComparison]::OrdinalIgnoreCase)) {
        return $false
    }
    if (Test-Path (Join-Path $normWork ".victory-root")) {
        return $false
    }
    return $true
}

$PhysicalCores   = [CpuInfo]::GetPhysicalCoreCount()
$AutoThinDefault = [Math]::Max(1, [Math]::Min(7, $PhysicalCores - 1))
$AutoMapDefault  = if ($PhysicalCores -ge 9) { 2 } else { 1 }

function Load-Config {
    $defaults = [ordered]@{
        game_exe                 = ""
        victory_exe              = "target\release\VIctoryLSD.exe"
        work_dir                 = (Join-Path $env:LOCALAPPDATA "VIctoryLSD")
        cache_dir                = (Join-Path $env:LOCALAPPDATA "VIctoryLSD\cache")
        data_dir                 = (Join-Path $env:LOCALAPPDATA "VIctoryLSD\data")
        logs_dir                 = (Join-Path $env:LOCALAPPDATA "VIctoryLSD\logs")
        console_profile          = "series-s"
        vram_preset              = "8gb_champ"
        vram_limit_mb            = "auto"
        keep_loose_in_ram        = $false
        skip_bink                = $false
        xray_basic               = $false
        xray_advanced            = $false
        aggressive_sampled_evict = $false
        slot_evict_override      = $false
        slot_evict_high_percent  = 98
        slot_evict_low_percent   = 96
        auto_cpu_threads         = $true
        thin_threads             = $AutoThinDefault
        map_threads              = $AutoMapDefault
        dstorage_workers         = 0
        thread_priority          = "highest"
        dstorage_priority        = -1
        dlss_framegen            = $false
        fsr_framegen             = $false
        warm_used_only           = $true
        log_level                = "default"
        warm_shader_opt          = "63"
        cpu_target               = "native"
        champ_extra_flags        = ""
        launch_extra_flags       = "--champ"
        strip_ram_before_bench   = $false
        mem_hud_exe              = ""
        mem_hud_dir              = ""
        press_enter_exe          = ""
    }
    $srcPath = if (Test-Path $SettingsPath) { $SettingsPath } elseif (Test-Path $ExamplePath) { $ExamplePath } else { $null }
    if ($srcPath) {
        try {
            $loaded = Get-Content -Path $srcPath -Raw -Encoding UTF8 | ConvertFrom-Json
            foreach ($k in @($defaults.Keys)) {
                if ($null -ne $loaded.PSObject.Properties[$k]) {
                    $defaults[$k] = $loaded.$k
                }
            }
        } catch {}
    }
    if ($defaults["victory_exe"] -match '(^|\\|/)victory\.exe$') {
        $defaults["victory_exe"] = $defaults["victory_exe"] -replace 'victory\.exe$', 'VIctoryLSD.exe'
    }
    return $defaults
}

$cfg = Load-Config

$LayoutPath = Join-Path $RepoRoot "launcher.xaml"
if (-not (Test-Path -LiteralPath $LayoutPath -PathType Leaf)) {
    [System.Windows.MessageBox]::Show("launcher.xaml is missing. Keep launcher.xaml and the assets folder alongside lsd-setup.ps1.", "Launcher layout missing", "OK", "Error") | Out-Null
    return
}
[xml]$xaml = [System.IO.File]::ReadAllText($LayoutPath)

$reader = New-Object System.Xml.XmlNodeReader $xaml
$win = [Windows.Markup.XamlReader]::Load($reader)

$win.Add_SourceInitialized({
    $helper = New-Object System.Windows.Interop.WindowInteropHelper($win)
    [WinDarkMode]::Enable($helper.Handle)
})

# Bind controls
$pnlDev            = $win.FindName("pnlDev")
$btnMemHud         = $win.FindName("btnMemHud")
$btnMemHudBrowse   = $win.FindName("btnMemHudBrowse")
$btnDevHide        = $win.FindName("btnDevHide")
$btnToggleDev      = $win.FindName("btnToggleDev")
$imgBanner         = $win.FindName("imgBanner")
$pnlBannerFallback = $win.FindName("pnlBannerFallback")
$bannerPath = Join-Path $RepoRoot "banner.png"
if ($imgBanner -and (Test-Path -LiteralPath $bannerPath)) {
    $bmp = New-Object System.Windows.Media.Imaging.BitmapImage
    $bmp.BeginInit()
    $bmp.CacheOption = [System.Windows.Media.Imaging.BitmapCacheOption]::OnLoad
    $bmp.UriSource = New-Object System.Uri($bannerPath)
    $bmp.EndInit()
    $imgBanner.Source = $bmp
}
$tbGame            = $win.FindName("tbGame")
$tbVictory         = $win.FindName("tbVictory")
$tbWorkDir         = $win.FindName("tbWorkDir")
$btnGame           = $win.FindName("btnGame")
$btnVictory        = $win.FindName("btnVictory")
$btnWorkDir        = $win.FindName("btnWorkDir")
$cbProfile         = $win.FindName("cbProfile")
$tbCpu             = $win.FindName("tbCpu")
$rbUnder8          = $win.FindName("rbUnder8")
$rb8Champ          = $win.FindName("rb8Champ")
$rbOver8           = $win.FindName("rbOver8")
$chkLooseRam       = $win.FindName("chkLooseRam")
$chkSkipBink       = $win.FindName("chkSkipBink")
$chkXray           = $win.FindName("chkXray")
$chkXrayFull       = $win.FindName("chkXrayFull")
$chkEvictOverride  = $win.FindName("chkEvictOverride")
$lblHigh           = $win.FindName("lblHigh")
$lblLow            = $win.FindName("lblLow")
$tbHigh            = $win.FindName("tbHigh")
$tbLow             = $win.FindName("tbLow")
$tbVramLimit       = $win.FindName("tbVramLimit")
$chkAggEvict       = $win.FindName("chkAggEvict")
$chkThreadOverride = $win.FindName("chkThreadOverride")
$lblThinThreads    = $win.FindName("lblThinThreads")
$tbThinThreads     = $win.FindName("tbThinThreads")
$lblMapThreads     = $win.FindName("lblMapThreads")
$tbMapThreads      = $win.FindName("tbMapThreads")
$lblDsWorkers      = $win.FindName("lblDsWorkers")
$tbDsWorkers       = $win.FindName("tbDsWorkers")
$lblCoreInfo       = $win.FindName("lblCoreInfo")
$slThreadPrio      = $win.FindName("slThreadPrio")
$lblThreadPrio     = $win.FindName("lblThreadPrio")
$cbDstoragePrio    = $win.FindName("cbDstoragePrio")
$chkDlssFramegen   = $win.FindName("chkDlssFramegen")
$chkFsrFramegen    = $win.FindName("chkFsrFramegen")
$chkWarmUsed       = $win.FindName("chkWarmUsed")
$cbOpt             = $win.FindName("cbOpt")
$tbChampFlags      = $win.FindName("tbChampFlags")
$tbLaunchFlags     = $win.FindName("tbLaunchFlags")
$tbBenchName       = $win.FindName("tbBenchName")
$tbBenchDur        = $win.FindName("tbBenchDur")
$btnBenchRun       = $win.FindName("btnBenchRun")
$btnAbRefresh      = $win.FindName("btnAbRefresh")
$lblAbVerdict      = $win.FindName("lblAbVerdict")
$lblChampLogName   = $win.FindName("lblChampLogName")
$lblCompareHeader  = $win.FindName("lblCompareHeader")
$cbLastLog         = $win.FindName("cbLastLog")
$tbChampStats      = $win.FindName("tbChampStats")
$tbLastStats       = $win.FindName("tbLastStats")
$btnApplyChamp     = $win.FindName("btnApplyChamp")
$btnCompareSel     = $win.FindName("btnCompareSel")
$btnComparePick    = $win.FindName("btnComparePick")
$btnSave           = $win.FindName("btnSave")
$btnWarm           = $win.FindName("btnWarm")
$btnPlay           = $win.FindName("btnPlay")
$btnToggleCmd      = $win.FindName("btnToggleCmd")
$pnlCmd            = $win.FindName("pnlCmd")
$lblCmdTitle       = $win.FindName("lblCmdTitle")
$btnCmdStop        = $win.FindName("btnCmdStop")
$btnCmdClear       = $win.FindName("btnCmdClear")
$btnCmdHide        = $win.FindName("btnCmdHide")
$tbConsole         = $win.FindName("tbConsole")

# Optional background artwork. The gradient in XAML remains as a fallback.
$backgroundPath = Join-Path $RepoRoot "assets\launcher-city.jpg"
if (Test-Path $backgroundPath) {
    try {
        $art = New-Object System.Windows.Media.Imaging.BitmapImage
        $art.BeginInit()
        $art.CacheOption = [System.Windows.Media.Imaging.BitmapCacheOption]::OnLoad
        $art.UriSource = New-Object System.Uri($backgroundPath)
        $art.EndInit()
        $win.FindName("imgCity").Source = $art
    } catch { Write-Warning "Could not load launcher artwork: $_" }
}

# Populate values
$tbGame.Text        = [string]$cfg.game_exe
$tbVictory.Text     = [string]$cfg.victory_exe
$tbWorkDir.Text     = if ($cfg.work_dir) { [string]$cfg.work_dir } elseif ($cfg.cache_dir) { Split-Path ([string]$cfg.cache_dir) } else { Join-Path $env:LOCALAPPDATA "VIctoryLSD" }
$tbCpu.Text         = if ($cfg.cpu_target) { [string]$cfg.cpu_target } else { "native" }
$cbProfile.SelectedIndex = if ($cfg.console_profile -eq "series-x") { 1 } else { 0 }

$chkLooseRam.IsChecked      = [bool]$cfg.keep_loose_in_ram
$chkSkipBink.IsChecked      = [bool]$cfg.skip_bink
$chkXray.IsChecked          = [bool]$cfg.xray_basic
$chkXrayFull.IsChecked      = [bool]$cfg.xray_advanced
$chkEvictOverride.IsChecked = [bool]$cfg.slot_evict_override
$tbHigh.Text                = [string]$cfg.slot_evict_high_percent
$tbLow.Text                 = [string]$cfg.slot_evict_low_percent
$tbVramLimit.Text           = if ([string]$cfg.vram_limit_mb -match '^[1-9]\d*$') { [string]$cfg.vram_limit_mb } else { "<auto>" }
$chkAggEvict.IsChecked      = [bool]$cfg.aggressive_sampled_evict
$chkThreadOverride.IsChecked = (-not [bool]$cfg.auto_cpu_threads)
$tbThinThreads.Text         = if ([bool]$cfg.auto_cpu_threads) { [string]$AutoThinDefault } else { [string]$cfg.thin_threads }
$tbMapThreads.Text          = if ([bool]$cfg.auto_cpu_threads) { [string]$AutoMapDefault  } else { [string]$cfg.map_threads }
$tbDsWorkers.Text           = if ([bool]$cfg.auto_cpu_threads) { "0" } else { [string]$cfg.dstorage_workers }
$lblCoreInfo.Text           = "Auto-scale ($PhysicalCores physical cores): THIN=$AutoThinDefault, Map=$AutoMapDefault, DirectStorage=Auto"
$slThreadPrio.Value         = switch ([string]$cfg.thread_priority) {
    "normal"        { 0 }
    "0"             { 0 }
    "above_normal"  { 1 }
    "1"             { 1 }
    "time_critical" { 3 }
    "15"            { 3 }
    default         { 2 }
}
$cbDstoragePrio.SelectedIndex = switch ([int]$cfg.dstorage_priority) {
    0 { 1 }
    1 { 2 }
    2 { 3 }
    15 { 4 }
    default { 0 }
}
$chkDlssFramegen.IsChecked  = [bool]$cfg.dlss_framegen
if ($chkFsrFramegen) { $chkFsrFramegen.IsChecked = [bool]$cfg.fsr_framegen }
$chkWarmUsed.IsChecked      = [bool]$cfg.warm_used_only

# Log level selector for Play/Warm. Uses cbLogLevel from launcher.xaml when present, otherwise adds one next to the --used checkbox.
$cbLogLevel = $win.FindName("cbLogLevel")
if (-not $cbLogLevel) {
    $cbLogLevel = New-Object System.Windows.Controls.ComboBox
    $cbLogLevel.Name = "cbLogLevel"
    $cbLogLevel.MinWidth = 160
    $cbLogLevel.HorizontalAlignment = "Left"
    $cbLogLevel.Margin = New-Object System.Windows.Thickness(0, 6, 0, 0)
    $cbLogLevel.ToolTip = "Log verbosity used when pressing PLAY or Warm Shaders (sets VICTORY_LOG). debug/trace need a build with the diagnostics feature."
    $lblLog = New-Object System.Windows.Controls.TextBlock
    $lblLog.Text = "Log level"
    $lblLog.Margin = New-Object System.Windows.Thickness(0, 8, 0, 0)
    $lblLog.Foreground = $chkWarmUsed.Foreground
    $host_ = $chkWarmUsed.Parent
    if ($host_ -is [System.Windows.Controls.Panel]) {
        $idx = $host_.Children.IndexOf($chkWarmUsed) + 1
        $host_.Children.Insert($idx, $cbLogLevel)
        $host_.Children.Insert($idx, $lblLog)
        if ($host_ -is [System.Windows.Controls.Grid]) {
            [System.Windows.Controls.Grid]::SetRow($lblLog, [System.Windows.Controls.Grid]::GetRow($chkWarmUsed))
            [System.Windows.Controls.Grid]::SetRow($cbLogLevel, [System.Windows.Controls.Grid]::GetRow($chkWarmUsed))
        }
    } elseif ($host_ -is [System.Windows.Controls.ContentControl]) {
        $sp = New-Object System.Windows.Controls.StackPanel
        $host_.Content = $null
        [void]$sp.Children.Add($chkWarmUsed); [void]$sp.Children.Add($lblLog); [void]$sp.Children.Add($cbLogLevel)
        $host_.Content = $sp
    }
}
$script:LogLevels = @("default","error","warn","info","debug","trace")
$cbLogLevel.Items.Clear()
foreach ($lv in $script:LogLevels) { [void]$cbLogLevel.Items.Add($lv) }
$curLv = if ($cfg.log_level) { ([string]$cfg.log_level).ToLowerInvariant() } else { "default" }
$cbLogLevel.SelectedIndex = [Math]::Max(0, $script:LogLevels.IndexOf($curLv))
$cbOpt.SelectedIndex        = switch ([string]$cfg.warm_shader_opt) { "127" { 1 } "0" { 2 } default { 0 } }
$tbChampFlags.Text          = Load-ChampText
$tbLaunchFlags.Text         = [string]$cfg.launch_extra_flags

$brushWhite    = New-Object System.Windows.Media.SolidColorBrush([System.Windows.Media.Color]::FromRgb(242,245,250))
$brushDisabled = New-Object System.Windows.Media.SolidColorBrush([System.Windows.Media.Color]::FromRgb(111,119,138))

function Sync-EvictState {
    $on = [bool]$chkEvictOverride.IsChecked
    $tbHigh.IsEnabled = $on
    $tbLow.IsEnabled  = $on
    $lblHigh.Foreground = if ($on) { $brushWhite } else { $brushDisabled }
    $lblLow.Foreground  = if ($on) { $brushWhite } else { $brushDisabled }
}
$chkEvictOverride.Add_Checked({ Sync-EvictState })
$chkEvictOverride.Add_Unchecked({ Sync-EvictState })
Sync-EvictState

$brushWarn = New-Object System.Windows.Media.SolidColorBrush([System.Windows.Media.Color]::FromRgb(246,193,119))
$brushSoft = New-Object System.Windows.Media.SolidColorBrush([System.Windows.Media.Color]::FromRgb(200,214,240))

$script:suppressLaunchSync = $true

# Thread, priority and frame-gen controls are written into the launch flags as
# KEY=VALUE tokens; lsd-play.ps1 applies them as environment overrides.
function Sync-LaunchFlagsFromUi {
    if ($script:suppressLaunchSync) { return }
    $managedKeys = @(
        "VICTORY_THIN_THREADS",
        "VICTORY_MAP_THREADS",
        "VICTORY_DSTORAGE_WORKERS",
        "VICTORY_HELPER_PRIORITY",
        "VICTORY_LSD_SUBMIT_PRIO",
        "VICTORY_DSTORAGE_PRIORITY",
        "VICTORY_FRAMEGEN",
        "VICTORY_FSR_FRAMEGEN",
        "VICTORY_FRAMEGEN_X",
        "VICTORY_MENU_FG_TYPE"
    )

    # Preserve any user-entered tokens (e.g. --champ, custom CLI args, or other KEY=VAL flags)
    $kept = [System.Collections.Generic.List[string]]::new()
    $raw = $tbLaunchFlags.Text
    if ($raw) {
        foreach ($m in [regex]::Matches($raw, '(?:"[^"]*"|\S+)')) {
            $tok = $m.Value
            if ($tok -match '^([A-Za-z_][A-Za-z0-9_]*)=') {
                if ($managedKeys -contains $Matches[1]) { continue }
            }
            $kept.Add($tok)
        }
    }
    if ($kept.Count -eq 0) { $kept.Add("--champ") }

    $ov = [bool]$chkThreadOverride.IsChecked
    $thinVal = if ($ov) {
        $n = 0; if ([int]::TryParse($tbThinThreads.Text.Trim(), [ref]$n)) { [Math]::Min(32, [Math]::Max(1, $n)) } else { $AutoThinDefault }
    } else { $AutoThinDefault }
    $mapVal = if ($ov) {
        $n = 0; if ([int]::TryParse($tbMapThreads.Text.Trim(), [ref]$n)) { [Math]::Min(8, [Math]::Max(1, $n)) } else { $AutoMapDefault }
    } else { $AutoMapDefault }
    $dsWorkVal = if ($ov) {
        $n = 0; if ([int]::TryParse($tbDsWorkers.Text.Trim(), [ref]$n)) { [Math]::Min(32, [Math]::Max(0, $n)) } else { 0 }
    } else { 0 }

    $kept.Add("VICTORY_THIN_THREADS=$thinVal")
    $kept.Add("VICTORY_MAP_THREADS=$mapVal")
    if ($dsWorkVal -gt 0) { $kept.Add("VICTORY_DSTORAGE_WORKERS=$dsWorkVal") }

    switch ([int][Math]::Round($slThreadPrio.Value)) {
        0 { $kept.Add("VICTORY_HELPER_PRIORITY=0");  $kept.Add("VICTORY_LSD_SUBMIT_PRIO=0") }
        1 { $kept.Add("VICTORY_HELPER_PRIORITY=1");  $kept.Add("VICTORY_LSD_SUBMIT_PRIO=0") }
        3 { $kept.Add("VICTORY_HELPER_PRIORITY=15"); $kept.Add("VICTORY_LSD_SUBMIT_PRIO=1") }
        default { $kept.Add("VICTORY_HELPER_PRIORITY=2"); $kept.Add("VICTORY_LSD_SUBMIT_PRIO=0") }
    }

    $dsPrio = switch ($cbDstoragePrio.SelectedIndex) { 1 { 0 } 2 { 1 } 3 { 2 } 4 { 15 } default { -1 } }
    if ($dsPrio -ne -1) { $kept.Add("VICTORY_DSTORAGE_PRIORITY=$dsPrio") }

    if ([bool]$chkDlssFramegen.IsChecked) {
        $kept.Add("VICTORY_FRAMEGEN=1")
        $kept.Add("VICTORY_FRAMEGEN_X=0")
    } elseif ($chkFsrFramegen -and [bool]$chkFsrFramegen.IsChecked) {
        $kept.Add("VICTORY_FSR_FRAMEGEN=1")
        $kept.Add("VICTORY_FRAMEGEN_X=0")
        $kept.Add("VICTORY_MENU_FG_TYPE=fsr")
    }

    $tbLaunchFlags.Text = ($kept -join "`r`n")
}

function Sync-ThreadState {
    $ov = [bool]$chkThreadOverride.IsChecked
    if (-not $ov) {
        $tbThinThreads.Text = [string]$AutoThinDefault
        $tbMapThreads.Text  = [string]$AutoMapDefault
        $tbDsWorkers.Text   = "0"
    }
    $tbThinThreads.IsEnabled = $ov
    $tbMapThreads.IsEnabled  = $ov
    $tbDsWorkers.IsEnabled   = $ov
    $lblThinThreads.Foreground = if ($ov) { $brushWhite } else { $brushDisabled }
    $lblMapThreads.Foreground  = if ($ov) { $brushWhite } else { $brushDisabled }
    $lblDsWorkers.Foreground   = if ($ov) { $brushWhite } else { $brushDisabled }
    Sync-LaunchFlagsFromUi
}
$chkThreadOverride.Add_Checked({ Sync-ThreadState })
$chkThreadOverride.Add_Unchecked({ Sync-ThreadState })
$tbThinThreads.Add_TextChanged({ Sync-LaunchFlagsFromUi })
$tbMapThreads.Add_TextChanged({ Sync-LaunchFlagsFromUi })
$tbDsWorkers.Add_TextChanged({ Sync-LaunchFlagsFromUi })
Sync-ThreadState

function Sync-ThreadPrioLabel {
    switch ([int][Math]::Round($slThreadPrio.Value)) {
        0 { $lblThreadPrio.Text = "Normal (0)";         $lblThreadPrio.Foreground = $brushDisabled }
        1 { $lblThreadPrio.Text = "Above Normal (1)";   $lblThreadPrio.Foreground = $brushSoft }
        3 { $lblThreadPrio.Text = "Time Critical (15)"; $lblThreadPrio.Foreground = $brushWarn }
        default { $lblThreadPrio.Text = "Highest (2)";  $lblThreadPrio.Foreground = $brushSoft }
    }
    Sync-LaunchFlagsFromUi
}
$slThreadPrio.Add_ValueChanged({ Sync-ThreadPrioLabel })
$cbDstoragePrio.Add_SelectionChanged({ Sync-LaunchFlagsFromUi })
$chkDlssFramegen.Add_Checked({
    if ($chkFsrFramegen -and [bool]$chkFsrFramegen.IsChecked) { $chkFsrFramegen.IsChecked = $false }
    Sync-LaunchFlagsFromUi
})
$chkDlssFramegen.Add_Unchecked({ Sync-LaunchFlagsFromUi })
if ($chkFsrFramegen) {
    $chkFsrFramegen.Add_Checked({
        if ([bool]$chkDlssFramegen.IsChecked) { $chkDlssFramegen.IsChecked = $false }
        Sync-LaunchFlagsFromUi
    })
    $chkFsrFramegen.Add_Unchecked({ Sync-LaunchFlagsFromUi })
}
Sync-ThreadPrioLabel

$script:suppressLaunchSync = $false
Sync-LaunchFlagsFromUi

# Preset radios (8 GB and lower share --champ eviction defaults: High 98% / Low 96%)
$script:suppressPreset = $true
switch ($cfg.vram_preset) {
    "under_8gb"      { $rbUnder8.IsChecked = $true }
    "over_8gb_champ" { $rbOver8.IsChecked  = $true }
    default          { $rb8Champ.IsChecked = $true }
}
$script:suppressPreset = $false

$rbUnder8.Add_Checked({
    if ($script:suppressPreset) { return }
    $chkLooseRam.IsChecked = $true
    if (-not $chkEvictOverride.IsChecked) { $tbHigh.Text = "98"; $tbLow.Text = "96" }
})
$rb8Champ.Add_Checked({
    if ($script:suppressPreset) { return }
    $chkLooseRam.IsChecked = $false
    if (-not $chkEvictOverride.IsChecked) { $tbHigh.Text = "98"; $tbLow.Text = "96" }
})
$rbOver8.Add_Checked({
    if ($script:suppressPreset) { return }
    $chkLooseRam.IsChecked = $false
    if (-not $chkEvictOverride.IsChecked) { $tbHigh.Text = "90"; $tbLow.Text = "85" }
})

$script:suppressAgg = $false
$chkAggEvict.Add_Checked({
    if ($script:suppressAgg) { return }
    $res = [System.Windows.MessageBox]::Show(
        "Enabling aggressive VRAM eviction with shader texture flagging (VICTORY_SAMPLED_MARKS + VICTORY_SAMPLED_EVICT) will increase GPU usage and evict textures more often.`n`nThis can sometimes lead to black textures that, depending on available free VRAM, will not be fixed.`n`nEnable anyway?",
        "Aggressive VRAM Eviction Warning",
        [System.Windows.MessageBoxButton]::YesNo,
        [System.Windows.MessageBoxImage]::Warning
    )
    if ($res -ne [System.Windows.MessageBoxResult]::Yes) {
        $script:suppressAgg = $true
        $chkAggEvict.IsChecked = $false
        $script:suppressAgg = $false
    }
})

# Browse buttons
function Bind-FileBrowse($btn, $tb) {
    $btn.Add_Click({
        $dlg = New-Object Microsoft.Win32.OpenFileDialog
        $dlg.Filter = "Executable (*.exe)|*.exe|All files (*.*)|*.*"
        if ($tb.Text -and (Test-Path (Split-Path $tb.Text -ErrorAction SilentlyContinue))) {
            $dlg.InitialDirectory = Split-Path $tb.Text
        }
        if ($dlg.ShowDialog()) { $tb.Text = $dlg.FileName }
    }.GetNewClosure())
}
Bind-FileBrowse $btnGame    $tbGame
Bind-FileBrowse $btnVictory $tbVictory

$btnWorkDir.Add_Click({
    $hwnd = (New-Object System.Windows.Interop.WindowInteropHelper($win)).Handle
    $picked = [ModernFolderPicker]::Pick($hwnd, $tbWorkDir.Text, "Select Working Directory (must be outside repo)")
    if ($picked) {
        if (-not (Test-WorkDirOutsideRepo $picked)) {
            [System.Windows.MessageBox]::Show(
                "Working Directory cannot be the repository folder or inside it:`n$RepoRoot`n`nVIctoryLSD refuses to run if cache/data/logs are placed inside the repository folder (.victory-root). Please pick a separate folder (for example C:\VIctoryLSD or %LOCALAPPDATA%\VIctoryLSD).",
                "Invalid Working Directory",
                [System.Windows.MessageBoxButton]::OK,
                [System.Windows.MessageBoxImage]::Warning
            ) | Out-Null
            return
        }
        $tbWorkDir.Text = $picked
    }
})

function Parse-IntClamp($txt, $fallback, $min, $max) {
    $n = 0
    if ([int]::TryParse($txt.Trim(), [ref]$n)) {
        return [Math]::Min($max, [Math]::Max($min, $n))
    }
    return $fallback
}

function Save-Settings {
    $workDir = $tbWorkDir.Text.Trim()
    if (-not $workDir) { $workDir = Join-Path $env:LOCALAPPDATA "VIctoryLSD" }
    if (-not (Test-WorkDirOutsideRepo $workDir)) {
        [System.Windows.MessageBox]::Show(
            "Working Directory cannot be the repository folder or inside it:`n$RepoRoot`n`nVIctoryLSD refuses to run if cache/data/logs are placed inside the repository folder (.victory-root). Please choose a folder outside the repo.",
            "Invalid Working Directory",
            [System.Windows.MessageBoxButton]::OK,
            [System.Windows.MessageBoxImage]::Warning
        ) | Out-Null
        return $null
    }

    $presetVal = if ($rbUnder8.IsChecked) { "under_8gb" } elseif ($rbOver8.IsChecked) { "over_8gb_champ" } else { "8gb_champ" }
    $optCode   = switch ($cbOpt.SelectedIndex) { 1 { "127" } 2 { "0" } default { "63" } }
    $defHigh   = if ($presetVal -eq "over_8gb_champ") { 90 } else { 98 }
    $defLow    = if ($presetVal -eq "over_8gb_champ") { 85 } else { 96 }
    $highVal   = Parse-IntClamp $tbHigh.Text $defHigh 50 99
    $lowVal    = Parse-IntClamp $tbLow.Text  $defLow  40 98
    if ($lowVal -ge $highVal) { $lowVal = [Math]::Max(40, $highVal - 1) }
    $vramNum = 0
    $vramVal = if ([int]::TryParse($tbVramLimit.Text.Trim(), [ref]$vramNum) -and $vramNum -gt 0) { $vramNum } else { "auto" }
    if ($vramVal -eq "auto") { $tbVramLimit.Text = "<auto>" }

    $autoThreads = (-not [bool]$chkThreadOverride.IsChecked)
    $thinVal     = if ($autoThreads) { $AutoThinDefault } else { Parse-IntClamp $tbThinThreads.Text $AutoThinDefault 1 32 }
    $mapVal      = if ($autoThreads) { $AutoMapDefault  } else { Parse-IntClamp $tbMapThreads.Text  $AutoMapDefault  1 8  }
    $dsWorkVal   = if ($autoThreads) { 0 }                else { Parse-IntClamp $tbDsWorkers.Text   0                0 32 }
    $prioKey     = switch ([int][Math]::Round($slThreadPrio.Value)) { 0 { "normal" } 1 { "above_normal" } 3 { "time_critical" } default { "highest" } }
    $dsPrioVal   = switch ($cbDstoragePrio.SelectedIndex) { 1 { 0 } 2 { 1 } 3 { 2 } 4 { 15 } default { -1 } }

    $out = [ordered]@{
        game_exe                 = $tbGame.Text.Trim()
        victory_exe              = $tbVictory.Text.Trim()
        work_dir                 = $workDir
        cache_dir                = (Join-Path $workDir "cache")
        data_dir                 = (Join-Path $workDir "data")
        logs_dir                 = (Join-Path $workDir "logs")
        console_profile          = if ($cbProfile.SelectedIndex -eq 1) { "series-x" } else { "series-s" }
        vram_preset              = $presetVal
        vram_limit_mb            = $vramVal
        keep_loose_in_ram        = [bool]$chkLooseRam.IsChecked
        skip_bink                = [bool]$chkSkipBink.IsChecked
        xray_basic               = [bool]$chkXray.IsChecked
        xray_advanced            = [bool]$chkXrayFull.IsChecked
        aggressive_sampled_evict = [bool]$chkAggEvict.IsChecked
        slot_evict_override      = [bool]$chkEvictOverride.IsChecked
        slot_evict_high_percent  = $highVal
        slot_evict_low_percent   = $lowVal
        auto_cpu_threads         = $autoThreads
        thin_threads             = $thinVal
        map_threads              = $mapVal
        dstorage_workers         = $dsWorkVal
        thread_priority          = $prioKey
        dstorage_priority        = $dsPrioVal
        dlss_framegen            = [bool]$chkDlssFramegen.IsChecked
        fsr_framegen             = $(if ($chkFsrFramegen) { [bool]$chkFsrFramegen.IsChecked } else { $false })
        warm_used_only          = [bool]$chkWarmUsed.IsChecked
        log_level                = $(if ($cbLogLevel.SelectedItem) { [string]$cbLogLevel.SelectedItem } else { "default" })
        warm_shader_opt          = $optCode
        cpu_target               = $tbCpu.Text.Trim()
        launch_extra_flags       = $tbLaunchFlags.Text.Trim()
        strip_ram_before_bench   = [bool]$cfg.strip_ram_before_bench
        mem_hud_exe              = [string]$cfg.mem_hud_exe
        mem_hud_dir              = [string]$cfg.mem_hud_dir
        press_enter_exe          = [string]$cfg.press_enter_exe
    }
    $champText = $tbChampFlags.Text.TrimEnd()
    [System.IO.File]::WriteAllText($ChampPath, ($champText + "`n"), [System.Text.UTF8Encoding]::new($false))
    $json = $out | ConvertTo-Json -Depth 4
    [System.IO.File]::WriteAllText($SettingsPath, ($json + "`n"), [System.Text.UTF8Encoding]::new($false))
    return $out
}

# Navigation changes views inside a fixed window instead of shifting the desktop window.
function Show-LauncherPage([string]$page) {
    foreach ($entry in @(@("viewPlay", "play"), @("viewPerformance", "performance"), @("viewSettings", "settings"), @("pnlDev", "developer"), @("viewBench", "benchmarks"))) {
        $win.FindName($entry[0]).Visibility = if ($entry[1] -eq $page) { "Visible" } else { "Collapsed" }
    }
    foreach ($entry in @(@("btnNavPlay", "play"), @("btnNavPerformance", "performance"), @("btnNavSettings", "settings"), @("btnHome", "play"), @("btnBenchNav", "benchmarks"), @("btnToggleDev", "developer"))) {
        $button = $win.FindName($entry[0])
        $button.Tag = if ($entry[1] -eq $page) { "active" } else { "" }
    }
}
function Set-DevVisible([bool]$show) {
    if ($show) { Show-LauncherPage "developer" } else { Show-LauncherPage "play" }
}
$btnToggleDev.Add_Click({ Set-DevVisible ($pnlDev.Visibility -ne "Visible") })
$btnDevHide.Add_Click({ Set-DevVisible $false })
$win.FindName("btnNavPlay").Add_Click({ Show-LauncherPage "play" })
$win.FindName("btnHome").Add_Click({ Show-LauncherPage "play" })
$win.FindName("btnNavPerformance").Add_Click({ Show-LauncherPage "performance" })
$win.FindName("btnNavSettings").Add_Click({ Show-LauncherPage "settings" })
$win.FindName("btnChangeConfig").Add_Click({ Show-LauncherPage "settings" })
$win.FindName("btnChangeGame").Add_Click({ Show-LauncherPage "settings"; $tbGame.Focus() | Out-Null })
$win.FindName("btnPresetHome").Add_Click({ Show-LauncherPage "play" })
$win.FindName("btnBenchNav").Add_Click({ Show-LauncherPage "benchmarks" })
$win.FindName("btnShaderNav").Add_Click({ Start-GameOperation $true })
$win.FindName("btnMinimize").Add_Click({ $win.WindowState = "Minimized" })
$win.FindName("btnMaximize").Add_Click({ $win.WindowState = if ($win.WindowState -eq "Maximized") { "Normal" } else { "Maximized" } })
$win.FindName("btnClose").Add_Click({ $win.Close() })
$win.FindName("titleDrag").Add_MouseLeftButtonDown({
    if ($_.ClickCount -eq 2) {
        $win.WindowState = if ($win.WindowState -eq "Maximized") { "Normal" } else { "Maximized" }
    } elseif ($_.ButtonState -eq "Pressed") { $win.DragMove() }
})
$win.Add_StateChanged({ $win.FindName("btnMaximize").Content = if ($win.WindowState -eq "Maximized") { [char]0xE923 } else { [char]0xE922 } })

function Update-LaunchSummary {
    $gamePath = $tbGame.Text.Trim()
    $runtime = $tbVictory.Text.Trim()
    if ($runtime -and -not [System.IO.Path]::IsPathRooted($runtime)) { $runtime = Join-Path $RepoRoot $runtime }
    $gameReady = $gamePath -and (Test-Path -LiteralPath $gamePath -PathType Leaf)
    $runtimeReady = $runtime -and (Test-Path -LiteralPath $runtime -PathType Leaf)
    $playReady = Test-Path -LiteralPath (Join-Path $RepoRoot "lsd-play.ps1") -PathType Leaf
    $label = if ($gamePath) { [System.IO.Path]::GetFileName($gamePath) } else { "Select your game executable" }
    $win.FindName("lblGameFile").Text = $label
    $win.FindName("lblGameFile").ToolTip = $gamePath
    $win.FindName("lblSidebarGame").Text = if ($gamePath) { [System.IO.Path]::GetFileNameWithoutExtension($gamePath) } else { "Set up your game" }
    $preset = if ($rbUnder8.IsChecked) { "< 8 GB" } elseif ($rbOver8.IsChecked) { "> 8 GB" } else { "8 GB - Champ" }
    $profile = if ($cbProfile.SelectedIndex -eq 1) { "Series X" } else { "Series S" }
    $win.FindName("lblPresetSummary").Text = "$preset   /   $profile"
    $win.FindName("lblReady").Text = if ($gameReady -and $runtimeReady -and $playReady) { "READY TO LAUNCH" } else { "LAUNCH CONFIGURATION" }
    $missing = @()
    if (-not $gameReady) { $missing += "Choose a valid game executable in Settings." }
    if (-not $runtimeReady) { $missing += "Select your VIctoryLSD runtime in Settings." }
    if (-not $playReady) { $missing += "lsd-play.ps1 is missing from the launcher folder." }
    $win.FindName("lblSetupNote").Text = $missing -join " "
    $win.FindName("lblSetupNote").Visibility = if ($missing.Count) { "Visible" } else { "Collapsed" }
}
$tbGame.Add_TextChanged({ Update-LaunchSummary })
$tbVictory.Add_TextChanged({ Update-LaunchSummary })
$cbProfile.Add_SelectionChanged({ Update-LaunchSummary })
$rbUnder8.Add_Checked({ Update-LaunchSummary })
$rb8Champ.Add_Checked({ Update-LaunchSummary })
$rbOver8.Add_Checked({ Update-LaunchSummary })
Show-LauncherPage "play"
Update-LaunchSummary

function Resolve-MemHudExe {
    $p = ([string]$cfg.mem_hud_exe).Trim()
    if ($p -and -not [System.IO.Path]::IsPathRooted($p)) { $p = Join-Path $RepoRoot $p }
    if ($p -and (Test-Path $p)) { return $p }
    foreach ($cand in @(
        (Join-Path $RepoRoot "mem-hud.exe"),
        (Join-Path (Split-Path $RepoRoot -Parent) "mem-hud.exe")
    )) {
        if ($cand -and (Test-Path $cand)) { return $cand }
    }
    return $null
}

function Pick-MemHudExe {
    $dlg = New-Object Microsoft.Win32.OpenFileDialog
    $dlg.Title = "Select mem-hud.exe"
    $dlg.Filter = "Mem-HUD (mem-hud.exe)|mem-hud.exe|Executable (*.exe)|*.exe|All files (*.*)|*.*"
    if ($cfg.mem_hud_exe -and (Test-Path (Split-Path $cfg.mem_hud_exe -ErrorAction SilentlyContinue))) {
        $dlg.InitialDirectory = Split-Path $cfg.mem_hud_exe
    }
    if ($dlg.ShowDialog()) {
        $cfg.mem_hud_exe = $dlg.FileName
        Save-Settings | Out-Null
        return $dlg.FileName
    }
    return $null
}

$btnMemHudBrowse.Add_Click({
    $picked = Pick-MemHudExe
    if ($picked) {
        [System.Windows.MessageBox]::Show("Mem-HUD path set to:`n$picked", "VIctory Low Spec Demon Setup", "OK", "Information") | Out-Null
    }
})

$btnMemHud.Add_Click({
    $exe = Resolve-MemHudExe
    if (-not $exe) {
        $exe = Pick-MemHudExe
        if (-not $exe) { return }
    }
    $existing = Get-Process -Name ([System.IO.Path]::GetFileNameWithoutExtension($exe)) -ErrorAction SilentlyContinue
    if ($existing) {
        $existing | Stop-Process -Force -ErrorAction SilentlyContinue
        Start-Sleep -Milliseconds 250
    }
    Start-Process -FilePath $exe -WorkingDirectory (Split-Path $exe)
})

# --- Collapsible Right CMD Runner ---
$runner = New-Object AsyncProcessRunner
$script:activeRunKind   = $null
$script:activeBenchName = $null
$script:benchOutputBuf  = New-Object System.Text.StringBuilder
$script:abLogsByName    = @{}
$script:abParsedByName  = @{}
$script:abChampLogName  = $null
$script:abLatestLogName = $null
$script:abChampData     = $null
$script:abLastData      = $null
$script:suppressAbCombo = $false

$brushGreen = New-Object System.Windows.Media.SolidColorBrush([System.Windows.Media.Color]::FromRgb(118,224,148))
$brushRed   = New-Object System.Windows.Media.SolidColorBrush([System.Windows.Media.Color]::FromRgb(255,123,123))
$brushMuted = New-Object System.Windows.Media.SolidColorBrush([System.Windows.Media.Color]::FromRgb(154,164,184))

function Set-CmdVisible([bool]$show) {
    $pnlCmd.Visibility = if ($show) { "Visible" } else { "Collapsed" }
    $btnToggleCmd.Tag = if ($show) { "active" } else { "" }
    $pnlCmd.Margin = if ($script:activityBar -and $script:activityBar.Visibility -eq "Visible") { "0,0,0,116" } else { "0" }
}

$btnToggleCmd.Add_Click({ Set-CmdVisible ($pnlCmd.Visibility -ne "Visible") })
$btnCmdHide.Add_Click({ Set-CmdVisible $false })
$btnCmdClear.Add_Click({ $tbConsole.Clear() })
$btnCmdStop.Add_Click({ Stop-LauncherActivity })

function Show-BenchResultDialog([string]$title, [string]$bodyText) {
    [xml]$dxaml = @"
<Window xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
        xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
        Title="A/B Run Summary"
        Width="720" Height="520"
        WindowStartupLocation="CenterOwner"
        Background="#14161C" Foreground="#FFFFFF"
        FontFamily="Segoe UI" FontSize="11">
    <Grid Margin="10">
        <Grid.RowDefinitions>
            <RowDefinition Height="Auto"/>
            <RowDefinition Height="*"/>
            <RowDefinition Height="Auto"/>
        </Grid.RowDefinitions>
        <TextBlock Grid.Row="0" x:Name="lblHdr" Text="A/B Run Output" FontWeight="SemiBold" FontSize="12" Foreground="#8FC2FF" Margin="0,0,0,6"/>
        <TextBox Grid.Row="1" x:Name="tbBody"
                 IsReadOnly="True" AcceptsReturn="True" TextWrapping="NoWrap"
                 VerticalScrollBarVisibility="Auto" HorizontalScrollBarVisibility="Auto"
                 VerticalContentAlignment="Top"
                 Background="#0B0D11" Foreground="#E2E8F4" BorderBrush="#333A4D"
                 FontFamily="Consolas" FontSize="10.5" Padding="6"/>
        <StackPanel Grid.Row="2" Orientation="Horizontal" HorizontalAlignment="Right" Margin="0,8,0,0">
            <Button x:Name="btnCopy" Content="Copy" Width="88" Height="26" Margin="0,0,8,0"
                    Background="#2E3444" Foreground="#FFFFFF" BorderBrush="#4B536A"/>
            <Button x:Name="btnOk" Content="OK" Width="88" Height="26" IsDefault="True" IsCancel="True"
                    Background="#2D76C4" Foreground="#FFFFFF" BorderBrush="#4A94E0"/>
        </StackPanel>
    </Grid>
</Window>
"@
    $dr = New-Object System.Xml.XmlNodeReader $dxaml
    $dw = [Windows.Markup.XamlReader]::Load($dr)
    $dw.Owner = $win
    $dw.Title = $title
    $dw.Add_SourceInitialized({
        $dh = New-Object System.Windows.Interop.WindowInteropHelper($dw)
        [WinDarkMode]::Enable($dh.Handle)
    })
    $dw.FindName("lblHdr").Text = $title
    $tbBody = $dw.FindName("tbBody")
    $tbBody.Text = $bodyText
    $btnCopy = $dw.FindName("btnCopy")
    $btnOk   = $dw.FindName("btnOk")
    $btnCopy.Add_Click({
        try {
            [System.Windows.Clipboard]::SetText($tbBody.Text)
            $btnCopy.Content = "Copied!"
        } catch {}
    })
    $btnOk.Add_Click({ $dw.Close() })
    [void]$dw.ShowDialog()
}

function Format-StatDelta([double]$val, [double]$base, [string]$fmt, [bool]$hasBase) {
    if (-not $hasBase) { return "" }
    $d = $val - $base
    if ([Math]::Abs($d) -lt 0.05) { return "" }
    $sign = if ($d -gt 0) { "+" } else { "" }
    return " ($sign" + $d.ToString($fmt) + ")"
}

function Format-AbColumn($row, $baseRow) {
    if ($null -eq $row) { return "(no data)" }
    $hb = ($null -ne $baseRow)
    $lines = @(
        ("Steady FPS : {0:0.00}{1}" -f [double]$row.steady_fps,   (Format-StatDelta ([double]$row.steady_fps)   ([double]$baseRow.steady_fps)   "0.00" $hb))
        ("Tail10 Harm: {0:0.00}{1}" -f [double]$row.harm_fps,     (Format-StatDelta ([double]$row.harm_fps)     ([double]$baseRow.harm_fps)     "0.00" $hb))
        ("AllGP Harm : {0:0.00}{1}" -f [double]$row.all_harm_fps, (Format-StatDelta ([double]$row.all_harm_fps) ([double]$baseRow.all_harm_fps) "0.00" $hb))
        ("AllGP Mean : {0:0.00}{1}" -f [double]$row.all_mean_fps, (Format-StatDelta ([double]$row.all_mean_fps) ([double]$baseRow.all_mean_fps) "0.00" $hb))
        ("Peak FPS   : {0:0.00}{1}" -f [double]$row.peak_fps,     (Format-StatDelta ([double]$row.peak_fps)     ([double]$baseRow.peak_fps)     "0.00" $hb))
        ("Frame ms   : {0:0.1} (med {1:0.1})" -f [double]$row.steady_ms, [double]$row.med_ms)
        ("GPU Busy   : {0:0.1}ms ({1:0.0}%){2}" -f [double]$row.busy_ms, [double]$row.busy_pct, (Format-StatDelta ([double]$row.busy_ms) ([double]$baseRow.busy_ms) "0.1" $hb))
        ("GPU Idle   : {0:0.1}ms{1}" -f [double]$row.idle_ms,     (Format-StatDelta ([double]$row.idle_ms)      ([double]$baseRow.idle_ms)      "0.1" $hb))
        ("CPU Total  : {0:0.1}ms{1}" -f [double]$row.prep_total,  (Format-StatDelta ([double]$row.prep_total)   ([double]$baseRow.prep_total)   "0.1" $hb))
        ("  THIN     : {0:0.1}ms{1}" -f [double]$row.thin_ms,     (Format-StatDelta ([double]$row.thin_ms)      ([double]$baseRow.thin_ms)      "0.1" $hb))
        ("  Behind   : {0:0.1}ms{1}" -f [double]$row.behind_ms,   (Format-StatDelta ([double]$row.behind_ms)    ([double]$baseRow.behind_ms)    "0.1" $hb))
        ("  Present  : {0:0.1}ms{1}" -f [double]$row.present_wait,(Format-StatDelta ([double]$row.present_wait) ([double]$baseRow.present_wait) "0.1" $hb))
        ("  Watch    : {0:0.1}ms  Steps: {1:0.1}" -f [double]$row.prep_watch, [double]$row.prep_steps)
        ("  Card     : {0:0.1}ms  Send : {1:0.1}" -f [double]$row.prep_card, [double]$row.prep_send)
        ("  HeapsWait: {0:0.1}ms{1}" -f [double]$row.prep_heaps,  (Format-StatDelta ([double]$row.prep_heaps)   ([double]$baseRow.prep_heaps)   "0.1" $hb))
        ("Err O/T/C  : {0}/{1}/{2}" -f [int]$row.oom, [int]$row.tdr, [int]$row.crash)
    )
    return ($lines -join "`n")
}

function Parse-LogsJson([string[]]$paths) {
    $valid = @($paths | Where-Object { $_ -and (Test-Path $_) })
    if ($valid.Count -eq 0) { return @() }
    $cmpPy = Join-Path $RepoRoot "lsd-compare.py"
    if (-not (Test-Path $cmpPy)) { return @() }
    try {
        $psi = New-Object System.Diagnostics.ProcessStartInfo
        $psi.FileName = "python.exe"
        $qPaths = ($valid | ForEach-Object { "`"$_`"" }) -join " "
        $psi.Arguments = "`"$cmpPy`" --json $qPaths"
        $psi.WorkingDirectory = $RepoRoot
        $psi.UseShellExecute = $false
        $psi.CreateNoWindow = $true
        $psi.RedirectStandardOutput = $true
        $psi.RedirectStandardError = $true
        $p = [System.Diagnostics.Process]::Start($psi)
        $out = $p.StandardOutput.ReadToEnd()
        $p.WaitForExit(15000) | Out-Null
        if ($p.ExitCode -eq 0 -and $out.Trim()) {
            $parsed = $out | ConvertFrom-Json
            if ($parsed -is [System.Array]) { return $parsed } else { return @($parsed) }
        }
    } catch {}
    return @()
}

function Update-AbStatsDisplay {
    $champName = if ($script:abChampLogName) { [string]$script:abChampLogName } else { "" }
    $lastName  = if ($cbLastLog.SelectedItem) { [string]$cbLastLog.SelectedItem } else { "" }
    $champPath = if ($champName -and $script:abLogsByName.ContainsKey($champName)) { $script:abLogsByName[$champName] } else { $null }
    $lastPath  = if ($lastName  -and $script:abLogsByName.ContainsKey($lastName))  { $script:abLogsByName[$lastName]  } else { $null }

    $lblChampLogName.Text = if ($champName) { $champName } else { "(none)" }
    $lblChampLogName.ToolTip = $champPath
    if ($lastName -and $script:abLatestLogName -and ($lastName -ieq $script:abLatestLogName)) {
        $lblCompareHeader.Text = "Compare Run (last run selected)"
    } else {
        $lblCompareHeader.Text = "Compare Run"
    }

    $script:abChampData = if ($champName -and $script:abParsedByName.ContainsKey($champName)) { $script:abParsedByName[$champName] } else { $null }
    $script:abLastData  = if ($lastName  -and $script:abParsedByName.ContainsKey($lastName))  { $script:abParsedByName[$lastName]  } else { $null }

    $tbChampStats.Text = if ($script:abChampData) { Format-AbColumn $script:abChampData $null } else { "(no clean champ log)" }
    $tbLastStats.Text  = if ($script:abLastData)  { Format-AbColumn $script:abLastData $script:abChampData } else { "(select or run an A/B test)" }

    $isFaster = $false
    if ($script:abChampData -and $script:abLastData -and ($champPath -ne $lastPath)) {
        $clean = ([int]$script:abLastData.oom -eq 0 -and [int]$script:abLastData.tdr -eq 0 -and [int]$script:abLastData.crash -eq 0)
        $cFps = if ([double]$script:abChampData.steady_fps -gt 0) { [double]$script:abChampData.steady_fps } else { [double]$script:abChampData.harm_fps }
        $lFps = if ([double]$script:abLastData.steady_fps  -gt 0) { [double]$script:abLastData.steady_fps  } else { [double]$script:abLastData.harm_fps  }
        $df = $lFps - $cFps
        if ($clean -and $df -gt 0.05) {
            $isFaster = $true
            $lblAbVerdict.Text = ("Compare Run FASTER (+{0:0.00} FPS)" -f $df)
            $lblAbVerdict.Foreground = $brushGreen
        } elseif (-not $clean) {
            $lblAbVerdict.Text = "Compare Run had errors (OOM/TDR/Crash)"
            $lblAbVerdict.Foreground = $brushRed
        } elseif ($df -lt -0.05) {
            $lblAbVerdict.Text = ("Compare Run slower ({0:0.00} FPS)" -f $df)
            $lblAbVerdict.Foreground = $brushRed
        } else {
            $lblAbVerdict.Text = "Tied (~0.00 FPS)"
            $lblAbVerdict.Foreground = $brushMuted
        }
    } else {
        $lblAbVerdict.Text = ""
    }
    $btnApplyChamp.IsEnabled = $isFaster
}

function Refresh-AbLogs([string]$selectLastFile = $null, [string]$forceChampFile = $null) {
    $workDir = $tbWorkDir.Text.Trim()
    if (-not $workDir) { $workDir = [string]$cfg.work_dir }
    $searchDirs = @()
    if ($workDir) {
        $logsSub = Join-Path $workDir "logs"
        if (Test-Path $logsSub) { $searchDirs += $logsSub }
        if (Test-Path $workDir) { $searchDirs += $workDir }
    }
    $found = @()
    foreach ($d in $searchDirs) {
        $found += Get-ChildItem -Path $d -Filter "*.log" -File -ErrorAction SilentlyContinue
    }
    $found = @($found | Sort-Object LastWriteTime -Descending)

    $script:suppressAbCombo = $true
    $script:abLogsByName = @{}
    $script:abParsedByName = @{}
    $cbLastLog.Items.Clear()
    $orderedPaths = @()
    foreach ($f in $found) {
        if (-not $script:abLogsByName.ContainsKey($f.Name)) {
            $script:abLogsByName[$f.Name] = $f.FullName
            $orderedPaths += $f.FullName
            [void]$cbLastLog.Items.Add($f.Name)
        }
    }

    $script:abLatestLogName = if ($cbLastLog.Items.Count -gt 0) { [string]$cbLastLog.Items[0] } else { $null }

    # Parse all logs in one fast batch so we can auto-pick the fastest clean log for --champ
    $rows = Parse-LogsJson $orderedPaths
    foreach ($r in $rows) {
        if ($r.name) { $script:abParsedByName[[string]$r.name] = $r }
    }

    if ($forceChampFile -and $script:abLogsByName.ContainsKey((Split-Path $forceChampFile -Leaf))) {
        $script:abChampLogName = Split-Path $forceChampFile -Leaf
    } else {
        $bestName = $null
        $bestScore = -1.0
        foreach ($r in $rows) {
            if ([int]$r.oom -ne 0 -or [int]$r.tdr -ne 0 -or [int]$r.crash -ne 0) { continue }
            $score = if ([double]$r.steady_fps -gt 0) { [double]$r.steady_fps } else { [double]$r.harm_fps }
            if ($score -gt $bestScore) {
                $bestScore = $score
                $bestName = [string]$r.name
            }
        }
        $script:abChampLogName = if ($bestName) { $bestName } else { $script:abLatestLogName }
    }

    if ($cbLastLog.Items.Count -gt 0) {
        $targetLast = if ($selectLastFile) { Split-Path $selectLastFile -Leaf } else { $script:abLatestLogName }
        if ($targetLast -and $script:abLogsByName.ContainsKey($targetLast)) {
            $cbLastLog.SelectedItem = $targetLast
        } else {
            $cbLastLog.SelectedIndex = 0
        }
    }
    $script:suppressAbCombo = $false
    Update-AbStatsDisplay
}

$cbLastLog.Add_SelectionChanged({ if (-not $script:suppressAbCombo) { Update-AbStatsDisplay } })
$btnAbRefresh.Add_Click({ Refresh-AbLogs })

$btnApplyChamp.Add_Click({
    # Apply KEY=VALUE overrides from Launch Flags into champ.txt
    $rawFlags = $tbLaunchFlags.Text.Trim()
    $updates = [ordered]@{}
    if ($rawFlags) {
        foreach ($m in [regex]::Matches($rawFlags, '(?:"([^"]*)"|(\S+))')) {
            $tok = if ($m.Groups[1].Success) { $m.Groups[1].Value } else { $m.Groups[2].Value }
            if ($tok -match '^([A-Za-z_][A-Za-z0-9_]*)=(.*)$') {
                $updates[$Matches[1]] = $Matches[2]
            }
        }
    }
    if ($updates.Count -gt 0) {
        $lines = [System.Collections.Generic.List[string]]::new()
        $seen = @{}
        foreach ($rawLine in ($tbChampFlags.Text -split "`r?`n")) {
            $trimmed = ($rawLine -replace '#.*$', '').Trim()
            $eq = $trimmed.IndexOf("=")
            if ($eq -gt 0) {
                $k = $trimmed.Substring(0, $eq).Trim()
                if ($updates.Contains($k)) {
                    $seen[$k] = $true
                    $newVal = $updates[$k]
                    if ($newVal -ne "") { $lines.Add("$k=$newVal") }
                    continue
                }
            }
            $lines.Add($rawLine)
        }
        $added = @($updates.Keys | Where-Object { -not $seen.ContainsKey($_) -and $updates[$_] -ne "" })
        if ($added.Count -gt 0) {
            $lines.Add("")
            $lines.Add("# === Promoted from A/B Winner ===")
            foreach ($ak in $added) { $lines.Add("$ak=$($updates[$ak])") }
        }
        $tbChampFlags.Text = ($lines -join "`r`n").TrimEnd()
    }
    Save-Settings | Out-Null

    # Promote Compare Run log to be the new --champ baseline and disable Apply button
    if ($cbLastLog.SelectedItem) {
        $script:abChampLogName = [string]$cbLastLog.SelectedItem
    }
    Update-AbStatsDisplay
    $btnApplyChamp.IsEnabled = $false
    $lblAbVerdict.Text = "Applied to champ.txt"
    $lblAbVerdict.Foreground = $brushGreen
})

# Bottom operation status. Values come from the running process; unknown totals
# use an indeterminate indicator rather than a simulated percentage.
$script:activityBar = $win.FindName('pnlActivity')
$script:activityActive = $false
$script:activityCancelled = $false
$script:activityStarted = $null
$script:activityLastError = ''
$script:activityMode = ''
$script:activityHasOutput = $false

function Show-ActivityBar {
    $bar = $script:activityBar
    if ($bar.Visibility -eq 'Visible') { return }
    $bar.RenderTransform.BeginAnimation([System.Windows.Media.TranslateTransform]::YProperty, $null)
    $bar.RenderTransform.Y = 0
    $bar.Visibility = 'Visible'
    $slide = New-Object System.Windows.Media.Animation.DoubleAnimation
    $slide.From = 116; $slide.To = 0
    $slide.Duration = [System.Windows.Duration]::new([TimeSpan]::FromMilliseconds(300))
    $slide.FillBehavior = 'Stop'
    $ease = New-Object System.Windows.Media.Animation.CubicEase
    $ease.EasingMode = 'EaseOut'; $slide.EasingFunction = $ease
    $bar.RenderTransform.BeginAnimation([System.Windows.Media.TranslateTransform]::YProperty, $slide)
    if ($pnlCmd.Visibility -eq 'Visible') { $pnlCmd.Margin = '0,0,0,116' }
}

function Hide-ActivityBar {
    if ($script:activityActive) { return }
    $slide = New-Object System.Windows.Media.Animation.DoubleAnimation
    $slide.To = 116
    $slide.Duration = [System.Windows.Duration]::new([TimeSpan]::FromMilliseconds(220))
    $ease = New-Object System.Windows.Media.Animation.CubicEase
    $ease.EasingMode = 'EaseIn'; $slide.EasingFunction = $ease
    $slide.Add_Completed({
        $script:activityBar.Visibility = 'Collapsed'
        $pnlCmd.Margin = '0'
    })
    $script:activityBar.RenderTransform.BeginAnimation([System.Windows.Media.TranslateTransform]::YProperty, $slide)
}

function Set-ActivityBusy([bool]$busy) {
    $btnPlay.IsEnabled = -not $busy
    $btnWarm.IsEnabled = -not $busy
    $win.FindName('btnShaderNav').IsEnabled = -not $busy
    $btnBenchRun.IsEnabled = -not $busy
    $btnCompareSel.IsEnabled = -not $busy
    $btnComparePick.IsEnabled = -not $busy
    $btnCmdStop.IsEnabled = $busy
    $win.FindName('btnActivityCancel').IsEnabled = $busy
    $win.FindName('btnActivityCancel').Visibility = if ($busy) { 'Visible' } else { 'Collapsed' }
    $win.FindName('btnActivityDismiss').Visibility = if ($busy) { 'Collapsed' } else { 'Visible' }
    $btnPlay.Content = if (-not $busy) { 'PLAY' } elseif ($script:activityMode -eq 'warm') { 'WARMING SHADERS' } elseif ($script:activityMode -eq 'play') { 'STARTING GAME' } else { 'PROCESSING' }
}

function Start-LauncherActivity([string]$kind, [string]$title) {
    $script:activityMode = $kind
    $script:activityActive = $true
    $script:activityCancelled = $false
    $script:activityStarted = [DateTime]::UtcNow
    $script:activityLastError = ''
    $script:activityLastLine = ''
    $script:activityHasOutput = $false
    $win.FindName('lblActivityTitle').Text = $title.ToUpperInvariant()
    $win.FindName('lblActivityTitle').Foreground = [System.Windows.Media.Brushes]::White
    $win.FindName('lblActivityDetail').Text = 'Checking configuration and preparing the process...'
    $win.FindName('lblActivityElapsed').Text = '00:00'
    $win.FindName('lblActivityPercent').Text = ''
    $win.FindName('activityProgress').Foreground = [System.Windows.Media.BrushConverter]::new().ConvertFromString('#FFC629')
    $win.FindName('activityProgress').Value = 0
    $win.FindName('activityProgress').IsIndeterminate = $true
    $win.FindName('btnActivityCancel').Content = 'CANCEL'
    Set-ActivityBusy $true
    Show-ActivityBar
}

function Complete-LauncherActivity([string]$outcome, [string]$detail = '') {
    $script:activityActive = $false
    $progress = $win.FindName('activityProgress')
    $progress.IsIndeterminate = $false
    $progress.Value = if ($outcome -eq 'success') { 100 } else { 0 }
    $win.FindName('lblActivityPercent').Text = ''
    switch ($outcome) {
        'success' {
            $title = if ($script:activityMode -eq 'warm') { 'SHADER WARMING COMPLETE' } elseif ($script:activityMode -eq 'play') { 'GAME PROCESS FINISHED' } else { 'PROCESS COMPLETE' }
            if (-not $detail -and $script:activityLastLine) { $detail = "Finished: $($script:activityLastLine)" }
            if (-not $detail) { $detail = 'Finished successfully. Open Details to view the full output.' }
        }
        'cancelled' { $title = 'CANCELLED'; if (-not $detail) { $detail = 'The running process was stopped.' } }
        default {
            $title = if ($script:activityMode -eq 'warm') { 'COULD NOT WARM SHADERS' } elseif ($script:activityMode -eq 'play') { 'COULD NOT START GAME' } else { 'PROCESS FAILED' }
            $progress.Foreground = [System.Windows.Media.BrushConverter]::new().ConvertFromString('#EF7777')
        }
    }
    $win.FindName('lblActivityTitle').Text = $title
    $win.FindName('lblActivityTitle').Foreground = if ($outcome -eq 'failed') { [System.Windows.Media.BrushConverter]::new().ConvertFromString('#EF7777') } else { [System.Windows.Media.Brushes]::White }
    $win.FindName('lblActivityDetail').Text = $detail
    $win.FindName('lblActivityDetail').ToolTip = $detail
    Set-ActivityBusy $false
    Show-ActivityBar
}

function Update-ActivityOutput([string]$chunk) {
    if (-not $script:activityActive) { return }
    foreach ($raw in ($chunk -split "`r|`n")) {
        # Strip ANSI sequences from UI labels; keep original text in Details.
        $line = ($raw -replace '\x1B\[[0-?]*[ -/]*[@-~]', '').Trim()
        if (-not $line -or $line -match '^--- Process exited') { continue }
        # Skip PowerShell CLIXML serialization noise and empty error lines.
        if ($line -match '^(\[ERR\]\s*)?(#< CLIXML|<Objs\b)' -or $line -match '^\[ERR\]\s*$') { continue }
        $script:activityHasOutput = $true
        if ($line -notmatch '^\[ERR\]') { $script:activityLastLine = $line }
        # The runtime writes tracing logs (INFO/DEBUG/TRACE) to stderr; those are not errors.
        if ($line -match '^\[ERR\]' -and $line -notmatch '\s(INFO|DEBUG|TRACE)\s') {
            # Keep the first real "error:" line; later lines are usually usage hints.
            if (-not $script:activityLastError -or ($line -match '(?i)\berror\b' -and $script:activityLastError -notmatch '(?i)\berror\b')) {
                $script:activityLastError = ($line -replace '^\[ERR\]\s*', '')
            }
        }
        if ($script:activityCancelled) { continue }
        $win.FindName('lblActivityDetail').Text = $line
        $win.FindName('lblActivityDetail').ToolTip = $line
        # Only parse explicit progress reports, not unrelated GPU utilization.
        $percent = $null
        if ($line -match '(?i)(?:compil(?:ing|ed)?|warming|loading|progress)[^\r\n]*?\b(\d+)\s*/\s*(\d+)\b') {
            $done = [double]$Matches[1]; $total = [double]$Matches[2]
            if ($total -gt 0 -and $done -le $total) { $percent = 100 * $done / $total }
        } elseif ($line -match '(?i)(?:^\s*|\bprogress\s*[:=]\s*)(\d{1,3}(?:\.\d+)?)\s*%') {
            if ([double]$Matches[1] -le 100) { $percent = [double]$Matches[1] }
        }
        if ($null -ne $percent) {
            $win.FindName('activityProgress').IsIndeterminate = $false
            $win.FindName('activityProgress').Value = $percent
            $eta = if ($line -match '\bETA\s+(\d[\d:]*)') { " - ETA $($Matches[1])" } else { '' }
            $win.FindName('lblActivityPercent').Text = ('{0:0}%{1}' -f $percent, $eta)
        } elseif ($line -match '(?i)^(?:starting|launching|loading|warming|compiling)\b') {
            $win.FindName('activityProgress').IsIndeterminate = $true
            $win.FindName('lblActivityPercent').Text = ''
        }
    }
}

function Stop-LauncherActivity {
    if (-not $runner.IsRunning -or $script:activityCancelled) { return }
    try {
        $runner.Stop()
        $script:activityCancelled = $true
        $win.FindName('lblActivityTitle').Text = 'CANCELLING'
        $win.FindName('lblActivityDetail').Text = 'Stopping the process and its child processes...'
        $win.FindName('btnActivityCancel').IsEnabled = $false
        $btnCmdStop.IsEnabled = $false
    } catch {
        $script:activityLastError = $_.Exception.Message
        $win.FindName('lblActivityDetail').Text = "Could not stop the process: $($_.Exception.Message)"
    }
}

function Start-GameOperation([bool]$warmOnly) {
    if ($runner.IsRunning -or $script:activityActive) { Show-ActivityBar; return }
    $kind = if ($warmOnly) { 'warm' } else { 'play' }
    $title = if ($warmOnly) { 'Warming shaders' } else { 'Starting game' }
    Start-LauncherActivity $kind $title
    try {
        $playScript = Join-Path $RepoRoot 'lsd-play.ps1'
        if (-not (Test-Path -LiteralPath $playScript -PathType Leaf)) {
            Complete-LauncherActivity 'failed' "Missing lsd-play.ps1 in $RepoRoot. Put these launcher files in your complete VIctoryLSD repository."
            return
        }
        if (-not $tbGame.Text.Trim() -or -not (Test-Path -LiteralPath $tbGame.Text.Trim() -PathType Leaf)) {
            Complete-LauncherActivity 'failed' 'Choose a valid game executable in Settings, then try again.'
            return
        }
        $runtime = $tbVictory.Text.Trim()
        if ($runtime -and -not [System.IO.Path]::IsPathRooted($runtime)) { $runtime = Join-Path $RepoRoot $runtime }
        if (-not $runtime -or -not (Test-Path -LiteralPath $runtime -PathType Leaf)) {
            Complete-LauncherActivity 'failed' 'The VIctoryLSD runtime was not found. Select the runtime executable in Settings.'
            return
        }
        $saved = Save-Settings
        if ($null -eq $saved) { Complete-LauncherActivity 'failed' 'Settings were not saved. Check the working folder in Settings.'; return }
        # -File passes lsd-play.ps1's own exit code through; -OutputFormat Text keeps
        # redirected output as plain text instead of CLIXML.
        $warmArg = if ($warmOnly) { ' -WarmOnly' } else { '' }
        Run-InCmdPane $title 'powershell.exe' "-NoProfile -NonInteractive -ExecutionPolicy Bypass -OutputFormat Text -File `"$playScript`"$warmArg" $kind
    } catch {
        Complete-LauncherActivity 'failed' $_.Exception.Message
        $tbConsole.AppendText("`r`n[ERR] $($_.Exception.Message)`r`n")
    }
}

$win.FindName('btnActivityCancel').Add_Click({ Stop-LauncherActivity })
$win.FindName('btnActivityDismiss').Add_Click({ Hide-ActivityBar })
$win.FindName('btnActivityDetails').Add_Click({ Set-CmdVisible ($pnlCmd.Visibility -ne 'Visible') })


function Update-LauncherProcess {
    $chunk = $runner.Drain()
    if ($chunk) {
        $tbConsole.AppendText($chunk)
        $tbConsole.ScrollToEnd()
        Update-ActivityOutput $chunk
        if ($script:activeRunKind -eq 'bench') { [void]$script:benchOutputBuf.Append($chunk) }
    }
    $running = $runner.IsRunning
    $btnCmdStop.IsEnabled = $running -and -not $script:activityCancelled
    if ($script:activityActive -and $script:activityStarted) {
        $elapsed = [DateTime]::UtcNow - $script:activityStarted
        $win.FindName('lblActivityElapsed').Text = ('{0:00}:{1:00}' -f [Math]::Floor($elapsed.TotalMinutes), $elapsed.Seconds)
        if ($running -and -not $script:activityHasOutput -and $elapsed.TotalSeconds -ge 5 -and -not $script:activityCancelled) {
            $win.FindName('lblActivityDetail').Text = 'Process is running. Waiting for shader or game output...'
        }
    }
    if (-not $running -and -not $runner.HasPendingOutput -and $script:activeRunKind) {
        $finishedKind = $script:activeRunKind
        $finishedName = $script:activeBenchName
        $script:activeRunKind = $null
        $script:activeBenchName = $null
        $exitCode = $runner.ExitCode
        $tbConsole.AppendText("`r`n--- Process exited (code $exitCode) ---`r`n")
        if ($script:activityCancelled) {
            Complete-LauncherActivity 'cancelled'
        } elseif ($exitCode -eq 0) {
            Complete-LauncherActivity 'success'
        } else {
            $message = if ($script:activityLastError) { $script:activityLastError } else { "Process exited with code $exitCode. Open Details for the full output." }
            Complete-LauncherActivity 'failed' $message
        }
        if ($finishedKind -eq 'bench' -and -not $script:activityCancelled) {
            $workDir = $tbWorkDir.Text.Trim()
            $candLog = Join-Path (Join-Path $workDir 'logs') "$finishedName.log"
            if (-not (Test-Path $candLog)) { $candLog = Join-Path $workDir "$finishedName.log" }
            $prevChamp = $script:abChampLogName
            Refresh-AbLogs -selectLastFile $candLog -forceChampFile $prevChamp
            $summaryText = $script:benchOutputBuf.ToString().Trim()
            if (-not $summaryText) { $summaryText = '(No output captured from lsd-bench.py)' }
            Show-BenchResultDialog "A/B Benchmark Result - $finishedName" $summaryText
        }
    }
}
$timer = New-Object System.Windows.Threading.DispatcherTimer
$timer.Interval = [TimeSpan]::FromMilliseconds(80)
$timer.Add_Tick({ Update-LauncherProcess })
$timer.Start()

function Test-LauncherDependency([string]$path) {
    if (Test-Path -LiteralPath $path -PathType Leaf) { return $true }
    [System.Windows.MessageBox]::Show(
        "Required file is missing: $path`n`nPlace the launcher files in your complete VIctoryLSD repository, or restore the missing file.",
        "Launcher file missing", "OK", "Warning") | Out-Null
    return $false
}

function Run-InCmdPane($title, $exe, $argsStr, [string]$kind = 'other', [string]$benchName = $null) {
    if ($runner.IsRunning) { Show-ActivityBar; return }
    if (-not $script:activityActive) { Start-LauncherActivity $kind $title }
    if ($kind -notin @('warm', 'play')) { Set-CmdVisible $true }
    $lblCmdTitle.Text = "Console: $title"
    $tbConsole.AppendText("`r`n=== $title ===`r`n")
    $tbConsole.ScrollToEnd()
    $script:activeRunKind = $kind
    $script:activeBenchName = $benchName
    if ($kind -eq 'bench') { $script:benchOutputBuf.Clear() | Out-Null }
    try {
        $runner.Start($exe, $argsStr, $RepoRoot)
        $win.FindName('lblActivityDetail').Text = 'Process started. Waiting for output...'
        $btnCmdStop.IsEnabled = $true
    } catch {
        $script:activeRunKind = $null
        $script:activeBenchName = $null
        $tbConsole.AppendText("[ERR] $($_.Exception.Message)`r`n")
        Complete-LauncherActivity 'failed' $_.Exception.Message
    }
}

$btnSave.Add_Click({
    $saved = Save-Settings
    if ($null -eq $saved) { return }
    [System.Windows.MessageBox]::Show("Saved settings to:`n$SettingsPath`n$ChampPath", "VIctory Low Spec Demon Setup", "OK", "Information") | Out-Null
})
$btnWarm.Add_Click({ Start-GameOperation $true })
$btnPlay.Add_Click({ Start-GameOperation $false })

# --- Dev Settings: A/B Testing Handlers ---
$btnBenchRun.Add_Click({
    $saved = Save-Settings
    if ($null -eq $saved) { return }
    if (-not $saved.game_exe -or -not (Test-Path $saved.game_exe)) {
        [System.Windows.MessageBox]::Show("Please select a valid game executable first.", "Missing Game EXE", "OK", "Warning") | Out-Null
        return
    }
    $runName = $tbBenchName.Text.Trim()
    if (-not $runName) { $runName = "ab-test" }
    $durVal = Parse-IntClamp $tbBenchDur.Text 210 0 3600
    $benchPy = Join-Path $RepoRoot "lsd-bench.py"
    if (-not (Test-LauncherDependency $benchPy)) { return }
    $argLine = "`"$benchPy`" --name `"$runName`" --duration $durVal --champ"
    Run-InCmdPane "A/B Bench: $runName" "python.exe" $argLine "bench" $runName
})

$btnCompareSel.Add_Click({
    $saved = Save-Settings
    if ($null -eq $saved) { return }
    $paths = @()
    if ($script:abChampLogName -and $script:abLogsByName.ContainsKey($script:abChampLogName)) {
        $paths += $script:abLogsByName[$script:abChampLogName]
    }
    if ($cbLastLog.SelectedItem -and $script:abLogsByName.ContainsKey([string]$cbLastLog.SelectedItem)) {
        $lp = $script:abLogsByName[[string]$cbLastLog.SelectedItem]
        if ($paths -notcontains $lp) { $paths += $lp }
    }
    if ($paths.Count -eq 0) {
        [System.Windows.MessageBox]::Show("No logs selected to compare.", "VIctory Low Spec Demon Setup", "OK", "Information") | Out-Null
        return
    }
    $cmpPy = Join-Path $RepoRoot "lsd-compare.py"
    if (-not (Test-LauncherDependency $cmpPy)) { return }
    $quoted = ($paths | ForEach-Object { "`"$_`"" }) -join " "
    Run-InCmdPane "A/B Compare" "python.exe" "`"$cmpPy`" $quoted"
})

$btnComparePick.Add_Click({
    $saved = Save-Settings
    if ($null -eq $saved) { return }
    $dlg = New-Object Microsoft.Win32.OpenFileDialog
    $dlg.Multiselect = $true
    $dlg.Title = "Select 2 or more benchmark logs to compare (first = baseline)"
    $dlg.Filter = "Log files (*.log)|*.log|All files (*.*)|*.*"
    if ($saved.logs_dir -and (Test-Path $saved.logs_dir)) {
        $dlg.InitialDirectory = $saved.logs_dir
    } elseif ($saved.work_dir -and (Test-Path $saved.work_dir)) {
        $dlg.InitialDirectory = $saved.work_dir
    }
    if ($dlg.ShowDialog() -and $dlg.FileNames.Count -gt 0) {
        $cmpPy = Join-Path $RepoRoot "lsd-compare.py"
        $quoted = ($dlg.FileNames | ForEach-Object { "`"$_`"" }) -join " "
        Run-InCmdPane "A/B Compare ($($dlg.FileNames.Count) logs)" "python.exe" "`"$cmpPy`" $quoted"
    }
})

# Initial population of A/B Testing stats from existing logs in Work Dir
Refresh-AbLogs

$win.Add_Closing({
    $timer.Stop()
})

[void]$win.ShowDialog()
