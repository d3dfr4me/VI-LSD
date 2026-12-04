//! Unified shader & pipeline cache layout, initialization, and profile tracking.
//!
//! All shader translations, compiled host pipelines (`host-pipelines.bin`),
//! known pipeline recordings (`known-pipelines.bin` / `known-shaders.bin`),
//! static sampler ordering (`static-samplers.txt`), and warm/run profiles live
//! under one `<cache_dir>` root resolved by `victory_core::Config`.

use std::path::{Path, PathBuf};

use victory_shader::emit::ShaderProfile;

/// Canonical paths under a single `<cache_dir>` root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheLayout {
    pub root: PathBuf,
    pub shaders: PathBuf,
    pub pipelines: PathBuf,
}

impl CacheLayout {
    pub fn from_root(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let shaders = root.join("shaders");
        let pipelines = root.join("pipelines");
        Self { root, shaders, pipelines }
    }

    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.shaders)?;
        std::fs::create_dir_all(&self.pipelines)?;
        Ok(())
    }

    pub fn library_file(&self) -> PathBuf {
        self.pipelines.join("host-pipelines.bin")
    }

    pub fn early_file(&self) -> PathBuf {
        self.pipelines.join("early-pipelines.txt")
    }

    pub fn slow_file(&self) -> PathBuf {
        self.pipelines.join("slow-pipelines.txt")
    }

    pub fn warm_done_file(&self) -> PathBuf {
        self.pipelines.join("warm-done.txt")
    }

    pub fn warm_bad_file(&self) -> PathBuf {
        self.pipelines.join("warm-bad.txt")
    }

    /// Profile written by the most recent `victory warm`.
    pub fn warm_profile_file(&self) -> PathBuf {
        self.pipelines.join("profile.txt")
    }

    /// Profile written by the most recent game run (`victory run` / `victory play`),
    /// inherited automatically by standalone `victory warm` when flags are unset.
    pub fn last_run_profile_file(&self) -> PathBuf {
        self.pipelines.join("last-run-profile.txt")
    }
}

/// Initializes the unified shader + pipeline cache under `root`.
///
/// When `with_pipeline_library` is true, also enables `ID3D12PipelineLibrary`
/// (`host-pipelines.bin`) and `known-pipelines.bin` recording.
pub fn init(root: impl Into<PathBuf>, with_pipeline_library: bool) -> CacheLayout {
    let layout = CacheLayout::from_root(root);
    let _ = layout.ensure_dirs();
    #[cfg(windows)]
    {
        crate::pipeline::samplers::use_folder(layout.pipelines.clone());
        if with_pipeline_library {
            crate::pipeline::use_pipeline_cache(layout.pipelines.clone());
        }
        crate::shader_cache::use_shader_cache(layout.shaders.clone());
    }
    #[cfg(not(windows))]
    let _ = with_pipeline_library;
    layout
}

/// Short 16-hex-char identifier for a profile's translator source + switches.
pub fn profile_short_hash(profile: &ShaderProfile) -> String {
    let mut h = blake3::Hasher::new();
    h.update(profile.source_hash.as_bytes());
    h.update(&[0]);
    for (k, v) in &profile.switches {
        h.update(k.as_bytes());
        h.update(b"=");
        h.update(v.as_bytes());
        h.update(&[0]);
    }
    h.finalize().to_hex()[..16].to_owned()
}

pub fn write_profile(path: &Path, profile: &ShaderProfile) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, profile.to_text());
}

pub fn read_profile(path: &Path) -> Option<ShaderProfile> {
    let text = std::fs::read_to_string(path).ok()?;
    ShaderProfile::from_text(&text)
}

