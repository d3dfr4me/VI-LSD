//! BCPack offload: the wire format between the game, which sends BCPack
//! requests (`VICTORY_OFFLOAD=<ip>`), and `lsd-offload`, which decodes them
//! on another machine. Both sides use this module, so they cannot drift.
//!
//! One TCP connection, pipelined: the client sends requests back to back,
//! each with an id, and the server answers each as soon as it is decoded,
//! in any order. The server also sends the client its settings (what the
//! dashboard sets), once a second.
//!
//! - Hello, client to server: `MAGIC`, `VERSION` (u32), [`tables_hash`]
//!   (u64). The server answers one byte, [`HELLO_OK`] or [`HELLO_MISMATCH`]
//!   (and closes).
//! - Client to server:
//!   - [`KIND_DECODE`]: id (u64), bc (u8), zlib first (u8), intermediate
//!     size (u32), destination size (u32), source size (u32), the source.
//!     With zlib the source is inflated into `intermediate` bytes, then
//!     unpacked.
//!   - [`KIND_STATS`]: a count (u32), that many u64 in the order of [`STATS`].
//! - Server to client:
//!   - [`KIND_REPLY`]: id (u64), status (u8, [`REPLY_OK`] or
//!     [`REPLY_ERROR`]), microseconds the server held it (u32), length
//!     (u32), the decoded bytes (none on error).
//!   - [`KIND_SETTINGS`]: a count (u32), that many u64 in the order of
//!     [`SETTINGS`].
//!
//! All integers little-endian. Every size is checked against [`MAX_BYTES`]
//! before anything is allocated.

use std::io::{self, Read, Write};

pub const PORT: u16 = 47_800;
pub const MAGIC: [u8; 4] = *b"LSDO";
pub const VERSION: u32 = 2;

pub const HELLO_OK: u8 = 0;
pub const HELLO_MISMATCH: u8 = 1;

pub const KIND_DECODE: u8 = 1;
pub const KIND_STATS: u8 = 2;
pub const KIND_REPLY: u8 = 3;
pub const KIND_SETTINGS: u8 = 4;

pub const REPLY_OK: u8 = 0;
pub const REPLY_ERROR: u8 = 1;

/// The largest source, intermediate or destination accepted (the biggest
/// request seen was 4.2 MB of output).
pub const MAX_BYTES: u32 = 64 << 20;

/// The game's counters, in the order a stats frame carries them. Totals
/// since the game started unless marked "now"; the server takes
/// differences of the totals.
pub const STATS: &[&str] = &[
    "sent",          // requests decoded remotely
    "sent_bytes",    // their source bytes
    "got_bytes",     // their destination bytes
    "remote_us",     // summed round-trip time of those, microseconds
    "local_cap",     // decoded on the PC: over the in-flight cap
    "local_down",    // decoded on the PC: not connected
    "local_off",     // decoded on the PC: offload switched off on the dashboard
    "local_small",   // decoded on the PC: smaller than min_kb
    "local_timeout", // decoded on the PC: no reply by the deadline
    "local_error",   // decoded on the PC: remote error or connection lost
    "late",          // replies that came after their deadline, dropped
    "local_us",      // time the PC spent decoding BCPack, microseconds
    "inflight",      // now: bytes (source + destination) in flight
    "cap",           // now: the in-flight cap in bytes
    "max_rtt_us",    // now: the slowest round trip of the last second
    "connected",     // now: 1 if connected
    "avg_rtt_us",    // now: the average round trip of the last second
];

/// The settings the server sends, with their defaults, in order. The PC
/// uses the defaults until the first settings frame arrives.
pub const SETTINGS: &[(&str, u64)] = &[
    ("enabled", 1),             // 0: the PC decodes everything itself
    ("auto_cap", 1),            // 1: the cap adapts (below); 0: cap_kb fixed
    ("cap_kb", 16384),          // the cap (manual), or where auto starts
    ("min_cap_kb", 4096),       // auto never goes below this
    ("max_cap_kb", 65536),      // nor above this
    ("target_ms", 500),         // auto: grows while the average reply of a second is under this
    ("grow_kb", 1024),          // auto: by this much a second, if the cap was nearly used
    ("shrink_percent", 80),     // auto: on a timeout, a slow second or busy, cap × this / 100
    ("deadline_ms", 1000),      // a reply later than this (plus per MB) is decoded on the PC
    ("deadline_per_mb_ms", 50), //
    ("min_kb", 0),              // smaller requests stay on the PC
    ("verify", 0),              // 1: the PC decodes offloaded requests too and compares
    ("busy_ms", 30),            // server: busy if requests wait longer than this for a decoder
    ("busy", 0),                // set by the server, not a knob: 1 while it is busy
];

