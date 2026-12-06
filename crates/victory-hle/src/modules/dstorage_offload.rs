//! BCPack offload (`VICTORY_OFFLOAD=<ip>[:port]`): BCPack requests are
//! decoded by `lsd-offload` on another machine, so the workers here do
//! less. Unset, nothing changes.
//!
//! One connection, pipelined. A worker that starts a BCPack request reads
//! its source, queues it for the sender and takes its next request; it
//! decodes the request itself only if the bytes in flight would pass the
//! cap (or offload is off, the request is small, or there is no
//! connection). The sender writes requests back to back; the receiver
//! takes the replies in any order, writes each destination and finishes
//! its request as a worker would.
//!
//! Every knob comes from the server (its dashboard), live: see
//! [`wire::SETTINGS`]. With `auto_cap` the cap adapts once a second: it
//! grows while it was nearly used and the slowest reply came within
//! `target_ms`, and shrinks on a timeout, a slower reply or a busy server.
//!
//! A request is in the pending table until one path takes it out: the
//! receiver (its reply), the watchdog (its deadline passed) or the end of
//! the connection. Only the path that took it writes its destination; the
//! other two decode it here from the source, read again. A reply for a
//! request no longer pending is late: counted and dropped.

use std::collections::HashMap;
use std::io::{BufReader, BufWriter, Write as _};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use victory_formats::offload::{self as wire, ServerFrame};

use super::*;

/// Counters, in the order of [`wire::STATS`].
mod stat {
    pub const SENT: usize = 0;
    pub const SENT_BYTES: usize = 1;
    pub const GOT_BYTES: usize = 2;
    pub const REMOTE_US: usize = 3;
    pub const LOCAL_CAP: usize = 4;
    pub const LOCAL_DOWN: usize = 5;
    pub const LOCAL_OFF: usize = 6;
    pub const LOCAL_SMALL: usize = 7;
    pub const LOCAL_TIMEOUT: usize = 8;
    pub const LOCAL_ERROR: usize = 9;
    pub const LATE: usize = 10;
    pub const LOCAL_US: usize = 11;
    pub const INFLIGHT: usize = 12;
    pub const CAP: usize = 13;
    pub const MAX_RTT_US: usize = 14;
    pub const CONNECTED: usize = 15;
    pub const AVG_RTT_US: usize = 16;
    pub const COUNT: usize = 17;
}

static STATS: [AtomicU64; stat::COUNT] = [const { AtomicU64::new(0) }; stat::COUNT];

fn add(counter: usize, n: u64) {
    STATS[counter].fetch_add(n, Ordering::Relaxed);
}

struct Offload {
    address: SocketAddr,
    /// The server's settings, in the order of [`wire::SETTINGS`].
    settings: Vec<AtomicU64>,
    state: Mutex<State>,
    next_id: AtomicU64,
    /// Requests to decode here after all.
    local: Mutex<Sender<Job>>,
}

struct State {
    /// To the sender, while connected.
    sender: Option<Sender<(wire::Decode, Vec<u8>)>>,
    pending: HashMap<u64, Pending>,
    /// Bytes (source + destination) reserved or pending, and the cap.
    inflight: u64,
    cap: u64,
    /// This second: the most in flight, requests refused for the cap,
    /// timeouts, the slowest reply and all replies' round trips (µs).
    peak: u64,
    refused: u64,
    timeouts: u64,
    slowest: u64,
    rtt: (u64, u64),
}

struct Pending {
    job: Job,
    bytes: u64,
    sent: Instant,
    deadline: Instant,
}

