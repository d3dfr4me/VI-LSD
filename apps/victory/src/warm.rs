//! Unified `victory warm`: translates shaders, freezes static-sampler order,
//! compiles known pipelines in crash-isolated workers, and writes
//! `host-pipelines.bin` + `profile.txt` under the single configured cache root.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, IsTerminal, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use victory_hle::cache::{self, CacheLayout};
use victory_hle::known_pipelines as known;

/// Pipelines a child process makes before another takes its place: keeps the
/// driver compiler's memory bounded.
const AT_ONCE: usize = 40;
/// A pipeline that takes longer is treated as a compiler hang.
const LONGEST: Duration = Duration::from_secs(180);
/// Same threshold runs use to mark slow pipelines.
const SLOW_MS: f64 = 1000.0;
/// Pipeline keys most runs draw with, shipped with the build. `--used` adds
/// them to the local lists, which are left as they are. Hashes only.
const COMMON: &str = include_str!("../../../common-pipelines.txt");

fn common() -> impl Iterator<Item = &'static str> {
    COMMON.lines().map(str::trim).filter(|l| !l.is_empty())
}

/// A progress bar with the time left, for one step of the warm-up. Redrawn in
/// place in a console; a line at a time into a pipe (the setup window reads
/// `<label> ... <done> / <total> ... ETA <time>`).
struct Progress {
    label: &'static str,
    total: usize,
    began: Instant,
    console: bool,
    /// Done so far, and when the bar was last drawn.
    state: Mutex<(usize, Option<Instant>)>,
}

impl Progress {
    fn new(label: &'static str, total: usize) -> Self {
        let console = std::io::stdout().is_terminal();
        Self { label, total, began: Instant::now(), console, state: Mutex::new((0, None)) }
    }

    /// One more is done.
    fn tick(&self) {
        let mut state = lock(&self.state);
        state.0 += 1;
        let every = Duration::from_millis(if self.console { 250 } else { 1000 });
        if state.0 < self.total && state.1.is_some_and(|at| at.elapsed() < every) {
            return;
        }
        state.1 = Some(Instant::now());
        let line = progress_line(self.label, state.0, self.total, self.began.elapsed());
        if self.console {
            print!("\r{line:<78}");
            let _ = std::io::stdout().flush();
        } else {
            println!("{line}");
        }
    }

    /// Prints `message` on its own line, not over the bar.
    fn say(&self, message: &str) {
        let mut state = lock(&self.state);
        if self.console && state.1.take().is_some() {
            println!();
        }
        println!("{message}");
    }

    fn finish(&self) {
        if self.console && lock(&self.state).1.take().is_some() {
            println!();
        }
    }
}

/// The time left is from the average pace so far, given after 5 s.
fn progress_line(label: &str, done: usize, total: usize, elapsed: Duration) -> String {
    const WIDTH: usize = 20;
    let total = total.max(1);
    let done = done.min(total);
    let filled = done * WIDTH / total;
    let eta = if done == total || (done > 0 && elapsed.as_secs() >= 5) {
        let left = (elapsed.as_secs_f64() / done as f64 * (total - done) as f64).ceil() as u64;
        let (h, m, s) = (left / 3600, left / 60 % 60, left % 60);
        if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m:02}:{s:02}") }
    } else {
        "--:--".to_owned()
    };
    format!(
        "{label} [{}{}] {done} / {total} ({}%) ETA {eta}",
        "#".repeat(filled),
        "-".repeat(WIDTH - filled),
        done * 100 / total
    )
}

pub struct WarmOptions {
    pub paths: Vec<PathBuf>,
    pub used: bool,
    pub wide_opt: bool,
    pub jobs: Option<usize>,
    pub limit: Option<usize>,
    pub again: bool,
    pub these: Option<String>,
}

/// Applies `last-run-profile.txt` for any shader switch not already set in the
/// current environment, then applies `--wide-opt` if requested.
/// Returns how many switches were inherited from `last-run-profile.txt`.
fn apply_profile_env(layout: &CacheLayout, wide_opt: bool) -> usize {
    let mut inherited = 0usize;
    if let Some(last) = cache::read_profile(&layout.last_run_profile_file()) {
        for (k, v) in last.inheritable_env() {
            if std::env::var_os(&k).is_none() {
                // SAFETY: called at startup before any worker threads are spawned.
                unsafe { std::env::set_var(&k, &v) };
                inherited += 1;
            }
        }
    }
    if wide_opt {
        let all = victory_shader::emit::shader_opt_bits::ALL.to_string();
        // SAFETY: called at startup before any worker threads are spawned.
        unsafe { std::env::set_var("VICTORY_SHADER_OPT", all) };
    }
    inherited
}

