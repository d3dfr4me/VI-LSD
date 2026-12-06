//! Decodes BCPack requests from the game and serves a small dashboard.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::{BufReader, BufWriter, Read, Write};
use std::net::{IpAddr, Shutdown, TcpListener, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use libdeflater::Decompressor;
use victory_formats::bcpack::{self, Tables};
use victory_formats::offload::{self, ClientFrame, SETTINGS, STATS};

const HISTORY: usize = 300;
const INDEX: &str = include_str!("index.html");
/// STATS entries that are values "now" rather than totals.
const NOW: [&str; 5] = ["inflight", "cap", "max_rtt_us", "connected", "avg_rtt_us"];

#[derive(Default)]
struct Counters {
    conns: AtomicU64,
    requests: AtomicU64,
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
    errors: AtomicU64,
    decode_us: AtomicU64,
}

struct Sample {
    requests: u64,
    mb_in: f64,
    mb_out: f64,
    p50: f64,
    p99: f64,
    w50: f64,
    w99: f64,
    queue: u64,
    busy: u64,
    conns: u64,
    game: Vec<u64>,
    settings: Vec<u64>,
}

struct Shared {
    counters: Counters,
    times: Mutex<Vec<u32>>,
    waits: Mutex<Vec<u32>>,
    game: Mutex<Vec<u64>>,
    history: Mutex<VecDeque<Sample>>,
    band: Mutex<String>,
    settings: Mutex<Vec<u64>>,
    settings_version: AtomicU64,
    settings_path: Mutex<String>,
    busy: AtomicU64,
    queued: AtomicU64,
    threads: AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn shared() -> &'static Shared {
    static S: OnceLock<Shared> = OnceLock::new();
    S.get_or_init(|| Shared {
        counters: Counters::default(),
        times: Mutex::new(Vec::new()),
        waits: Mutex::new(Vec::new()),
        game: Mutex::new(Vec::new()),
        history: Mutex::new(VecDeque::new()),
        band: Mutex::new("unknown".into()),
        settings: Mutex::new(offload::default_settings()),
        settings_version: AtomicU64::new(0),
        settings_path: Mutex::new(String::new()),
        busy: AtomicU64::new(0),
        queued: AtomicU64::new(0),
        threads: AtomicU64::new(1),
    })
}

fn load_settings(path: &str) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    let mut v = lock(&shared().settings);
    for line in text.lines() {
        if let Some((n, val)) = line.split_once('=')
            && let Some(i) = SETTINGS.iter().position(|s| s.0 == n.trim())
            && let Ok(val) = val.trim().parse()
        {
            v[i] = val;
        }
    }
}

fn save_settings() {
    let s = shared();
    let path = lock(&s.settings_path).clone();
    let mut text = String::new();
    for (i, v) in lock(&s.settings).iter().enumerate() {
        let _ = writeln!(text, "{}={v}", SETTINGS[i].0);
    }
    if let Err(e) = std::fs::write(&path, text) {
        eprintln!("cannot save {path}: {e}");
    }
}

fn current_settings() -> Vec<u64> {
    let s = shared();
    let mut v = lock(&s.settings).clone();
    v[offload::setting("busy")] = s.busy.load(Relaxed);
    v
}

struct Config {
    port: u16,
    http: String,
    allow: Option<IpAddr>,
    csv: String,
    threads: usize,
    settings: String,
}

fn parse_args() -> Result<Config, String> {
    let mut c = Config {
        port: offload::PORT,
        http: "127.0.0.1:8080".into(),
        allow: None,
        csv: "lsd-offload.csv".into(),
        threads: thread::available_parallelism().map_or(2, usize::from),
        settings: "lsd-offload-settings.txt".into(),
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = || args.next().ok_or(format!("{a} needs a value"));
        match a.as_str() {
            "--port" => c.port = value()?.parse().map_err(|_| "bad --port")?,
            "--http" => c.http = value()?,
            "--allow" => c.allow = Some(value()?.parse().map_err(|_| "bad --allow")?),
            "--csv" => c.csv = value()?,
            "--threads" => c.threads = value()?.parse().map_err(|_| "bad --threads")?,
            "--settings" => c.settings = value()?,
            _ => return Err(format!("unknown argument {a}")),
        }
    }
    c.threads = c.threads.max(1);
    Ok(c)
}

type Reply = (u64, u32, Option<Vec<u8>>);

struct Job {
    d: offload::Decode,
    src: Vec<u8>,
    received: Instant,
    reply: Sender<Reply>,
}

