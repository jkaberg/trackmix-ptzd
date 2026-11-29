//! Digital zoom through Reolink's router socket (plan §2.3, hw doc §6).
//!
//! `device` modules talk over the unix socket `/dev/ROUT`. A client that
//! connects without registering can still send one synchronous message and
//! read its ack (measured 2026-11-29). Registering is avoided: an unknown
//! module id makes the router exit, a taken one drops that module.
//!
//! Frame (little endian): 36-byte header {magic, packet_id, timeout_ms,
//! flag (2 = send, wait for ack), from, to, ack, ret, len}, then the payload
//! {msg_id, pad, u64 chnbit = -1, param_len, params, pad}. The ack carries
//! the same packet_id with ack = 1 and ret = the handler's return value.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use ptzd_core::ZoomDev;

const MAGIC: u32 = 0xA5F3_2C6D;
const FLAG_SEND: u32 = 2;
/// rpc addresses in `device`: PTZ module and encoder module.
const ADDR_PTZ: u32 = 0x6a;
const ADDR_ENC: u32 = 0x6b;
/// MSG_PTZ_COMM_CTRL {channel, speed, cmd, 0, pos}; cmd 0x20 = absolute zoom.
const MSG_PTZ_COMM_CTRL: u32 = 0x1b5c;
const CMD_ZOOM_POS: u32 = 0x20;
/// MSG_PTZ_ZF_INFO_GET {channel} -> {zoom max, min, cur, focus max, min, cur}.
const MSG_PTZ_ZF_INFO_GET: u32 = 0x1b61;
/// MSG_ENC_DIGITAL_ZOOM {level, track_delay_s}.
const MSG_ENC_DIGITAL_ZOOM: u32 = 0x1f57;
/// The router refuses longer payloads (rpc_wire.md).
const MAX_LEN: u32 = 0x4000;

pub struct RouterZoom {
    path: PathBuf,
    channel: u32,
    /// Ack wait for the encoder message (measured 1.75 ms).
    enc_timeout: Duration,
    /// Ack wait for PTZ module messages (measured 70-100 ms).
    ptz_timeout: Duration,
    seq: AtomicU32,
}

impl RouterZoom {
    pub fn new(path: impl Into<PathBuf>, channel: u32) -> Self {
        RouterZoom {
            path: path.into(),
            channel,
            enc_timeout: Duration::from_millis(500),
            ptz_timeout: Duration::from_millis(3000),
            seq: AtomicU32::new(0x5054_0000),
        }
    }

    /// One send and its ack, on a fresh connection. Returns the params.
    fn send(&self, to: u32, msg: u32, params: &[u32], timeout: Duration) -> io::Result<Vec<u32>> {
        let pid = self.seq.fetch_add(1, Ordering::Relaxed);
        let frame = encode(pid, to, msg, params, timeout.as_millis() as u32);
        let mut s = UnixStream::connect(&self.path)?;
        s.set_read_timeout(Some(timeout + Duration::from_millis(200)))?;
        s.set_write_timeout(Some(timeout))?;
        s.write_all(&frame)?;
        let mut h = [0u8; 36];
        s.read_exact(&mut h)?;
        let len = word(&h, 8);
        if len > MAX_LEN {
            return Err(bad(format!("ack length {len}")));
        }
        let mut body = vec![0u8; len as usize];
        s.read_exact(&mut body)?;
        decode_ack(&h, &body, pid, msg)
    }
}

fn bad(s: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, s)
}

fn word(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().unwrap())
}

pub(crate) fn encode(pid: u32, to: u32, msg: u32, params: &[u32], timeout_ms: u32) -> Vec<u8> {
    let mut body = Vec::with_capacity(24 + params.len() * 4);
    body.extend(msg.to_le_bytes());
    body.extend(0u32.to_le_bytes());
    body.extend(u64::MAX.to_le_bytes());
    body.extend(((params.len() * 4) as u32).to_le_bytes());
    for p in params {
        body.extend(p.to_le_bytes());
    }
    body.extend(0u32.to_le_bytes());
    let mut f = Vec::with_capacity(36 + body.len());
    for v in [MAGIC, pid, timeout_ms, FLAG_SEND, 0, to, 0, 0, body.len() as u32] {
        f.extend(v.to_le_bytes());
    }
    f.extend(body);
    f
}

pub(crate) fn decode_ack(h: &[u8; 36], body: &[u8], pid: u32, msg: u32) -> io::Result<Vec<u32>> {
    if word(h, 0) != MAGIC || word(h, 1) != pid || word(h, 6) != 1 {
        return Err(bad(format!("unexpected reply magic {:#x} pid {:#x} ack {}", word(h, 0), word(h, 1), word(h, 6))));
    }
    let ret = word(h, 7) as i32;
    if ret != 0 {
        // -10001 = the router's timeout ack.
        return Err(io::Error::other(format!("message {msg:#x} returned {ret}")));
    }
    if body.len() < 20 {
        return Ok(Vec::new());
    }
    let n = (word(body, 4) as usize).min(body.len() - 20) / 4;
    Ok((0..n).map(|i| word(&body[20..], i)).collect())
}