pub fn run(opts: WarmOptions) -> Result<()> {
    #[cfg(windows)]
    victory_hle::sysinfo::log(env!("CARGO_PKG_VERSION"), option_env!("VICTORY_BUILD_COMMIT"));
    let cfg = victory_core::Config::load()?;
    let layout = CacheLayout::from_root(&cfg.cache_dir);
    layout
        .ensure_dirs()
        .with_context(|| format!("creating {}", layout.root.display()))?;

    if let Some(these) = opts.these {
        return make_worker(&layout, &these);
    }

    let inherited = apply_profile_env(&layout, opts.wide_opt);
    let _ = cache::init(&layout.root, false);

    let profile = victory_shader::emit::ShaderProfile::current();
    let profile_hash = cache::profile_short_hash(&profile);
    let opt_val = victory_shader::emit::shader_opt();
    let wide_on = (opt_val & victory_shader::emit::shader_opt_bits::WIDE) != 0;
    println!("cache       : {}", layout.root.display());
    println!(
        "profile     : {profile_hash} (shader_opt={opt_val} wide_opt={}, early_depth={}, bvh_no_hit={}, dyn_mesh={}{})",
        if wide_on { "on" } else { "off" },
        u8::from(victory_shader::emit::early_depth()),
        u8::from(victory_shader::emit::bvh_no_hit()),
        u8::from(victory_shader::emit::dyn_mesh_on()),
        if inherited > 0 {
            format!(", inherited {inherited} flags from last run")
        } else {
            String::new()
        },
    );

    // Step 1: Translate shaders from title files (skipped when `--used` is passed).
    if !opts.used {
        let paths = if !opts.paths.is_empty() {
            Some(opts.paths)
        } else {
            cfg.game_dir.clone().map(|d| vec![d])
        };
        if let Some(paths) = paths {
            crate::translate::precompile(paths, opts.jobs)?;
        }
    }

    let began = Instant::now();
    let dir = &layout.pipelines;

    // The pipelines known, and which of them `--used` takes: those earlier runs
    // drew with (`early`), took long (`slow`) or the common list names; never
    // the ones that ended a worker (`bad`).
    let keys = known::keys(dir);
    let bad_file = layout.warm_bad_file();
    let bad_text = std::fs::read_to_string(&bad_file).unwrap_or_default();
    let bad: HashSet<&str> = bad_text.lines().filter_map(|l| l.split(' ').next()).collect();
    let early_text = std::fs::read_to_string(layout.early_file()).unwrap_or_default();
    let early: HashSet<&str> = early_text.lines().filter(|l| !l.is_empty()).collect();
    let slow_text = std::fs::read_to_string(layout.slow_file()).unwrap_or_default();
    let slow: HashSet<&str> = slow_text
        .lines()
        .filter_map(|l| l.split(' ').next())
        .filter(|k| !k.is_empty())
        .collect();

    let shipped: HashSet<&str> = common().collect();
    let wanted = |key: &str| !opts.used || early.contains(key) || slow.contains(key) || shipped.contains(key);

    // Step 2: Freeze static-sampler ordering before computing the warm
    // fingerprint or spawning workers: from the shaders of the pipelines
    // `--used` warms, or from all known shaders without it.
    let used: Option<Vec<usize>> = opts
        .used
        .then(|| (0..keys.len()).filter(|&n| wanted(&keys[n]) && !bad.contains(keys[n].as_str())).collect());
    let mut shaders: Option<Progress> = None;
    let primed = known::prime_samplers(dir, used.as_deref(), |total| {
        shaders.get_or_insert_with(|| Progress::new("warming shaders", total)).tick();
    });
    if let Some(bar) = &shaders {
        bar.finish();
    }
    if primed > 0 {
        println!("samplers    : primed from {primed} shaders{}", if opts.used { " of the used pipelines" } else { " known" });
    }

    // Step 3: Compile known pipelines in crash-isolated child processes.
    // Keyed on normalized translator profile + driver + adapter (not exe path,
    // so renaming victory.exe <-> VIctoryLSD.exe never invalidates warm-done.txt).
    let card = victory_shader::emit::host::hardware_adapter()
        .map(|(_, name, _)| name)
        .unwrap_or_default();
    let fingerprint = {
        let mut h = blake3::Hasher::new();
        h.update(known::fingerprint().as_bytes());
        h.update(card.as_bytes());
        h.finalize().to_hex()[..16].to_owned()
    };

    let done_file = layout.warm_done_file();
    let listed = std::fs::read_to_string(&done_file).unwrap_or_default();
    let mut done: HashSet<&str> = HashSet::new();
    for line in listed.lines() {
        if let Some((of, key)) = line.split_once(' ')
            && of == fingerprint
        {
            done.insert(key);
        }
    }

    // Prioritize pipelines earlier runs drew with (`early`), then `slow`, then the rest.
    let mut all: Vec<usize> = (0..keys.len())
        .filter(|&n| {
            let key = keys[n].as_str();
            (opts.again || !done.contains(key)) && !bad.contains(key) && wanted(key)
        })
        .collect();
    all.sort_by_key(|&n| (!early.contains(keys[n].as_str()), !slow.contains(keys[n].as_str()), &keys[n]));
    all.truncate(opts.limit.unwrap_or(usize::MAX));

    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let jobs = opts.jobs.unwrap_or(cores * 2 / 3).max(1);
    println!(
        "{} pipelines known ({} early, {} slow, {} common listed), {} warmed before ({fingerprint}, on {card}), {} bad; {} to warm, {jobs} processes",
        keys.len(),
        early.len(),
        slow.len(),
        shipped.len(),
        done.len(),
        bad.len(),
        all.len()
    );

    if !all.is_empty() {
        let chunks: Vec<&[usize]> = all.chunks(AT_ONCE).collect();
        let next = AtomicUsize::new(0);
        let state = Mutex::new((Vec::<f64>::new(), 0usize, 0usize));
        let bar = Progress::new("compiling pipelines", all.len());
        let done_out = Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(&done_file)?);
        let slow_out = Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(layout.slow_file())?);
        let bad_out = Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(&bad_file)?);
        std::thread::scope(|s| {
            for _ in 0..jobs.min(chunks.len()) {
                s.spawn(|| {
                    while let Some(&chunk) = chunks.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let mut rest = chunk;
                        while !rest.is_empty() {
                            let (made, ended) = child(rest, |n, ms, there| {
                                if ms >= SLOW_MS {
                                    let _ = writeln!(lock(&slow_out), "\n{} {ms:.0}", keys[n]);
                                }
                                let mut state = lock(&state);
                                state.0.push(ms);
                                state.1 += usize::from(!there);
                                drop(state);
                                bar.tick();
                                if there {
                                    let _ = writeln!(lock(&done_out), "{fingerprint} {}", keys[n]);
                                }
                            });
                            rest = &rest[made.min(rest.len())..];
                            match (ended, rest.split_first()) {
                                (Some(why), Some((&n, after))) => {
                                    bar.say(&format!("pipeline {n} {}: {why}", keys[n]));
                                    let _ = writeln!(lock(&bad_out), "{} {why}", keys[n]);
                                    lock(&state).2 += 1;
                                    bar.tick();
                                    rest = after;
                                }
                                _ => break,
                            }
                        }
                    }
                });
            }
        });
        bar.finish();
        let (mut times, refused, crashed) = state.into_inner().unwrap_or_else(|e| e.into_inner());
        times.sort_by(f64::total_cmp);
        let at = |q: f64| times.get((times.len() as f64 * q) as usize).copied().unwrap_or(0.0);
        println!(
            "{} made in {:.0} s ({refused} have no host pipeline, {crashed} ended their process); ms each: median {:.1}, p90 {:.1}, p99 {:.1}, most {:.0}, sum {:.0} s",
            times.len(),
            began.elapsed().as_secs_f64(),
            at(0.5),
            at(0.9),
            at(0.99),
            times.last().copied().unwrap_or(0.0),
            times.iter().sum::<f64>() / 1e3
        );
    }

    // Step 4: Always populate & save `host-pipelines.bin` and write `profile.txt`.
    into_library(&layout, opts.jobs, opts.used)?;
    cache::write_profile(&layout.warm_profile_file(), &victory_shader::emit::ShaderProfile::current());
    Ok(())
}