/// The offload, started on first use; `None` without `VICTORY_OFFLOAD`.
fn offload() -> Option<&'static Offload> {
    static OFFLOAD: OnceLock<Option<Offload>> = OnceLock::new();
    static STARTED: std::sync::Once = std::sync::Once::new();
    static LOCAL: OnceLock<Mutex<Receiver<Job>>> = OnceLock::new();
    let offload = OFFLOAD
        .get_or_init(|| {
            let text = std::env::var("VICTORY_OFFLOAD").ok()?;
            let text = text.trim();
            if text.is_empty() {
                return None;
            }
            let with_port = if text.contains(':') { text.to_string() } else { format!("{text}:{}", wire::PORT) };
            let Some(address) = with_port.to_socket_addrs().ok().and_then(|mut a| a.next()) else {
                tracing::warn!(text, "dstorage: VICTORY_OFFLOAD is not an address; offload off");
                return None;
            };
            let (local, queue) = mpsc::channel();
            let _ = LOCAL.set(Mutex::new(queue));
            let settings: Vec<AtomicU64> = wire::default_settings().into_iter().map(AtomicU64::new).collect();
            let cap = settings[wire::setting("cap_kb")].load(Ordering::Relaxed) << 10;
            Some(Offload {
                address,
                settings,
                state: Mutex::new(State {
                    sender: None,
                    pending: HashMap::new(),
                    inflight: 0,
                    cap,
                    peak: 0,
                    refused: 0,
                    timeouts: 0,
                    slowest: 0,
                    rtt: (0, 0),
                }),
                next_id: AtomicU64::new(1),
                local: Mutex::new(local),
            })
        })
        .as_ref()?;
    STARTED.call_once(|| {
        let spawn = |name: &str, f: Box<dyn FnOnce() + Send>| {
            let _ = std::thread::Builder::new().name(name.to_string()).spawn(f);
        };
        spawn("dstorage offload", Box::new(move || connection(offload)));
        spawn("dstorage offload watchdog", Box::new(move || watchdog(offload)));
        for i in 0..2 {
            spawn(
                &format!("dstorage offload local {i}"),
                Box::new(|| {
                    set_worker_priority();
                    let (Some(scheduler), Some(queue)) = (scheduler(), LOCAL.get()) else {
                        return;
                    };
                    loop {
                        let job = queue.lock().unwrap_or_else(|e| e.into_inner()).recv();
                        let Ok(job) = job else {
                            return;
                        };
                        let started = Instant::now();
                        drop(run(scheduler, job, execute));
                        add(stat::LOCAL_US, started.elapsed().as_micros() as u64);
                    }
                }),
            );
        }
        tracing::info!(address = %offload.address, "dstorage: BCPack offload on (VICTORY_OFFLOAD); its settings come from lsd-offload's page");
    });
    Some(offload)
}

impl Offload {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn get(&self, name: &str) -> u64 {
        self.settings[wire::setting(name)].load(Ordering::Relaxed)
    }

    /// Decodes `job` here, off the network threads.
    fn decode_here(&self, job: Job) {
        let _ = self.local.lock().unwrap_or_else(|e| e.into_inner()).send(job);
    }
}

/// Gives the calling thread the network threads' priority
/// (`VICTORY_OFFLOAD_PRIORITY`, -2 to 2 or 15: time critical; default 1,
/// above normal). The threads that decode here after all run at the
/// workers' priority.
fn set_network_priority() {
    let priority = std::env::var("VICTORY_OFFLOAD_PRIORITY")
        .ok()
        .and_then(|v| v.trim().parse::<i32>().ok())
        .map_or(1, |p| if p == 15 { 15 } else { p.clamp(-2, 2) });
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority};
        // SAFETY: this thread's own priority.
        unsafe { SetThreadPriority(GetCurrentThread(), priority) };
    }
}