fn main() {
    let config = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "{e}\nusage: lsd-offload [--port N] [--http ADDR] [--allow IP] [--csv PATH] [--threads N] [--settings PATH]"
            );
            std::process::exit(2);
        }
    };
    let tables: &'static Tables = match Tables::builtin() {
        Ok(t) => Box::leak(Box::new(t)),
        Err(e) => {
            eprintln!("cannot load BCPack tables: {e}");
            std::process::exit(1);
        }
    };
    let decoders = TcpListener::bind(("0.0.0.0", config.port)).unwrap_or_else(|e| {
        eprintln!("cannot listen on port {}: {e}", config.port);
        std::process::exit(1);
    });
    let web = TcpListener::bind(&config.http).unwrap_or_else(|e| {
        eprintln!("cannot listen on {}: {e}", config.http);
        std::process::exit(1);
    });
    eprintln!(
        "decoding on port {} with {} threads, dashboard on http://{}",
        config.port, config.threads, config.http
    );

    let s = shared();
    s.threads.store(config.threads as u64, Relaxed);
    *lock(&s.settings_path) = config.settings.clone();
    load_settings(&config.settings);

    let (jobs, rx) = mpsc::channel::<Job>();
    let rx = Arc::new(Mutex::new(rx));
    for _ in 0..config.threads {
        let rx = Arc::clone(&rx);
        thread::spawn(move || worker(&rx, tables));
    }

    let csv = config.csv.clone();
    thread::spawn(move || sampler(&csv));
    thread::spawn(band_watcher);
    thread::spawn(move || {
        for s in web.incoming().flatten() {
            thread::spawn(move || {
                let _ = http(s);
            });
        }
    });

    for s in decoders.incoming().flatten() {
        let peer = s.peer_addr().map_or_else(|_| "?".into(), |a| a.to_string());
        if let (Some(allow), Ok(a)) = (config.allow, s.peer_addr())
            && a.ip() != allow
        {
            eprintln!("refused {peer}");
            continue;
        }
        let jobs = jobs.clone();
        thread::spawn(move || {
            let c = &shared().counters;
            c.conns.fetch_add(1, Relaxed);
            eprintln!("connected {peer}");
            let result = serve(s, jobs);
            if c.conns.fetch_sub(1, Relaxed) == 1 {
                // No game left: its last counters are not "now" any more.
                lock(&shared().game).clear();
            }
            match result {
                Ok(()) => eprintln!("closed {peer}"),
                Err(e) => eprintln!("closed {peer}: {e}"),
            }
        });
    }
}