/// Populates `host-pipelines.bin` with all early + slow pipelines, and with
/// `used` the common ones too (excluding bad),
/// so the next game launch loads them immediately without compiling.
fn into_library(layout: &CacheLayout, jobs: Option<usize>, used: bool) -> Result<()> {
    let dir = &layout.pipelines;
    let _ = cache::init(&layout.root, true);
    let keys = known::keys(dir);
    let read = |path: PathBuf| std::fs::read_to_string(path).unwrap_or_default();
    let (bad, early, slow) = (read(layout.warm_bad_file()), read(layout.early_file()), read(layout.slow_file()));
    let bad: HashSet<&str> = bad.lines().filter_map(|l| l.split(' ').next()).collect();
    let mut early: HashSet<&str> = early.lines().filter(|l| !l.is_empty()).collect();
    if used {
        for key in common() {
            early.insert(key);
        }
    }
    let slow: HashSet<&str> = slow
        .lines()
        .filter_map(|l| l.split(' ').next())
        .filter(|k| !k.is_empty())
        .collect();
    let mut all: Vec<usize> = (0..keys.len())
        .filter(|&n| {
            let key = keys[n].as_str();
            !bad.contains(key) && (early.contains(key) || slow.contains(key))
        })
        .collect();
    all.sort_by_key(|&n| (!early.contains(keys[n].as_str()), &keys[n]));
    let threads = jobs
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()) * 2 / 3)
        .max(1);
    println!(
        "into the pipeline library: {} pipelines, {threads} threads",
        all.len()
    );
    let began = Instant::now();
    let made = AtomicUsize::new(0);
    let bar = Progress::new("loading library", all.len());
    std::thread::scope(|s| {
        for t in 0..threads {
            let these: Vec<usize> = all.iter().copied().skip(t).step_by(threads).collect();
            let (made, bar) = (&made, &bar);
            s.spawn(move || {
                known::make(dir, &these, |_, came| {
                    let Some((_, there)) = came else { return };
                    made.fetch_add(usize::from(there), Ordering::Relaxed);
                    bar.tick();
                });
            });
        }
    });
    bar.finish();
    known::keep_library();
    println!(
        "{} of {} in the pipeline library in {:.0} s",
        made.load(Ordering::Relaxed),
        all.len(),
        began.elapsed().as_secs_f64()
    );
    Ok(())
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Spawns a child process to compile `these` pipelines; returns how many it
/// finished and why it exited if it failed or hung.
fn child(these: &[usize], mut each: impl FnMut(usize, f64, bool)) -> (usize, Option<String>) {
    let list: Vec<String> = these.iter().map(usize::to_string).collect();
    let spawned = std::env::current_exe().and_then(|exe| {
        use std::os::windows::process::CommandExt;
        const IDLE_PRIORITY_CLASS: u32 = 0x40;
        Command::new(exe)
            .args(["warm", "--these", &list.join(",")])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(IDLE_PRIORITY_CLASS)
            .spawn()
    });
    let Ok(mut process) = spawned else { return (these.len(), None) };
    let Some(out) = process.stdout.take() else { return (these.len(), None) };
    let process = Mutex::new(process);
    let (heard, over) = (Mutex::new(Instant::now()), AtomicBool::new(false));
    let hung = AtomicBool::new(false);
    let mut made = 0;
    std::thread::scope(|s| {
        s.spawn(|| {
            while !over.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(500));
                if lock(&heard).elapsed() > LONGEST {
                    hung.store(true, Ordering::Relaxed);
                    let _ = lock(&process).kill();
                    return;
                }
            }
        });
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            *lock(&heard) = Instant::now();
            let mut words = line.split(' ');
            if words.next() == Some("made")
                && let (Some(n), Some(ms), Some(there)) = (words.next(), words.next(), words.next())
                && let (Ok(n), Ok(ms)) = (n.parse(), ms.parse())
            {
                made += 1;
                each(n, ms, there == "1");
            }
        }
        over.store(true, Ordering::Relaxed);
    });
    let status = lock(&process).wait();
    let well = status.as_ref().is_ok_and(|s| s.success());
    if well {
        return (these.len(), None);
    }
    let why = if hung.load(Ordering::Relaxed) {
        format!("hung for {} s", LONGEST.as_secs())
    } else {
        status.map_or_else(|e| e.to_string(), |s| format!("{s}"))
    };
    (made, Some(why))
}