/// Takes `job` if it is BCPack and goes to the server; gives it back to be
/// decoded here otherwise.
pub(super) fn hand_over(job: Job) -> Option<Job> {
    if job.request.options & BCPACK == 0 {
        return Some(job);
    }
    let Some(offload) = offload() else {
        return Some(job);
    };
    if offload.get("enabled") == 0 {
        add(stat::LOCAL_OFF, 1);
        return Some(job);
    }
    let request = &job.request;
    if u64::from(request.destination_size) < offload.get("min_kb") << 10 {
        add(stat::LOCAL_SMALL, 1);
        return Some(job);
    }
    let bytes = u64::from(request.source_size) + u64::from(request.destination_size);
    {
        let mut state = offload.lock();
        if state.sender.is_none() {
            add(stat::LOCAL_DOWN, 1);
            return Some(job);
        }
        if state.inflight + bytes > state.cap {
            state.refused += 1;
            add(stat::LOCAL_CAP, 1);
            return Some(job);
        }
        state.inflight += bytes;
        state.peak = state.peak.max(state.inflight);
    }
    // Owned even for memory sources: the sender may still hold it after
    // the request was finished another way.
    let source = read_source(request).map(Cow::into_owned);
    let mut state = offload.lock();
    let (Ok(source), Some(sender)) = (source, state.sender.clone()) else {
        state.inflight = state.inflight.saturating_sub(bytes);
        add(stat::LOCAL_DOWN, 1);
        return Some(job);
    };
    let id = offload.next_id.fetch_add(1, Ordering::Relaxed);
    let header = wire::Decode {
        id,
        bc: ((request.options & BCPACK) >> 1) as u8,
        zlib: request.options & ZLIB != 0,
        intermediate: request.intermediate_size,
        destination: request.destination_size,
        source: source.len() as u32,
    };
    let now = Instant::now();
    let deadline = Duration::from_millis(offload.get("deadline_ms") + offload.get("deadline_per_mb_ms") * bytes / 1_000_000);
    if sender.send((header, source)).is_err() {
        state.inflight = state.inflight.saturating_sub(bytes);
        add(stat::LOCAL_DOWN, 1);
        return Some(job);
    }
    state.pending.insert(id, Pending { job, bytes, sent: now, deadline: now + deadline });
    None
}

/// A worker decoded a BCPack request itself, from `started`.
pub(super) fn count_local(started: Instant) {
    if offload().is_some() {
        add(stat::LOCAL_US, started.elapsed().as_micros() as u64);
    }
}

/// Connects, says hello, runs the connection until it breaks, again and
/// again.
fn connection(offload: &'static Offload) {
    set_network_priority();
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut backoff = Duration::from_secs(1);
    let mut announced = false;
    loop {
        let stream = match connect(offload) {
            Ok(stream) => stream,
            Err(true) => return,
            Err(false) => {
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(5));
                continue;
            }
        };
        backoff = Duration::from_secs(1);
        if !announced {
            tracing::info!(address = %offload.address, "dstorage: offload connected");
            announced = true;
        }
        let (sender, outgoing) = mpsc::channel();
        offload.lock().sender = Some(sender);
        STATS[stat::CONNECTED].store(1, Ordering::Relaxed);
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let reader = stream.try_clone();
            scope.spawn(|| {
                set_network_priority();
                if let Ok(reader) = reader {
                    let error = receive(offload, scheduler, reader);
                    tracing::debug!(?error, "dstorage: offload receiver ended");
                }
                done.store(true, Ordering::Relaxed);
                let _ = stream.shutdown(std::net::Shutdown::Both);
            });
            let error = send(offload, &stream, &outgoing, &done);
            tracing::debug!(?error, "dstorage: offload sender ended");
            let _ = stream.shutdown(std::net::Shutdown::Both);
        });
        STATS[stat::CONNECTED].store(0, Ordering::Relaxed);
        // Everything still pending is decoded here.
        let lost: Vec<Pending> = {
            let mut state = offload.lock();
            state.sender = None;
            let lost: Vec<Pending> = state.pending.drain().map(|(_, p)| p).collect();
            for p in &lost {
                state.inflight = state.inflight.saturating_sub(p.bytes);
            }
            lost
        };
        if !lost.is_empty() {
            tracing::info!(requests = lost.len(), "dstorage: offload connection lost; its requests decode here");
        }
        add(stat::LOCAL_ERROR, lost.len() as u64);
        for p in lost {
            offload.decode_here(p.job);
        }
        std::thread::sleep(backoff);
    }
}