/// The reader of one connection; a writer thread sends the replies.
fn serve(mut stream: TcpStream, jobs: Sender<Job>) -> std::io::Result<()> {
    // The game sends its counters every second, so a silent connection is dead
    // (its PC slept or dropped off the network without closing it).
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    offload::accept_hello(&mut stream)?;
    stream.set_nodelay(true)?;
    let (reply, replies) = mpsc::channel::<Reply>();
    let write_half = stream.try_clone()?;
    thread::spawn(move || {
        let _ = write_loop(write_half, &replies);
    });
    let mut reader = BufReader::with_capacity(1 << 20, stream.try_clone()?);
    let s = shared();
    let result = loop {
        match offload::read_client_frame(&mut reader) {
            Ok(ClientFrame::Stats(v)) => *lock(&s.game) = v,
            Ok(ClientFrame::Decode(d, src)) => {
                s.queued.fetch_add(1, Relaxed);
                let job = Job { d, src, received: Instant::now(), reply: reply.clone() };
                if jobs.send(job).is_err() {
                    break Ok(());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break Ok(()),
            Err(e) => break Err(e),
        }
    };
    drop(reply);
    let _ = stream.shutdown(Shutdown::Both);
    result
}

fn write_loop(stream: TcpStream, replies: &Receiver<Reply>) -> std::io::Result<()> {
    let s = shared();
    let mut w = BufWriter::with_capacity(1 << 20, stream);
    let mut version = u64::MAX;
    let mut last = Instant::now();
    let mut first = true;
    loop {
        let mut gone = false;
        match replies.recv_timeout(Duration::from_millis(100)) {
            Ok(r) => {
                offload::send_reply(&mut w, r.0, r.1, r.2.as_deref())?;
                loop {
                    match replies.try_recv() {
                        Ok(r) => offload::send_reply(&mut w, r.0, r.1, r.2.as_deref())?,
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            gone = true;
                            break;
                        }
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => gone = true,
        }
        let v = s.settings_version.load(Relaxed);
        if first || v != version || last.elapsed() >= Duration::from_secs(1) {
            first = false;
            version = v;
            last = Instant::now();
            offload::send_settings(&mut w, &current_settings())?;
        }
        w.flush()?;
        if gone {
            return Ok(());
        }
    }
}

fn worker(rx: &Mutex<Receiver<Job>>, tables: &Tables) {
    let mut inflater = Decompressor::new();
    let s = shared();
    loop {
        let Ok(job) = lock(rx).recv() else { return };
        s.queued.fetch_sub(1, Relaxed);
        let start = Instant::now();
        let wait = micros(start.duration_since(job.received));
        let out = decode(&mut inflater, &job.d, &job.src, tables);
        let us = micros(start.elapsed());
        let c = &s.counters;
        c.requests.fetch_add(1, Relaxed);
        c.bytes_in.fetch_add(job.src.len() as u64, Relaxed);
        c.decode_us.fetch_add(u64::from(us), Relaxed);
        lock(&s.times).push(us);
        lock(&s.waits).push(wait);
        match &out {
            Some(o) => c.bytes_out.fetch_add(o.len() as u64, Relaxed),
            None => c.errors.fetch_add(1, Relaxed),
        };
        let _ = job.reply.send((job.d.id, micros(job.received.elapsed()), out));
    }
}

fn micros(d: Duration) -> u32 {
    d.as_micros().min(u128::from(u32::MAX)) as u32
}

fn decode(inflater: &mut Decompressor, d: &offload::Decode, src: &[u8], tables: &Tables) -> Option<Vec<u8>> {
    let inflated;
    let packed: &[u8] = if d.zlib {
        let mut buf = vec![0; d.intermediate as usize];
        let n = inflater.zlib_decompress(src, &mut buf).ok()?;
        buf.truncate(n);
        inflated = buf;
        &inflated
    } else {
        src
    };
    let mut out = vec![0; d.destination as usize];
    bcpack::decode(d.bc, packed, &mut out, tables).ok()?;
    Some(out)
}

fn percentile(sorted: &[u32], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let i = ((sorted.len() - 1) as f64 * p).round() as usize;
    f64::from(sorted[i]) / 1000.0
}

fn sampler(csv_path: &str) {
    let s = shared();
    let mut csv: Option<std::fs::File> = None;
    let mut prev = [0u64; 3];
    let mut prev_game: Vec<u64> = Vec::new();
    loop {
        thread::sleep(Duration::from_secs(1));
        let c = &s.counters;
        let now = [c.requests.load(Relaxed), c.bytes_in.load(Relaxed), c.bytes_out.load(Relaxed)];
        let mut times = std::mem::take(&mut *lock(&s.times));
        times.sort_unstable();
        let mut waits = std::mem::take(&mut *lock(&s.waits));
        waits.sort_unstable();
        let game = lock(&s.game).clone();
        let conns = c.conns.load(Relaxed);
        let queue = s.queued.load(Relaxed);
        let settings = lock(&s.settings).clone();
        let busy_ms = settings[offload::setting("busy_ms")] as f64;
        let busy = u64::from(percentile(&waits, 0.9) > busy_ms || queue > 2 * s.threads.load(Relaxed));
        s.busy.store(busy, Relaxed);
        let deltas: Vec<u64> = STATS
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let v = game.get(i).copied().unwrap_or(0);
                if NOW.contains(name) {
                    v
                } else {
                    v.saturating_sub(prev_game.get(i).copied().unwrap_or(v))
                }
            })
            .collect();
        prev_game = game;
        let sample = Sample {
            requests: now[0] - prev[0],
            mb_in: (now[1] - prev[1]) as f64 / 1e6,
            mb_out: (now[2] - prev[2]) as f64 / 1e6,
            p50: percentile(&times, 0.5),
            p99: percentile(&times, 0.99),
            w50: percentile(&waits, 0.5),
            w99: percentile(&waits, 0.99),
            queue,
            busy,
            conns,
            game: deltas,
            settings: current_settings(),
        };
        prev = now;

        let unix = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let mut row = format!(
            "{unix},{},{},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{},{},{}",
            lock(&s.band),
            sample.requests,
            sample.mb_in,
            sample.mb_out,
            sample.p50,
            sample.p99,
            sample.w50,
            sample.w99,
            sample.queue,
            sample.busy,
            sample.conns
        );
        for v in sample.game.iter().chain(&sample.settings) {
            let _ = write!(row, ",{v}");
        }
        if csv.is_none() {
            let fresh = std::fs::metadata(csv_path).map_or(true, |m| m.len() == 0);
            match std::fs::OpenOptions::new().create(true).append(true).open(csv_path) {
                Ok(mut f) => {
                    if fresh {
                        let mut head = String::from(
                            "unix,band,req,mb_in,mb_out,decode_p50_ms,decode_p99_ms,wait_p50_ms,wait_p99_ms,queue,busy,conns",
                        );
                        for n in STATS {
                            let _ = write!(head, ",game_{n}");
                        }
                        for (n, _) in SETTINGS {
                            let _ = write!(head, ",set_{n}");
                        }
                        let _ = writeln!(f, "{head}");
                    }
                    csv = Some(f);
                }
                Err(e) => eprintln!("cannot open {csv_path}: {e}"),
            }
        }
        if let Some(f) = &mut csv
            && writeln!(f, "{row}").is_err()
        {
            csv = None;
        }

        let mut h = lock(&s.history);
        if h.len() == HISTORY {
            h.pop_front();
        }
        h.push_back(sample);
    }
}

fn band_watcher() {
    loop {
        *lock(&shared().band) = detect_band();
        thread::sleep(Duration::from_secs(5));
    }
}

fn detect_band() -> String {
    let Ok(out) = Command::new("iw").arg("dev").output() else {
        return "unknown".into();
    };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let line = line.trim();
        if line.starts_with("channel")
            && let Some(mhz) = line.split('(').nth(1).and_then(|r| r.split_whitespace().next())
            && let Ok(f) = mhz.parse::<u32>()
        {
            return if f >= 4900 {
                "5 GHz"
            } else if f < 3000 {
                "2.4 GHz"
            } else {
                "unknown"
            }
            .into();
        }
    }
    "unknown".into()
}

fn json_list(names: impl Iterator<Item = String>) -> String {
    names.collect::<Vec<_>>().join(",")
}

fn stats_json() -> String {
    let s = shared();
    let mut j = format!(
        "{{\"band\":\"{}\",\"conns\":{},\"requests\":{},\"errors\":{},\"threads\":{},\"busy\":{},\"names\":[{}],\"settings\":{{{}}},\"history\":[",
        lock(&s.band),
        s.counters.conns.load(Relaxed),
        s.counters.requests.load(Relaxed),
        s.counters.errors.load(Relaxed),
        s.threads.load(Relaxed),
        s.busy.load(Relaxed),
        json_list(STATS.iter().map(|n| format!("\"{n}\""))),
        json_list(SETTINGS.iter().zip(current_settings()).map(|(n, v)| format!("\"{}\":{v}", n.0))),
    );
    for (i, e) in lock(&s.history).iter().enumerate() {
        let _ = write!(
            j,
            "{}{{\"r\":{},\"i\":{:.3},\"o\":{:.3},\"a\":{:.3},\"b\":{:.3},\"wa\":{:.3},\"wb\":{:.3},\"q\":{},\"u\":{},\"c\":{},\"g\":[{}]}}",
            if i > 0 { "," } else { "" },
            e.requests,
            e.mb_in,
            e.mb_out,
            e.p50,
            e.p99,
            e.w50,
            e.w99,
            e.queue,
            e.busy,
            e.conns,
            json_list(e.game.iter().map(u64::to_string))
        );
    }
    j.push_str("]}");
    j
}

fn apply_settings(body: &str) {
    let s = shared();
    {
        let mut v = lock(&s.settings);
        for pair in body.split('&') {
            if let Some((n, val)) = pair.split_once('=')
                && n != "busy"
                && let Some(i) = SETTINGS.iter().position(|s| s.0 == n)
                && let Ok(val) = val.trim().parse()
            {
                v[i] = val;
            }
        }
    }
    save_settings();
    s.settings_version.fetch_add(1, Relaxed);
}

/// Reads one request: the method, the path and the body.
fn read_request(s: &mut TcpStream) -> std::io::Result<(String, String, String)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    let head_end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
        let n = s.read(&mut chunk)?;
        if n == 0 || buf.len() > 16384 {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let length = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0)
        .min(16384);
    while buf.len() < head_end + length {
        let n = s.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let mut parts = head.split_whitespace();
    let (method, path) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string());
    let body = String::from_utf8_lossy(&buf[head_end..]).into_owned();
    Ok((method, path, body))
}

fn http(mut s: TcpStream) -> std::io::Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    let (method, path, body) = read_request(&mut s)?;
    let (status, kind, body) = match (method.as_str(), path.as_str()) {
        ("GET", "/") => ("200 OK", "text/html", INDEX.to_string()),
        ("GET", "/stats") => ("200 OK", "application/json", stats_json()),
        ("POST", "/settings") => {
            apply_settings(&body);
            ("200 OK", "text/plain", "ok".into())
        }
        ("POST", "/reset") => {
            lock(&shared().history).clear();
            ("200 OK", "text/plain", "ok".into())
        }
        _ => ("404 Not Found", "text/plain", "not found".into()),
    };
    write!(
        s,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}
