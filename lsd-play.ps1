param(
    [switch]$WarmOnly
)
$ErrorActionPreference = "Stop"
$RepoRoot = $PSScriptRoot
$SettingsPath = Join-Path $RepoRoot "lsd-settings.json"
if (-not (Test-Path $SettingsPath)) {
    Write-Error "Missing $SettingsPath. Run LSD-Setup.cmd (or lsd-setup.ps1) first."
    exit 1
}
$cfg = Get-Content -Path $SettingsPath -Raw -Encoding UTF8 | ConvertFrom-Json

# Guard: Working Directory must NOT be the repo folder or inside it (.victory-root)
$normRepo = [System.IO.Path]::GetFullPath($RepoRoot).TrimEnd('\', '/')
foreach ($dirProp in @("work_dir", "cache_dir", "data_dir")) {
    $d = [string]$cfg.$dirProp
    if ($d) {
        $normD = [System.IO.Path]::GetFullPath($d).TrimEnd('\', '/')
        if ($normD.Equals($normRepo, [System.StringComparison]::OrdinalIgnoreCase) -or
            $normD.StartsWith($normRepo + "\", [System.StringComparison]::OrdinalIgnoreCase) -or
            (Test-Path (Join-Path $normD ".victory-root"))) {
            Write-Error "Invalid $dirProp ('$d'): cannot be the repository folder or inside '$RepoRoot'. Run LSD-Setup.cmd and pick a Working Directory outside the repo."
            exit 1
        }
    }
}

$victoryExe = [string]$cfg.victory_exe
if (-not $victoryExe) { $victoryExe = "target\release\VIctoryLSD.exe" }
if (-not [System.IO.Path]::IsPathRooted($victoryExe)) {
    $victoryExe = Join-Path $RepoRoot $victoryExe
}
if (-not (Test-Path $victoryExe)) {
    Write-Error "VIctoryLSD.exe not found at $victoryExe. Build it with lsd-build.ps1 or set its path in LSD-Setup.cmd."
    exit 1
}

# Clear stale VICTORY_* env vars
Get-ChildItem Env:VICTORY_* | Remove-Item -ErrorAction SilentlyContinue

$workDir  = if ($cfg.work_dir)  { [string]$cfg.work_dir  } else { "" }
$cacheDir = if ($cfg.cache_dir) { [string]$cfg.cache_dir } elseif ($workDir) { Join-Path $workDir "cache" } else { "" }
$dataDir  = if ($cfg.data_dir)  { [string]$cfg.data_dir  } elseif ($workDir) { Join-Path $workDir "data"  } else { "" }
$logsDir  = if ($cfg.logs_dir)  { [string]$cfg.logs_dir  } elseif ($workDir) { Join-Path $workDir "logs"  } else { "" }

if ($cacheDir) {
    $cacheDir = [System.IO.Path]::GetFullPath($cacheDir)
    $env:VICTORY_CACHE = $cacheDir
    $env:VICTORY_CACHE_DIR = $cacheDir
}
if ($dataDir) {
    $dataDir = [System.IO.Path]::GetFullPath($dataDir)
    $env:VICTORY_DATA = $dataDir
    $env:VICTORY_DATA_DIR = $dataDir
}
if ($cfg.game_exe -and (Test-Path ([string]$cfg.game_exe))) {
    $env:VICTORY_GAME_DIR = Split-Path -Parent ([System.IO.Path]::GetFullPath([string]$cfg.game_exe))
}

# Core + Champion env vars (all --champ optimizations enabled by default)
$envMap = @{
    "VICTORY_FRAME_INTERVAL_US"               = "1000"
    "VICTORY_KEEP_FREED"                      = "0"
    "VICTORY_WINDOW_KB"                       = "128"
    "VICTORY_CARD_BUFFERS"                    = "1"
    "VICTORY_CARD_BUFFERS_MIN_KB"             = "64"
    "VICTORY_CARD_BUFFERS_MB"                 = "1024"
    "VICTORY_WINDOWS_BAR_MB"                  = "2048"
    "VICTORY_SKIP_BINK"                       = $(if ($cfg.skip_bink) { "1" } else { "0" })
    "VICTORY_PIPELINE_WORKERS"                = "4"
    "VICTORY_TEXTURE_ROOM_PERCENT"            = "97"
    "VICTORY_CARD_ROOM_FOR_TARGETS_MB"        = "512"
    "VICTORY_CARD_ROOM_FOR_TARGETS_SETTLE_MS" = "20000"
    "VICTORY_HELPER_PRIORITY"                 = "2"
    "VICTORY_SLOT_EVICT"                      = "1"
    "VICTORY_ALLOCATOR_TRIM"                  = "1"
    "VICTORY_ALLOCATOR_TRIM_S"                = "10"
    "VICTORY_BUDGET_PACK"                     = "1"
    "VICTORY_CAPTION_UPTIME"                  = "1"
    "VICTORY_THIN"                            = "1"
    "VICTORY_THIN_THREADS"                    = "5"
    "VICTORY_JOIN_PARTS"                      = "4"
    "VICTORY_RELAY"                           = "2"
    "VICTORY_RELAY_COPY"                      = "1"
    "VICTORY_WIDE_BACK"                       = "1"
    "VICTORY_CARD_REHASH_RUNS"                = "1"
    "VICTORY_JOIN_COPIES"                     = "1"
    "VICTORY_CARD_STEPS"                      = "2"
    "VICTORY_CARD_AWAKE"                      = "1"
    "VICTORY_INDIRECT_WINDOW"                 = "1"
    "VICTORY_INDIRECT_BATCH"                  = "2"
    "VICTORY_UPLOAD_AHEAD"                    = "1"
    "VICTORY_SHOW_AFTER"                      = "1"
    "VICTORY_MAP_THREADS"                     = "1"
    "VICTORY_WC_NO_BACK"                      = "1"
    "VICTORY_WC_NO_BACK_MIN_KB"               = "64"
    "VICTORY_SOFT_VIEWS"                      = "copies"
    "VICTORY_TEXTURE_POOL"                    = "1"
    "VICTORY_RIPE_BLOCKS"                     = "0"
    "VICTORY_TEXTURE_NO_WAIT"                 = "1"
    "VICTORY_TEXTURE_CATCHUP"                 = "1"
    "VICTORY_TEXTURE_STAGE_MS"                = "16"
    "VICTORY_LEVELS_ON_DEMAND"                = "0"
    "VICTORY_PRELUDE_UPLOADS"                 = "1"
    "VICTORY_SHOW_NEW_LATER"                  = "1"
    "VICTORY_POOL_SMALL"                      = "1"
    "VICTORY_BUFFERS_AHEAD"                   = "0"
    "VICTORY_TABLED_REREAD"                   = "1"
    "VICTORY_QUEUE_HOST_TEXTURES"             = "0"
    "VICTORY_HEAP_SYNC_FIRST"                 = "1"
    "VICTORY_SYNC_IN_PLACE"                   = "1"
    "VICTORY_SPANS_QUICK"                     = "1"
    "VICTORY_SYNC_FINE"                       = "1"
    "VICTORY_HEAP_SYNC_AT_SUBMIT"             = "1"
    "VICTORY_AMBIENT"                         = "0.8"
    "VICTORY_AMBIENT_MOST"                    = "4.0"
    "VICTORY_AMBIENT_SETTLE"                  = "0"
    "VICTORY_AMBIENT_REFLECT"                 = "0"
    "VICTORY_AMBIENT_SPECULAR"                = "1"
    "VICTORY_AMBIENT_AIR"                     = "1.5"
    "VICTORY_EARLY_DEPTH"                     = "1"
    "VICTORY_NAN_SCRUB"                       = "1"
    "VICTORY_LEAVE_OUT"                       = "02384a60fda6f2d0,731a39171b568298"
    "VICTORY_PIPELINE_BOOK"                   = "1"
    "VICTORY_BVH_NO_HIT"                      = "1"
    "VICTORY_RT_SKIP_DEAD"                    = "0"
    "VICTORY_RT_SKIP_GATHER_COPY"             = "0"
    "VICTORY_WAIT_RESIDENT"                   = "textures"
    "VICTORY_UPLOAD_POOL_MB"                  = "64"
    "VICTORY_LSD_GIANT_NO_BACK"               = "all"
    "VICTORY_LSD_TEX_COOL_FRAMES"             = "2"
    "VICTORY_LSD_TEX_HASH_EVERY"              = "64"
    "VICTORY_LSD_UNMAP_EVICT"                 = "0"
    "VICTORY_LSD_TEX_POOL_TRIM"               = "1"
    "VICTORY_LSD_ASYNC_BURY"                  = "1"
    "VICTORY_LSD_BAR_ROOM_PERCENT"            = "91"
    "VICTORY_LSD_DEDUP_LOOSE"                 = "1"
    "VICTORY_LSD_LAZY_STAGING"                = "1"
    "VICTORY_LSD_STAGING_DECOMMIT"            = "1"
    "VICTORY_LSD_STAGING_TRIM"                = "1"
    "VICTORY_LSD_LAZY_LIST_HOST"              = "1"
    "VICTORY_LSD_IDLE_LIST_CAP"               = "256"
    "VICTORY_LSD_PRELUDE_CAP"                 = "192"
    "VICTORY_LSD_SEND_SPARE_MB"               = "64"
    "VICTORY_LSD_RING_HOOK"                   = "1"
    "VICTORY_LSD_FRAME_HEAP"                  = "1"
    "VICTORY_LSD_SMART_BARRIERS"              = "1"
    "VICTORY_LSD_DYN_MESH"                    = "1"
    "VICTORY_SEND_BAR"                        = "1"
    "VICTORY_WATER_LIGHT"                     = "0"
    "VICTORY_LIBRARY_STATIC_SAMPLERS"         = "1"
    "VICTORY_LSD_FAST_LISTED"                 = "1"
    "VICTORY_LSD_SUBMIT_PRIO"                 = "1"
    "VICTORY_LSD_ASYNC_PRELUDE"               = "1"
    "VICTORY_LSD_SUBMIT_STEAL"                = "1"
    "VICTORY_LSD_EXACT_READBACK"              = "1"
    "VICTORY_LSD_STREAM05"                    = "1"
    "VICTORY_LSD_GFX09"                       = "1"
    "VICTORY_LSD_LOOSE_SLOT_EVICT"            = "1"
    "VICTORY_LSD_FAST_DYNAMIC_DROP"           = "1"
    "VICTORY_LSD_SHADER_TRIM"                 = "1"
    "VICTORY_LSD_DXIL_TRIM"                   = "1"
    "VICTORY_LSD_NVPH_TRIM"                   = "1"
    "VICTORY_LSD_HEAP_TRIM"                   = "1"
    "VICTORY_LSD_KEEP_INDIRECT_BATCH"         = "1"
    "VICTORY_LSD_DIRECT_CACHE"                = "1"
}

# Apply user-editable champ.txt overrides (KEY=VALUE per line; empty value unsets)
$champPath = Join-Path $RepoRoot "champ.txt"
if (Test-Path $champPath) {
    foreach ($rawLine in (Get-Content -Path $champPath -Encoding UTF8)) {
        $line = ($rawLine -replace '#.*$', '').Trim()
        if (-not $line) { continue }
        $eq = $line.IndexOf("=")
        if ($eq -gt 0) {
            $ck = $line.Substring(0, $eq).Trim()
            $cv = $line.Substring($eq + 1).Trim()
            if ($cv -eq "") { $envMap.Remove($ck) } else { $envMap[$ck] = $cv }
        }
    }
}
$envMap["VICTORY_SKIP_BINK"] = $(if ($cfg.skip_bink) { "1" } else { "0" })

$preset = if ($cfg.vram_preset) { [string]$cfg.vram_preset } else { "8gb_champ" }
if ($preset -eq "under_8gb") {
    $envMap["VICTORY_TEXTURE_MAX"]          = "512"
    $envMap["VICTORY_TEXTURE_ROOM_PERCENT"] = "90"
    $envMap["VICTORY_CARD_BUFFERS_MB"]      = "512"
    $envMap["VICTORY_LSD_UNMAP_EVICT"]      = "1"
    $envMap["VICTORY_LSD_LOOSE_IDLE_EVICT"] = "1"
}

# Max VRAM override: "auto" follows the budget Windows gives the process
$vramLimit = 0
if ([int]::TryParse([string]$cfg.vram_limit_mb, [ref]$vramLimit) -and $vramLimit -gt 0) {
    $envMap["VICTORY_VRAM_LIMIT_MB"] = [string]$vramLimit
}

# Keep LOOSE windows in RAM (don't cache in VRAM)
if ($cfg.keep_loose_in_ram -or $preset -eq "under_8gb") {
    $envMap["VICTORY_WINDOWS_BAR_MB"]  = "0"
    $envMap["VICTORY_CARD_WINDOWS_MB"] = "0"
}

# Normal CPU/slot eviction high & low thresholds (8 GB and lower share --champ 85%/75%)
$defHigh = if ($preset -eq "over_8gb_champ") { 90 } else { 85 }
$defLow  = if ($preset -eq "over_8gb_champ") { 85 } else { 75 }
$highPct = if ($cfg.slot_evict_override -and $cfg.slot_evict_high_percent) { [int]$cfg.slot_evict_high_percent } else { $defHigh }
$lowPct  = if ($cfg.slot_evict_override -and $cfg.slot_evict_low_percent)  { [int]$cfg.slot_evict_low_percent  } else { $defLow }
$envMap["VICTORY_SLOT_EVICT_PERCENT"]     = [string]$highPct
$envMap["VICTORY_SLOT_EVICT_LOW_PERCENT"] = [string]$lowPct

# Opt-in aggressive shader-flagged VRAM eviction (OFF unless explicitly enabled)
if ($cfg.aggressive_sampled_evict) {
    $envMap["VICTORY_SAMPLED_MARKS"] = "1"
    $envMap["VICTORY_SAMPLED_EVICT"] = "1"
}

# Physical CPU core scaling for THIN & Map threads (never virtual/SMT cores)
function Get-PhysicalCoreCount {
    try {
        $cores = (Get-CimInstance -ClassName Win32_Processor -ErrorAction Stop | Measure-Object -Property NumberOfCores -Sum).Sum
        if ($cores -and [int]$cores -gt 0) { return [int]$cores }
    } catch {}
    try {
        $cores = (Get-WmiObject -Class Win32_Processor -ErrorAction Stop | Measure-Object -Property NumberOfCores -Sum).Sum
        if ($cores -and [int]$cores -gt 0) { return [int]$cores }
    } catch {}
    return [Math]::Max(2, [int]([Environment]::ProcessorCount / 2))
}

$autoThreads = if ($null -ne $cfg.PSObject.Properties["auto_cpu_threads"]) { [bool]$cfg.auto_cpu_threads } else { $true }
if ($autoThreads) {
    $physCores   = Get-PhysicalCoreCount
    $thinThreads = [Math]::Max(1, [Math]::Min(7, $physCores - 1))
    $mapThreads  = if ($physCores -ge 9) { 2 } else { 1 }
    $dsWorkers   = 0
} else {
    $thinThreads = if ($cfg.thin_threads) { [Math]::Min(32, [Math]::Max(1, [int]$cfg.thin_threads)) } else { 5 }
    $mapThreads  = if ($cfg.map_threads)  { [Math]::Min(8,  [Math]::Max(1, [int]$cfg.map_threads))  } else { 1 }
    $dsWorkers   = if ($null -ne $cfg.PSObject.Properties["dstorage_workers"]) { [Math]::Min(32, [Math]::Max(0, [int]$cfg.dstorage_workers)) } else { 0 }
}
$envMap["VICTORY_THIN_THREADS"] = [string]$thinThreads
$envMap["VICTORY_MAP_THREADS"]  = [string]$mapThreads
if ($dsWorkers -gt 0) {
    $envMap["VICTORY_DSTORAGE_WORKERS"] = [string]$dsWorkers
}

# THIN + GPU submit/relay thread priority
$prioSetting = if ($null -ne $cfg.PSObject.Properties["thread_priority"] -and $cfg.thread_priority) { [string]$cfg.thread_priority } else { "highest" }
switch ($prioSetting) {
    "time_critical" { $envMap["VICTORY_HELPER_PRIORITY"] = "15"; $envMap["VICTORY_LSD_SUBMIT_PRIO"] = "1" }
    "15"            { $envMap["VICTORY_HELPER_PRIORITY"] = "15"; $envMap["VICTORY_LSD_SUBMIT_PRIO"] = "1" }
    "above_normal"  { $envMap["VICTORY_HELPER_PRIORITY"] = "1";  $envMap["VICTORY_LSD_SUBMIT_PRIO"] = "0" }
    "1"             { $envMap["VICTORY_HELPER_PRIORITY"] = "1";  $envMap["VICTORY_LSD_SUBMIT_PRIO"] = "0" }
    "normal"        { $envMap["VICTORY_HELPER_PRIORITY"] = "0";  $envMap["VICTORY_LSD_SUBMIT_PRIO"] = "0" }
    "0"             { $envMap["VICTORY_HELPER_PRIORITY"] = "0";  $envMap["VICTORY_LSD_SUBMIT_PRIO"] = "0" }
    default         { $envMap["VICTORY_HELPER_PRIORITY"] = "2";  $envMap["VICTORY_LSD_SUBMIT_PRIO"] = "0" }
}

# DirectStorage world-streaming worker priority (-2..2, or 15: time critical; default -1)
$dsPrio = if ($null -ne $cfg.PSObject.Properties["dstorage_priority"]) { $(if ([int]$cfg.dstorage_priority -eq 15) { 15 } else { [Math]::Min(2, [Math]::Max(-2, [int]$cfg.dstorage_priority)) }) } else { -1 }
$envMap["VICTORY_DSTORAGE_PRIORITY"] = [string]$dsPrio

# BCPack offload to another machine running lsd-offload (an IP, optionally :port; empty: off)
if ($cfg.offload_ip -and ([string]$cfg.offload_ip).Trim()) {
    $envMap["VICTORY_OFFLOAD"] = ([string]$cfg.offload_ip).Trim()
}

# DLSS Frame Generation launch flag (ready at launch; pick 2X/3X/4X/etc. in-game via F1 menu)
$fgEnabled = ($null -ne $cfg.PSObject.Properties["dlss_framegen"] -and [bool]$cfg.dlss_framegen)
if ($fgEnabled) {
    $envMap["VICTORY_FRAMEGEN"] = "1"
    if (-not $envMap.ContainsKey("VICTORY_FRAMEGEN_X"))    { $envMap["VICTORY_FRAMEGEN_X"]    = "0" }
    if (-not $envMap.ContainsKey("VICTORY_MENU_FRAMEGEN")) { $envMap["VICTORY_MENU_FRAMEGEN"] = "0" }
    if (-not $envMap.ContainsKey("VICTORY_STREAMLINE_DIR")) {
        foreach ($slCand in @(
            (Join-Path $RepoRoot "nvidia-sdk\Streamline\bin\x64"),
            (Join-Path $env:LOCALAPPDATA "victory\nvidia-sdk\Streamline\bin\x64")
        )) {
            if (Test-Path (Join-Path $slCand "sl.interposer.dll")) {
                $envMap["VICTORY_STREAMLINE_DIR"] = $slCand
                break
            }
        }
    }
}
# AMD FSR 3 Frame Generation launch flag (2X; requires FidelityFX DLLs from Get-AMD-FSR.cmd + DLSS upscaling from Get-NVIDIA-DLSS.cmd)
$fsrFgEnabled = ($null -ne $cfg.PSObject.Properties["fsr_framegen"] -and [bool]$cfg.fsr_framegen)
if ($fsrFgEnabled -and -not $fgEnabled) {
    $envMap["VICTORY_FSR_FRAMEGEN"] = "1"
    if (-not $envMap.ContainsKey("VICTORY_DLSS"))          { $envMap["VICTORY_DLSS"]          = "1" }
    if (-not $envMap.ContainsKey("VICTORY_FRAMEGEN_X"))    { $envMap["VICTORY_FRAMEGEN_X"]    = "0" }
    if (-not $envMap.ContainsKey("VICTORY_MENU_FRAMEGEN")) { $envMap["VICTORY_MENU_FRAMEGEN"] = "0" }
    if (-not $envMap.ContainsKey("VICTORY_MENU_FG_TYPE"))  { $envMap["VICTORY_MENU_FG_TYPE"]  = "fsr" }
    if (-not $envMap.ContainsKey("VICTORY_FIDELITYFX_DIR")) {
        foreach ($fxCand in @(
            (Join-Path $RepoRoot "amd-sdk\FidelityFX\bin"),
            (Join-Path $env:LOCALAPPDATA "victory\fidelityfx"),
            (Join-Path (Split-Path -Parent $victoryExe) "fidelityfx")
        )) {
            if (Test-Path (Join-Path $fxCand "amd_fidelityfx_framegeneration_dx12.dll")) {
                $envMap["VICTORY_FIDELITYFX_DIR"] = $fxCand
                break
            }
        }
        if (-not $envMap.ContainsKey("VICTORY_FIDELITYFX_DIR")) {
            Write-Host "Warning: AMD FSR 3 DLLs not found. Run Get-AMD-FSR.cmd once to download them (~30 MB)." -ForegroundColor Yellow
        }
    }
    if (-not $envMap.ContainsKey("VICTORY_STREAMLINE_DIR")) {
        foreach ($slCand in @(
            (Join-Path $RepoRoot "nvidia-sdk\Streamline\bin\x64"),
            (Join-Path $env:LOCALAPPDATA "victory\nvidia-sdk\Streamline\bin\x64")
        )) {
            if (Test-Path (Join-Path $slCand "sl.interposer.dll")) {
                $envMap["VICTORY_STREAMLINE_DIR"] = $slCand
                break
            }
        }
        if (-not $envMap.ContainsKey("VICTORY_STREAMLINE_DIR")) {
            Write-Host "Warning: NVIDIA Streamline DLLs not found (FSR 3 FG requires DLSS upscaling). Run Get-NVIDIA-DLSS.cmd once." -ForegroundColor Yellow
        }
    }
}

# Parse optional Dev launch_extra_flags: --champ toggles champ.txt, KEY=VAL sets/unsets env vars, others are CLI args
$extraCliArgs = @()
$rawLaunchFlags = if ($null -ne $cfg.launch_extra_flags) { ([string]$cfg.launch_extra_flags).Trim() } else { "--champ" }
$launchEnvOverrides = [ordered]@{}
$useChampFlag = $false
if ($rawLaunchFlags) {
    $matches = [regex]::Matches($rawLaunchFlags, '(?:"([^"]*)"|(\S+))')
    foreach ($m in $matches) {
        $tok = if ($m.Groups[1].Success) { $m.Groups[1].Value } else { $m.Groups[2].Value }
        if ($tok -eq "--champ") {
            $useChampFlag = $true
        } elseif ($tok -match '^([A-Za-z_][A-Za-z0-9_]*)=(.*)$') {
            $launchEnvOverrides[$Matches[1]] = $Matches[2]
        } else {
            $extraCliArgs += $tok
        }
    }
}
# The launcher settings behind the flags, for the log (paths left out)
$envMap["VICTORY_LSD_SETTINGS"] = ($cfg.PSObject.Properties |
    Where-Object { $_.Name -notmatch '(_dir|_exe)$' } |
    ForEach-Object { "$($_.Name)=$($_.Value)" }) -join "; "
foreach ($ek in $launchEnvOverrides.Keys) {
    $ev = $launchEnvOverrides[$ek]
    if ($ev -eq "") {
        $envMap.Remove($ek)
    } else {
        $envMap[$ek] = $ev
    }
}

# Apply shader optimization mask from lsd-settings.json to both WarmOnly and Play so shader/pipeline caches always match
$optVal = if ($null -ne $cfg.warm_shader_opt -and "$($cfg.warm_shader_opt)" -ne "") { [string]$cfg.warm_shader_opt } else { "63" }
if (-not $launchEnvOverrides.Contains("VICTORY_SHADER_OPT")) {
    $envMap["VICTORY_SHADER_OPT"] = $optVal
}

# Log verbosity chosen in the launcher (VICTORY_LOG filter). "default" keeps the build's own default.
$logLevel = if ($cfg.log_level) { ([string]$cfg.log_level).Trim().ToLowerInvariant() } else { "default" }
if ($logLevel -in @("error","warn","info","debug","trace") -and -not $launchEnvOverrides.Contains("VICTORY_LOG")) {
    $envMap["VICTORY_LOG"] = $logLevel
    if ($logLevel -in @("debug","trace")) { Write-Host "Note: debug/trace output only exists in builds compiled with the 'diagnostics' feature; release builds cap at info." }
}

# Developer Tools X-Ray switches (game runs only). Explicit launch flags still win.
if (-not $WarmOnly -and ($cfg.xray_basic -or $cfg.xray_advanced)) {
    $xrayMap = [ordered]@{ "VICTORY_LSD_XRAY" = "1" }
    if ($cfg.xray_advanced) {
        # 2 = basic plus guest call stacks
        $xrayMap["VICTORY_LSD_XRAY"] = "2"
        foreach ($xk in "VICTORY_LSD_GPU_XRAY", "VICTORY_LSD_RAM_XRAY", "VICTORY_LSD_STALL_XRAY", "VICTORY_LSD_BARRIER_XRAY") { $xrayMap[$xk] = "1" }
    }
    foreach ($xk in $xrayMap.Keys) {
        if (-not $launchEnvOverrides.Contains($xk)) { $envMap[$xk] = $xrayMap[$xk] }
    }
    # The results are info-level log lines
    if ($envMap["VICTORY_LOG"] -in @("error","warn") -and -not $launchEnvOverrides.Contains("VICTORY_LOG")) { $envMap.Remove("VICTORY_LOG") }
    if ($logLevel -in @("error","warn")) { $logLevel = "default" }
}

# Write play/warm logs to <logs_dir>\play\ (subfolder so A/B benchmark view ignores them) and keep newest 20
$logFilePath = ""
if ($logsDir -and -not $launchEnvOverrides.Contains("VICTORY_LOG_FILE")) {
    $playLogsDir = Join-Path ([System.IO.Path]::GetFullPath($logsDir)) "play"
    if (-not (Test-Path $playLogsDir)) {
        New-Item -ItemType Directory -Path $playLogsDir -Force | Out-Null
    }
    $logPrefix = if ($WarmOnly) { "warm" } else { "play" }
    $logStamp  = Get-Date -Format "yyyyMMdd-HHmmss"
    $logFilePath = Join-Path $playLogsDir "$logPrefix-$logStamp.log"
    $envMap["VICTORY_LOG_FILE"] = $logFilePath
    Get-ChildItem -Path $playLogsDir -Filter "*.log" -File -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime -Descending |
        Select-Object -Skip 19 |
        Remove-Item -Force -ErrorAction SilentlyContinue
}

foreach ($k in $envMap.Keys) {
    [Environment]::SetEnvironmentVariable($k, $envMap[$k], "Process")
}

if ($WarmOnly) {
    $warmArgs = @("warm")
    if ($cfg.warm_used_only) {
        $warmArgs += "--used"
        if ($cacheDir) {
            $knownPath = Join-Path $cacheDir "pipelines\known-pipelines.bin"
            if (-not (Test-Path $knownPath)) {
                Write-Host "Note: no pipelines recorded yet ('$knownPath' is missing)." -ForegroundColor Yellow
                Write-Host "      Run the game once first, then run Warm Shaders again." -ForegroundColor Yellow
            }
        }
    }
    $logNote = if ($logFilePath) { ", log=$logFilePath, level=$logLevel" } else { ", level=$logLevel" }
    Write-Host "Running: $victoryExe $($warmArgs -join ' ') (cache=$cacheDir, VICTORY_SHADER_OPT=$($env:VICTORY_SHADER_OPT), EARLY_DEPTH=$($env:VICTORY_EARLY_DEPTH), BVH_NO_HIT=$($env:VICTORY_BVH_NO_HIT), STATIC_SAMPLERS=$($env:VICTORY_LIBRARY_STATIC_SAMPLERS)$logNote)"
    & $victoryExe @warmArgs
    exit $LASTEXITCODE
}

$gameExe = [string]$cfg.game_exe
if (-not $gameExe -or -not (Test-Path $gameExe)) {
    Write-Error "game_scarlett_master.exe not found at '$gameExe'. Run LSD-Setup.cmd to configure it."
    exit 1
}

$consoleProfile = if ($cfg.console_profile) { [string]$cfg.console_profile } else { "series-s" }
$extraNote = if ($rawLaunchFlags) { ", extra='$rawLaunchFlags'" } else { "" }
$fgNote = if ($envMap["VICTORY_FRAMEGEN"] -eq "1") { ", framegen=dlss(F1)" } elseif ($envMap["VICTORY_FSR_FRAMEGEN"] -eq "1") { ", framegen=fsr3(F1)" } else { "" }
$logNote = if ($logFilePath) { ", log=$logFilePath, level=$logLevel" } else { ", level=$logLevel" }
Write-Host "Launching VIctoryLSD ($preset, profile=$consoleProfile, cache=$cacheDir, thin=$($envMap['VICTORY_THIN_THREADS']), map=$($envMap['VICTORY_MAP_THREADS']), prio=$($envMap['VICTORY_HELPER_PRIORITY'])/submit=$($envMap['VICTORY_LSD_SUBMIT_PRIO']), dstorage=$($envMap['VICTORY_DSTORAGE_PRIORITY']), loose_in_ram=$($cfg.keep_loose_in_ram), evict=$highPct%/$lowPct%$fgNote$extraNote$logNote)..."
& $victoryExe run $gameExe --console $consoleProfile --execute @extraCliArgs
exit $LASTEXITCODE