/// Child worker entry point (`victory warm --these ...`).
fn make_worker(layout: &CacheLayout, these: &str) -> Result<()> {
    let these: Vec<usize> = these
        .split(',')
        .map(|n| n.parse().context("--these"))
        .collect::<Result<_>>()?;
    let _ = cache::init(&layout.root, false);
    let mut out = std::io::stdout();
    known::make(&layout.pipelines, &these, |n, came| {
        let told = match came {
            None => writeln!(out, "at {n}"),
            Some((ms, there)) => writeln!(out, "made {n} {ms:.2} {}", u8::from(there)),
        };
        if told.and_then(|()| out.flush()).is_err() {
            std::process::exit(1);
        }
    });
    let _ = out.flush();
    std::process::exit(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_has_a_bar_and_the_time_left() {
        let at = |done, secs| progress_line("warming", done, 4000, Duration::from_secs(secs));
        assert_eq!(at(0, 0), "warming [--------------------] 0 / 4000 (0%) ETA --:--");
        assert_eq!(at(1000, 60), "warming [#####---------------] 1000 / 4000 (25%) ETA 03:00");
        assert_eq!(at(1000, 1500), "warming [#####---------------] 1000 / 4000 (25%) ETA 1:15:00");
        assert_eq!(at(4000, 2), "warming [####################] 4000 / 4000 (100%) ETA 00:00");
    }
}
