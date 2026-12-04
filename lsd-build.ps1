param([switch]$Fat)
# Release build for Victory-LSD (reads cpu_target from lsd-settings.json in repo root).
$ErrorActionPreference = "Stop"
$RepoRoot = $PSScriptRoot
$SettingsPath = Join-Path $RepoRoot "lsd-settings.json"
if (-not (Test-Path $SettingsPath)) {
    Write-Error "Missing $SettingsPath. Run LSD-Setup.cmd (or lsd-setup.ps1) first to create it."
    exit 1
}
$cfg = Get-Content -Path $SettingsPath -Raw -Encoding UTF8 | ConvertFrom-Json
$cpuTarget = if ($cfg.cpu_target) { [string]$cfg.cpu_target } else { "native" }
if ($cpuTarget -and $cpuTarget -ne "generic") {
    $env:RUSTFLAGS = "-C target-cpu=$cpuTarget"
}
if ($Fat) {
    $env:CARGO_PROFILE_RELEASE_LTO = "fat"
    $env:CARGO_PROFILE_RELEASE_CODEGEN_UNITS = "1"
} else {
    $env:CARGO_PROFILE_RELEASE_LTO = "thin"
    $env:CARGO_PROFILE_RELEASE_CODEGEN_UNITS = "16"
}
$env:CARGO_PROFILE_RELEASE_OPT_LEVEL = "3"
$manifest = Join-Path $RepoRoot "Cargo.toml"
cargo build --manifest-path $manifest --release --bin VIctoryLSD --quiet
if ($LASTEXITCODE -eq 0) {
    Write-Host "BUILD OK: $(Join-Path $RepoRoot 'target\release\VIctoryLSD.exe')"
}
exit $LASTEXITCODE