/// Connects and says hello. `Err(true)`: the server is incompatible.
fn connect(offload: &Offload) -> Result<TcpStream, bool> {
    let mut stream = TcpStream::connect_timeout(&offload.address, Duration::from_millis(500)).map_err(|_| false)?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    match wire::hello(&mut stream) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            tracing::warn!(address = %offload.address, error = %e, "dstorage: offload server refused; offload off");
            return Err(true);
        }
        Err(_) => return Err(false),
    }
    let _ = stream.set_read_timeout(None);
    Ok(stream)
}

/// The sender: requests back to back, flushed when none are waiting, and
/// the counters once a second.
fn send(
    offload: &Offload,
    stream: &TcpStream,
    outgoing: &Receiver<(wire::Decode, Vec<u8>)>,
    done: &AtomicBool,
) -> std::io::Result<()> {
    let mut out = BufWriter::with_capacity(1 << 20, stream);
    let mut stats_at = Instant::now();
    while !done.load(Ordering::Relaxed) {
        // One that timed out while it waited is not sent. (It is pending
        // before the sender can see it: `hand_over` queues and inserts it
        // under one lock.)
        let mut put = |(header, source): (wire::Decode, Vec<u8>)| {
            if offload.lock().pending.contains_key(&header.id) {
                wire::send_decode(&mut out, header, &source)?;
            }
            std::io::Result::Ok(())
        };
        match outgoing.recv_timeout(Duration::from_millis(100)) {
            Ok(first) => {
                put(first)?;
                while let Ok(next) = outgoing.try_recv() {
                    put(next)?;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
        if stats_at.elapsed() >= Duration::from_secs(1) {
            stats_at = Instant::now();
            let values: Vec<u64> = STATS.iter().map(|s| s.load(Ordering::Relaxed)).collect();
            wire::send_stats(&mut out, &values)?;
        }
        out.flush()?;
    }
    Ok(())
}

/// The receiver: replies in any order, and settings.
fn receive(offload: &Offload, scheduler: &'static Scheduler, stream: TcpStream) -> std::io::Result<()> {
    let mut input = BufReader::with_capacity(1 << 20, stream);
    loop {
        let (id, bytes) = match wire::read_server_frame(&mut input)? {
            ServerFrame::Settings(values) => {
                for (setting, value) in offload.settings.iter().zip(values) {
                    setting.store(value, Ordering::Relaxed);
                }
                continue;
            }
            ServerFrame::Reply { id, bytes, .. } => (id, bytes),
        };
        let pending = {
            let mut state = offload.lock();
            let pending = state.pending.remove(&id);
            if let Some(p) = &pending {
                state.inflight = state.inflight.saturating_sub(p.bytes);
                let rtt = p.sent.elapsed().as_micros() as u64;
                state.slowest = state.slowest.max(rtt);
                state.rtt.0 += rtt;
                state.rtt.1 += 1;
            }
            pending
        };
        let Some(pending) = pending else {
            add(stat::LATE, 1);
            continue;
        };
        let Some(bytes) = bytes else {
            add(stat::LOCAL_ERROR, 1);
            offload.decode_here(pending.job);
            continue;
        };
        add(stat::SENT, 1);
        add(stat::SENT_BYTES, u64::from(pending.job.request.source_size));
        add(stat::GOT_BYTES, bytes.len() as u64);
        add(stat::REMOTE_US, pending.sent.elapsed().as_micros() as u64);
        if offload.get("verify") != 0 {
            verify(&pending.job.request, &bytes);
        }
        // A reply of the wrong size, or pages that cannot be written this
        // way: decoded here instead.
        drop(run(scheduler, pending.job, |request| {
            write_decoded(request, &bytes).or_else(|_| {
                add(stat::LOCAL_ERROR, 1);
                execute(request)
            })
        }));
    }
}

/// Every 10 ms: requests past their deadline decode here. Every second:
/// the cap adapts (with `auto_cap`) and the per-second numbers move on.
fn watchdog(offload: &'static Offload) {
    set_network_priority();
    let mut second = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(10));
        let now = Instant::now();
        let late: Vec<Pending> = {
            let mut state = offload.lock();
            let ids: Vec<u64> = state.pending.iter().filter(|(_, p)| p.deadline <= now).map(|(&id, _)| id).collect();
            let late: Vec<Pending> = ids.iter().filter_map(|id| state.pending.remove(id)).collect();
            for p in &late {
                state.inflight = state.inflight.saturating_sub(p.bytes);
            }
            state.timeouts += late.len() as u64;
            late
        };
        add(stat::LOCAL_TIMEOUT, late.len() as u64);
        for p in late {
            offload.decode_here(p.job);
        }
        if second.elapsed() < Duration::from_secs(1) {
            continue;
        }
        second = Instant::now();
        let mut state = offload.lock();
        let kb = |name| offload.get(name) << 10;
        state.cap = if offload.get("auto_cap") == 0 {
            kb("cap_kb")
        } else {
            let slow = state.rtt.1 > 0 && state.rtt.0 / state.rtt.1 > offload.get("target_ms") * 1000;
            let busy = offload.get("busy") != 0;
            if state.timeouts > 0 || slow || busy {
                state.cap * offload.get("shrink_percent").min(100) / 100
            } else if state.refused > 0 || state.peak * 10 >= state.cap * 8 {
                state.cap + kb("grow_kb")
            } else {
                state.cap
            }
            .clamp(kb("min_cap_kb"), kb("max_cap_kb").max(kb("min_cap_kb")))
        };
        STATS[stat::INFLIGHT].store(state.inflight, Ordering::Relaxed);
        STATS[stat::CAP].store(state.cap, Ordering::Relaxed);
        STATS[stat::MAX_RTT_US].store(state.slowest, Ordering::Relaxed);
        STATS[stat::AVG_RTT_US].store(state.rtt.0.checked_div(state.rtt.1).unwrap_or(0), Ordering::Relaxed);
        state.rtt = (0, 0);
        state.peak = state.inflight;
        state.refused = 0;
        state.timeouts = 0;
        state.slowest = 0;
    }
}

/// Decodes here too and compares (setting `verify`). The source is read
/// again: the request has not completed, so it is still there.
fn verify(request: &Request, decoded: &[u8]) {
    let Ok(tables) = bcpack_tables() else {
        return;
    };
    let Ok(source) = read_source(request) else {
        return;
    };
    let bc = ((request.options & BCPACK) >> 1) as u8;
    let packed;
    let source = if request.options & ZLIB != 0 {
        let mut buffer = vec![0; request.intermediate_size as usize];
        let Ok(n) = inflate(&source, &mut buffer) else {
            tracing::warn!("dstorage: offload verify: zlib failed here");
            return;
        };
        buffer.truncate(n);
        packed = buffer;
        &packed[..]
    } else {
        &source[..]
    };
    let mut here = vec![0; decoded.len()];
    match bcpack::decode(bc, source, &mut here, tables) {
        Ok(()) if here == decoded => {}
        result => tracing::warn!(
            ok_here = result.is_ok(),
            bytes = decoded.len(),
            "dstorage: offload verify: the server's bytes differ from ours"
        ),
    }
}

/// The counters now, by name, starting the offload (for the replay test).
#[cfg(test)]
pub(super) fn stats() -> Vec<(&'static str, u64)> {
    let _ = offload();
    wire::STATS.iter().zip(&STATS).map(|(&n, v)| (n, v.load(Ordering::Relaxed))).collect()
}