/// If `VICTORY_SHADER_OPT` is not explicitly set in the environment, checks
/// whether a matching warmed pipeline library (`host-pipelines.bin` +
/// `profile.txt`) was built with `--wide-opt` (`WIDE` bit 64). If so, selects
/// that `VICTORY_SHADER_OPT` automatically; otherwise falls back to normal (63).
///
/// Must be called before `victory_shader::emit::shader_opt()` is first queried.
fn auto_select_wide_opt(layout: &CacheLayout) {
    if std::env::var_os("VICTORY_SHADER_OPT").is_some() {
        return;
    }
    let lib_ok = std::fs::metadata(layout.library_file()).is_ok_and(|m| m.len() > 0);
    if !lib_ok {
        return;
    }
    let Some(warmed) = read_profile(&layout.warm_profile_file()) else {
        return;
    };
    if warmed.source_hash != ShaderProfile::current_source_hash() {
        return;
    }
    let wide_val = warmed
        .switches
        .iter()
        .find(|(k, _)| k == "VICTORY_SHADER_OPT")
        .and_then(|(_, v)| v.parse::<u32>().ok())
        .filter(|&v| (v & victory_shader::emit::shader_opt_bits::WIDE) != 0);
    if let Some(val) = wide_val {
        // SAFETY: called once during single-threaded startup before any shader
        // translation threads start or `shader_opt()` initializes its OnceLock.
        unsafe { std::env::set_var("VICTORY_SHADER_OPT", val.to_string()) };
        tracing::info!(
            shader_opt = val,
            cache = %layout.root.display(),
            "auto-selected wide-opt from warmed pipeline cache"
        );
    }
}

/// Records the active game run's shader profile and checks it against the last
/// warmed `profile.txt`, logging a clear warning if any shader switch differs.
pub fn note_run_startup(layout: &CacheLayout) {
    auto_select_wide_opt(layout);
    let current = ShaderProfile::current();
    write_profile(&layout.last_run_profile_file(), &current);

    let hash = profile_short_hash(&current);
    let lib_mb = std::fs::metadata(layout.library_file())
        .map(|m| m.len() as f64 / (1024.0 * 1024.0))
        .unwrap_or(0.0);
    let early_count = std::fs::read_to_string(layout.early_file())
        .map(|s| s.lines().filter(|l| !l.is_empty()).count())
        .unwrap_or(0);
    #[cfg(windows)]
    let static_samplers = crate::pipeline::static_samplers_enabled();
    #[cfg(not(windows))]
    let static_samplers = true;

    tracing::info!(
        cache = %layout.root.display(),
        profile = %hash,
        library_mb = format_args!("{lib_mb:.1}"),
        early = early_count,
        static_samplers,
        "unified shader/pipeline cache ready"
    );

    if let Some(warmed) = read_profile(&layout.warm_profile_file()) {
        // Ignore host_settings when comparing at early startup (before D3D12 device init).
        let current_cmp = ShaderProfile { host_settings: [0; 4], ..current.clone() };
        let warmed_cmp = ShaderProfile { host_settings: [0; 4], ..warmed };
        let diffs = current_cmp.diff(&warmed_cmp);
        if !diffs.is_empty() {
            tracing::warn!(
                cache = %layout.root.display(),
                diffs = %diffs.join(", "),
                "pipeline cache was warmed with different shader settings; re-run `victory warm --used` to avoid shader/PSO misses"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_paths_share_single_root() {
        let layout = CacheLayout::from_root("/tmp/vcache");
        assert_eq!(layout.shaders, PathBuf::from("/tmp/vcache/shaders"));
        assert_eq!(layout.pipelines, PathBuf::from("/tmp/vcache/pipelines"));
        assert_eq!(layout.library_file(), PathBuf::from("/tmp/vcache/pipelines/host-pipelines.bin"));
        assert_eq!(layout.warm_profile_file(), PathBuf::from("/tmp/vcache/pipelines/profile.txt"));
        assert_eq!(layout.last_run_profile_file(), PathBuf::from("/tmp/vcache/pipelines/last-run-profile.txt"));
    }

    #[test]
    fn profile_round_trip_and_diff() {
        let dir = tempfile::tempdir().unwrap();
        let layout = CacheLayout::from_root(dir.path());
        let p1 = ShaderProfile::current();
        write_profile(&layout.warm_profile_file(), &p1);
        let p2 = read_profile(&layout.warm_profile_file()).expect("read back");
        assert_eq!(p1, p2);
        assert!(p1.diff(&p2).is_empty());

        let mut p3 = p1.clone();
        if let Some((_, v)) = p3.switches.iter_mut().find(|(k, _)| k == "VICTORY_SHADER_OPT") {
            *v = "127".to_owned();
        }
        let diffs = p3.diff(&p1);
        assert!(diffs.iter().any(|d| d.contains("VICTORY_SHADER_OPT")), "{diffs:?}");
    }
}