impl ZoomDev for RouterZoom {
    fn set_enc(&self, level: u32) -> io::Result<()> {
        // track_delay 0: no pause of Reolink's own tracker, which ptzd keeps off.
        self.send(ADDR_ENC, MSG_ENC_DIGITAL_ZOOM, &[level, 0], self.enc_timeout).map(|_| ())
    }

    fn ptz_level(&self) -> io::Result<u32> {
        let p = self.send(ADDR_PTZ, MSG_PTZ_ZF_INFO_GET, &[self.channel], self.ptz_timeout)?;
        match p.get(2) {
            // zoom {max, min, cur}; cur within min..max or the layout is not the expected one.
            Some(&cur) if p[1] <= cur && cur <= p[0] => Ok(cur),
            _ => Err(bad(format!("unexpected zoom info {p:?}"))),
        }
    }

    fn set_ptz(&self, level: u32) -> io::Result<()> {
        // speed 0 = `device`'s default; word 3 unused for absolute zoom.
        self.send(ADDR_PTZ, MSG_PTZ_COMM_CTRL, &[self.channel, 0, CMD_ZOOM_POS, 0, level], self.ptz_timeout)
            .map(|_| ())
    }
}

/// Mock zoom for `--mock` and tests: keeps both levels, logs every call.
#[derive(Default)]
pub struct SimZoom {
    pub state: Mutex<SimZoomState>,
}

#[derive(Default, Debug, Clone)]
pub struct SimZoomState {
    pub enc: u32,
    pub ptz: u32,
    pub calls: Vec<String>,
    pub fail: bool,
}

impl SimZoom {
    pub fn new(level: u32) -> Self {
        SimZoom { state: Mutex::new(SimZoomState { enc: level, ptz: level, ..Default::default() }) }
    }
    pub fn get(&self) -> SimZoomState {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    /// A change made by the Reolink app: both levels move.
    pub fn app_set(&self, level: u32) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.enc = level;
        s.ptz = level;
    }
    pub fn set_fail(&self, f: bool) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).fail = f;
    }
}

impl ZoomDev for SimZoom {
    fn set_enc(&self, level: u32) -> io::Result<()> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.fail {
            return Err(io::Error::other("sim router down"));
        }
        s.enc = level;
        s.calls.push(format!("enc {level}"));
        Ok(())
    }
    fn ptz_level(&self) -> io::Result<u32> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.fail {
            return Err(io::Error::other("sim router down"));
        }
        s.calls.push("get".into());
        Ok(s.ptz)
    }
    fn set_ptz(&self, level: u32) -> io::Result<()> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.fail {
            return Err(io::Error::other("sim router down"));
        }
        s.enc = level;
        s.ptz = level;
        s.calls.push(format!("ptz {level}"));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_layout_matches_capture() {
        // Same bytes as the examples/rpc.rs client that was verified on the camera.
        let f = encode(7, 0x6b, 0x1f57, &[3000, 0], 3000);
        assert_eq!(f.len(), 36 + 32);
        assert_eq!(word(&f, 0), MAGIC);
        assert_eq!(word(&f, 3), 2);
        assert_eq!(word(&f, 5), 0x6b);
        assert_eq!(word(&f, 8), 32);
        assert_eq!(word(&f[36..], 0), 0x1f57);
        assert_eq!(word(&f[36..], 4), 8);
        assert_eq!(word(&f[36..], 5), 3000);
    }

    #[test]
    fn ack_parse() {
        // Ack of ZF_INFO_GET as seen on the camera: 6000 1000 1000 100 1 51.
        let mut h = [0u8; 36];
        let mut b = Vec::new();
        for v in [0x1b61u32, 0, u32::MAX, u32::MAX, 24, 6000, 1000, 2700, 100, 1, 51, 0] {
            b.extend(v.to_le_bytes());
        }
        for (i, v) in [MAGIC, 9, 0, 2, 0x6a, 0, 1, 0, b.len() as u32].iter().enumerate() {
            h[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        assert_eq!(decode_ack(&h, &b, 9, 0x1b61).unwrap(), vec![6000, 1000, 2700, 100, 1, 51]);
        assert!(decode_ack(&h, &b, 8, 0x1b61).is_err());
        h[28..32].copy_from_slice(&(-10001i32).to_le_bytes());
        assert!(decode_ack(&h, &b, 9, 0x1b61).is_err());
    }
}