/// The index of a setting by name.
pub fn setting(name: &str) -> usize {
    SETTINGS.iter().position(|s| s.0 == name).expect("a known setting")
}

/// The default settings.
pub fn default_settings() -> Vec<u64> {
    SETTINGS.iter().map(|s| s.1).collect()
}

/// A fingerprint of the built-in BCPack tables (FNV-1a), so a server built
/// with other tables refuses the client.
pub fn tables_hash() -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in include_bytes!("bcpack-tables.bin") {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// A decode request's header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decode {
    pub id: u64,
    pub bc: u8,
    pub zlib: bool,
    pub intermediate: u32,
    pub destination: u32,
    pub source: u32,
}

/// A frame from the client, as the server reads it.
#[derive(Debug, PartialEq, Eq)]
pub enum ClientFrame {
    Decode(Decode, Vec<u8>),
    Stats(Vec<u64>),
}

/// A frame from the server, as the client reads it.
#[derive(Debug, PartialEq, Eq)]
pub enum ServerFrame {
    /// `bytes` is `None` if the server could not decode it.
    Reply { id: u64, server_us: u32, bytes: Option<Vec<u8>> },
    Settings(Vec<u64>),
}

fn invalid(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

fn u8_of(r: &mut impl Read) -> io::Result<u8> {
    let mut b = [0; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

fn u32_of(r: &mut impl Read) -> io::Result<u32> {
    let mut b = [0; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn u64_of(r: &mut impl Read) -> io::Result<u64> {
    let mut b = [0; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

fn u64s_of(r: &mut impl Read) -> io::Result<Vec<u64>> {
    let n = u32_of(r)?;
    if n > 256 {
        return Err(invalid("too many values"));
    }
    (0..n).map(|_| u64_of(r)).collect()
}

fn put_u64s(w: &mut impl Write, kind: u8, values: &[u64]) -> io::Result<()> {
    let mut b = Vec::with_capacity(5 + 8 * values.len());
    b.push(kind);
    b.extend_from_slice(&(values.len() as u32).to_le_bytes());
    for v in values {
        b.extend_from_slice(&v.to_le_bytes());
    }
    w.write_all(&b)
}

/// Client: sends the hello and reads the answer.
pub fn hello(s: &mut (impl Read + Write)) -> io::Result<()> {
    let mut b = Vec::with_capacity(16);
    b.extend_from_slice(&MAGIC);
    b.extend_from_slice(&VERSION.to_le_bytes());
    b.extend_from_slice(&tables_hash().to_le_bytes());
    s.write_all(&b)?;
    match u8_of(s)? {
        HELLO_OK => Ok(()),
        _ => Err(invalid("the server has another protocol version or other BCPack tables")),
    }
}

/// Server: reads a hello and answers it; an error if it does not match.
pub fn accept_hello(s: &mut (impl Read + Write)) -> io::Result<()> {
    let mut magic = [0; 4];
    s.read_exact(&mut magic)?;
    if magic != MAGIC {
        return Err(invalid("not an offload client"));
    }
    let (version, hash) = (u32_of(s)?, u64_of(s)?);
    if version != VERSION || hash != tables_hash() {
        s.write_all(&[HELLO_MISMATCH])?;
        return Err(invalid("client has another protocol version or other BCPack tables"));
    }
    s.write_all(&[HELLO_OK])
}

/// Client: sends a decode request.
pub fn send_decode(w: &mut impl Write, d: Decode, source: &[u8]) -> io::Result<()> {
    debug_assert_eq!(d.source as usize, source.len());
    let mut b = [0u8; 23];
    b[0] = KIND_DECODE;
    b[1..9].copy_from_slice(&d.id.to_le_bytes());
    b[9] = d.bc;
    b[10] = u8::from(d.zlib);
    b[11..15].copy_from_slice(&d.intermediate.to_le_bytes());
    b[15..19].copy_from_slice(&d.destination.to_le_bytes());
    b[19..23].copy_from_slice(&d.source.to_le_bytes());
    w.write_all(&b)?;
    w.write_all(source)
}

/// Client: sends the counters (in the order of [`STATS`]).
pub fn send_stats(w: &mut impl Write, values: &[u64]) -> io::Result<()> {
    put_u64s(w, KIND_STATS, values)
}

/// Server: reads the next frame.
pub fn read_client_frame(r: &mut impl Read) -> io::Result<ClientFrame> {
    match u8_of(r)? {
        KIND_DECODE => {
            let id = u64_of(r)?;
            let bc = u8_of(r)?;
            let zlib = u8_of(r)? != 0;
            let (intermediate, destination, source) = (u32_of(r)?, u32_of(r)?, u32_of(r)?);
            if intermediate > MAX_BYTES || destination > MAX_BYTES || source > MAX_BYTES {
                return Err(invalid("request too large"));
            }
            let mut bytes = vec![0; source as usize];
            r.read_exact(&mut bytes)?;
            Ok(ClientFrame::Decode(Decode { id, bc, zlib, intermediate, destination, source }, bytes))
        }
        KIND_STATS => u64s_of(r).map(ClientFrame::Stats),
        _ => Err(invalid("unknown client frame")),
    }
}

/// Server: answers a decode request (`None`: it could not be decoded).
pub fn send_reply(w: &mut impl Write, id: u64, server_us: u32, decoded: Option<&[u8]>) -> io::Result<()> {
    let mut b = [0u8; 18];
    b[0] = KIND_REPLY;
    b[1..9].copy_from_slice(&id.to_le_bytes());
    b[9] = if decoded.is_some() { REPLY_OK } else { REPLY_ERROR };
    b[10..14].copy_from_slice(&server_us.to_le_bytes());
    b[14..18].copy_from_slice(&(decoded.map_or(0, <[u8]>::len) as u32).to_le_bytes());
    w.write_all(&b)?;
    w.write_all(decoded.unwrap_or(&[]))
}

/// Server: sends the settings (in the order of [`SETTINGS`]).
pub fn send_settings(w: &mut impl Write, values: &[u64]) -> io::Result<()> {
    put_u64s(w, KIND_SETTINGS, values)
}

/// Client: reads the next frame.
pub fn read_server_frame(r: &mut impl Read) -> io::Result<ServerFrame> {
    match u8_of(r)? {
        KIND_REPLY => {
            let id = u64_of(r)?;
            let status = u8_of(r)?;
            let server_us = u32_of(r)?;
            let len = u32_of(r)?;
            if len > MAX_BYTES {
                return Err(invalid("reply too large"));
            }
            let mut bytes = vec![0; len as usize];
            r.read_exact(&mut bytes)?;
            let bytes = (status == REPLY_OK).then_some(bytes);
            Ok(ServerFrame::Reply { id, server_us, bytes })
        }
        KIND_SETTINGS => u64s_of(r).map(ServerFrame::Settings),
        _ => Err(invalid("unknown server frame")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_frames_round_trip() {
        let mut wire = Vec::new();
        let d = Decode { id: 42, bc: 7, zlib: true, intermediate: 9, destination: 16, source: 3 };
        send_decode(&mut wire, d, &[1, 2, 3]).unwrap();
        send_stats(&mut wire, &[4, 5]).unwrap();
        let mut r = &wire[..];
        assert_eq!(read_client_frame(&mut r).unwrap(), ClientFrame::Decode(d, vec![1, 2, 3]));
        assert_eq!(read_client_frame(&mut r).unwrap(), ClientFrame::Stats(vec![4, 5]));
        assert!(r.is_empty());
    }

    #[test]
    fn server_frames_round_trip() {
        let mut wire = Vec::new();
        send_reply(&mut wire, 7, 123, Some(&[9; 4])).unwrap();
        send_reply(&mut wire, 8, 5, None).unwrap();
        send_settings(&mut wire, &default_settings()).unwrap();
        let mut r = &wire[..];
        assert_eq!(
            read_server_frame(&mut r).unwrap(),
            ServerFrame::Reply { id: 7, server_us: 123, bytes: Some(vec![9; 4]) }
        );
        assert_eq!(read_server_frame(&mut r).unwrap(), ServerFrame::Reply { id: 8, server_us: 5, bytes: None });
        assert_eq!(read_server_frame(&mut r).unwrap(), ServerFrame::Settings(default_settings()));
        assert!(r.is_empty());
    }

    #[test]
    fn oversized_frames_are_refused_before_allocating() {
        let mut wire = vec![KIND_DECODE];
        wire.extend_from_slice(&1u64.to_le_bytes());
        wire.extend_from_slice(&[1, 0]);
        wire.extend_from_slice(&0u32.to_le_bytes());
        wire.extend_from_slice(&16u32.to_le_bytes());
        wire.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(read_client_frame(&mut &wire[..]).is_err());
        let mut wire = vec![KIND_REPLY];
        wire.extend_from_slice(&1u64.to_le_bytes());
        wire.push(REPLY_OK);
        wire.extend_from_slice(&0u32.to_le_bytes());
        wire.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(read_server_frame(&mut &wire[..]).is_err());
    }
}
