//! One tracing setup for every binary.
//!
//! Filter with `VICTORY_LOG` (falls back to `RUST_LOG`), e.g.
//! `VICTORY_LOG=victory_loader=trace,info`. Debug and trace output exist
//! only in builds with the `diagnostics` feature; a plain release build
//! logs info and above whatever the filter asks for.
//!
//! `VICTORY_LOG_FILE=<path>`: every line is added to that file too, without
//! colours (`victory play` names one for each start).

use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// The most verbose level this build can log.
const CAP: LevelFilter = if cfg!(feature = "diagnostics") {
    LevelFilter::TRACE
} else {
    LevelFilter::INFO
};

/// Lines dropped because the writer thread was behind.
static DROPPED: AtomicU64 = AtomicU64::new(0);
static SENDER: OnceLock<SyncSender<Msg>> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    File,
    Stderr,
}

enum Msg {
    Line(Target, Vec<u8>),
    Flush(SyncSender<()>),
}

/// Hands each event a buffer that is sent to the writer thread on drop.
#[derive(Clone)]
struct ChannelMaker {
    target: Target,
    tx: SyncSender<Msg>,
}

struct ChannelWriter {
    target: Target,
    tx: SyncSender<Msg>,
    buf: Vec<u8>,
}

impl Write for ChannelWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for ChannelWriter {
    fn drop(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        let line = std::mem::take(&mut self.buf);
        match self.tx.try_send(Msg::Line(self.target, line)) {
            Ok(()) => {}
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                DROPPED.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

impl<'a> MakeWriter<'a> for ChannelMaker {
    type Writer = ChannelWriter;
    fn make_writer(&'a self) -> ChannelWriter {
        ChannelWriter {
            target: self.target,
            tx: self.tx.clone(),
            buf: Vec::with_capacity(256),
        }
    }
}

fn writer_thread(rx: Receiver<Msg>, file: Option<std::fs::File>) {
    let mut file = file.map(|f| std::io::BufWriter::with_capacity(256 * 1024, f));
    let mut err = std::io::BufWriter::with_capacity(256 * 1024, std::io::stderr());
    let mut seen_dropped = 0;
    while let Ok(first) = rx.recv() {
        let mut acks = Vec::new();
        let mut next = Some(first);
        while let Some(msg) = next.take().or_else(|| rx.try_recv().ok()) {
            match msg {
                Msg::Line(Target::File, b) => {
                    if let Some(f) = file.as_mut() {
                        let _ = f.write_all(&b);
                    }
                }
                Msg::Line(Target::Stderr, b) => {
                    let _ = err.write_all(&b);
                }
                Msg::Flush(ack) => acks.push(ack),
            }
        }
        let dropped = DROPPED.load(Ordering::Relaxed);
        if dropped != seen_dropped {
            seen_dropped = dropped;
            let note = format!("victory log: {dropped} lines dropped (writer behind)\n");
            let _ = err.write_all(note.as_bytes());
            if let Some(f) = file.as_mut() {
                let _ = f.write_all(note.as_bytes());
            }
        }
        if let Some(f) = file.as_mut() {
            let _ = f.flush();
        }
        let _ = err.flush();
        for ack in acks {
            let _ = ack.try_send(());
        }
    }
}

/// Waits (up to 500 ms) until everything queued so far has been written.
/// Meant for the end of `main` and before a deliberate `process::exit`.
pub fn flush_log() {
    let Some(tx) = SENDER.get() else { return };
    let deadline = Instant::now() + Duration::from_millis(500);
    let (ack_tx, ack_rx) = sync_channel(1);
    let mut msg = Msg::Flush(ack_tx);
    loop {
        match tx.try_send(msg) {
            Ok(()) => break,
            Err(TrySendError::Full(m)) if Instant::now() < deadline => {
                msg = m;
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(_) => return,
        }
    }
    let _ = ack_rx.recv_timeout(deadline.saturating_duration_since(Instant::now()));
}

pub fn init(default_level: &str) {
    let filter = std::env::var("VICTORY_LOG")
        .or_else(|_| std::env::var("RUST_LOG"))
        .ok()
        .and_then(|v| EnvFilter::try_new(v).ok())
        .unwrap_or_else(|| EnvFilter::new(default_level));
    // What the start was made with (`victory_gpu::sysinfo`) is logged
    // whatever the filter asks for.
    let filter = match "victory_sysinfo=info".parse() {
        Ok(always) => filter.add_directive(always),
        Err(_) => filter,
    };
    // (Opened again right after it was made: a virus scanner may hold a new
    // file for a moment, so a refusal is tried again a few times.)
    let open = |path: &std::ffi::OsString| {
        let mut tries = 0;
        loop {
            match std::fs::OpenOptions::new().create(true).append(true).open(path) {
                Ok(file) => return Some(file),
                Err(_) if tries < 20 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(e) => {
                    eprintln!("VICTORY_LOG_FILE: no log file ({e}); this run logs to this window only");
                    return None;
                }
            }
        }
    };
    let file = std::env::var_os("VICTORY_LOG_FILE")
        .filter(|path| !path.is_empty())
        .and_then(|path| open(&path));
    let has_file = file.is_some();
    let (tx, rx) = sync_channel::<Msg>(8192);
    if std::thread::Builder::new()
        .name("victory log writer".into())
        .spawn(move || writer_thread(rx, file))
        .is_err()
    {
        eprintln!("victory log: no writer thread; this run has no log output");
    }
    let _ = SENDER.set(tx.clone());
    let file = has_file.then(|| {
        tracing_subscriber::fmt::layer()
            .with_target(true)
            .with_ansi(false)
            .with_writer(ChannelMaker { target: Target::File, tx: tx.clone() })
    });
    let _ = tracing_subscriber::registry()
        .with(CAP)
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_target(true)
                .with_writer(ChannelMaker { target: Target::Stderr, tx }),
        )
        .with(file)
        .try_init();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writer_sends_one_message_on_drop() {
        let (tx, rx) = sync_channel(4);
        let maker = ChannelMaker { target: Target::File, tx };
        let mut w = maker.make_writer();
        w.write_all(b"hello ").unwrap();
        w.write_all(b"world\n").unwrap();
        assert!(rx.try_recv().is_err());
        drop(w);
        match rx.try_recv() {
            Ok(Msg::Line(Target::File, b)) => assert_eq!(b, b"hello world\n"),
            _ => panic!("expected one line"),
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn full_channel_drops_and_counts() {
        let (tx, _rx) = sync_channel(1);
        let maker = ChannelMaker { target: Target::Stderr, tx };
        let before = DROPPED.load(Ordering::Relaxed);
        for _ in 0..3 {
            let mut w = maker.make_writer();
            w.write_all(b"x").unwrap();
        }
        assert!(DROPPED.load(Ordering::Relaxed) - before >= 2);
    }
}
