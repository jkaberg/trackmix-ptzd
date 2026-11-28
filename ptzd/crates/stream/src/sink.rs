//! HTTP pull of ring frames, one reader thread per ring.
use crate::ring::Frame;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};

/// Frames queued per HTTP client before it counts as stalled: about 2.5 s of
/// video plus the audio records between the frames.
const CLIENT_QUEUE: usize = 100;

struct Client {
    tx: SyncSender<Arc<Frame>>,
    started: bool,
    alive: Arc<AtomicBool>,
}

/// Held by a client's thread; dropping it frees the slot at once, also
/// before the client's first I-frame.
pub struct Member {
    pub rx: Receiver<Arc<Frame>>,
    alive: Arc<AtomicBool>,
}

impl Drop for Member {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Relaxed);
    }
}

/// Fan-out to the HTTP clients. A client starts at an I-frame; one whose
/// queue is full is dropped, so the reader never waits on a socket.
#[derive(Default)]
pub struct Hub(Mutex<Vec<Client>>);

impl Hub {
    /// Joins unless `max` clients are in already (checked under the same lock).
    pub fn join(&self, max: usize) -> Option<Member> {
        let mut v = self.0.lock().ok()?;
        v.retain(|c| c.alive.load(Ordering::Relaxed));
        if v.len() >= max {
            return None;
        }
        let (tx, rx) = sync_channel(CLIENT_QUEUE);
        let alive = Arc::new(AtomicBool::new(true));
        v.push(Client { tx, started: false, alive: alive.clone() });
        Some(Member { rx, alive })
    }
    pub fn clients(&self) -> usize {
        self.0.lock().map_or(0, |v| v.iter().filter(|c| c.alive.load(Ordering::Relaxed)).count())
    }
    pub fn send(&self, f: &Arc<Frame>) {
        let Ok(mut v) = self.0.lock() else { return };
        v.retain_mut(|c| {
            if !c.alive.load(Ordering::Relaxed) {
                return false;
            }
            if !c.started && !f.key {
                return true;
            }
            c.started = true;
            match c.tx.try_send(f.clone()) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => {
                    log::warn!("stream: client too slow, dropping it");
                    false
                }
                Err(TrySendError::Disconnected(_)) => false,
            }
        });
    }
}

/// `user:password` from an `Authorization: Basic` header value.
pub fn basic_credentials(v: &str) -> Option<(String, String)> {
    let b64 = v.trim().strip_prefix("Basic ").or_else(|| v.trim().strip_prefix("basic "))?.trim();
    let mut out = Vec::with_capacity(b64.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for c in b64.bytes() {
        let d = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        acc = acc << 6 | d as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    let s = String::from_utf8(out).ok()?;
    let (u, p) = s.split_once(':')?;
    Some((u.to_string(), p.to_string()))
}

/// What a request path asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// Annex-B elementary stream, each frame closed by an AUD.
    Raw,
    /// MPEG-TS with PTS and the ring's AAC audio.
    Ts,
}

/// `/` is the first ring raw; `/<name>` raw; `/<name>.ts` MPEG-TS. A query
/// string is ignored.
pub fn route(target: &str, names: &[String]) -> Option<(usize, Format)> {
    let path = target.split('?').next()?.strip_prefix('/')?;
    if path.is_empty() {
        return (!names.is_empty()).then_some((0, Format::Raw));
    }
    let (name, fmt) = match path.strip_suffix(".ts") {
        Some(n) => (n, Format::Ts),
        None => (path, Format::Raw),
    };
    names.iter().position(|n| n == name).map(|i| (i, fmt))
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use crate::ring::{Follower, Mem};
    use crate::shm::Shm;
    use crate::ts::TsMux;
    use crate::StreamConfig;
    use ptzd_core::{AuthResult, Authenticator};
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    /// Whole request header must arrive within this.
    const HEADER_DEADLINE: Duration = Duration::from_secs(5);
    /// Ring poll interval while no client is connected. The reader stays
    /// attached so it knows the codec and whether the ring carries audio
    /// before the first TS client's PMT.
    const IDLE_POLL: Duration = Duration::from_millis(20);

    /// One ring as the HTTP side sees it.
    struct Ring {
        name: String,
        key: i32,
        hub: Hub,
        hevc: AtomicBool,
        audio: AtomicBool,
    }

    /// Counts a connection thread; the count drops with the guard.
    struct Slot(Arc<AtomicUsize>);
    impl Drop for Slot {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// Starts one reader thread per ring and the HTTP listener.
    pub fn spawn(cfg: StreamConfig, auth: Arc<dyn Authenticator>) -> std::io::Result<()> {
        let rings: Arc<Vec<Ring>> = Arc::new(
            cfg.rings
                .iter()
                .map(|(name, key)| Ring {
                    name: name.clone(),
                    key: *key,
                    hub: Hub::default(),
                    hevc: AtomicBool::new(false),
                    audio: AtomicBool::new(false),
                })
                .collect(),
        );
        let l = TcpListener::bind(SocketAddr::new(cfg.bind, cfg.port))?;
        log::info!("stream: http on {}, rings {:?}", l.local_addr()?, cfg.rings);
        for i in 0..rings.len() {
            let (rings, cfg) = (rings.clone(), cfg.clone());
            std::thread::Builder::new().name(format!("stream-{}", rings[i].name)).spawn(move || reader(&cfg, &rings[i]))?;
        }
        std::thread::Builder::new().name("stream-http".into()).spawn(move || accept(l, rings, auth, cfg))?;
        Ok(())
    }

    #[derive(Default)]
    struct Stats {
        frames: u64,
        bytes: u64,
        /// Time from seeing the write offset move to the last hand-off, µs.
        lat_max: u128,
        lat_sum: u128,
    }

    fn reader(cfg: &StreamConfig, r: &Ring) {
        let mut st = Stats::default();
        let mut last_log = Instant::now();
        let mut frames = Vec::new();
        loop {
            let shm = match Shm::open(r.key) {
                Ok(s) => s,
                Err(e) => {
                    log::warn!("stream {}: ring key {:#x}: {e}; retrying", r.name, r.key);
                    std::thread::sleep(Duration::from_secs(10));
                    continue;
                }
            };
            log::info!("stream {}: attached ring key {:#x}, {} bytes", r.name, r.key, shm.data_len());
            let mut f = Follower::new();
            let mut wp = shm.word(crate::ring::H_WRITE);
            let mut moved = Instant::now();
            let mut rejects = 0;
            loop {
                let active = r.hub.clients() > 0;
                std::thread::sleep(if active { cfg.poll } else { IDLE_POLL });
                let now_wp = shm.word(crate::ring::H_WRITE);
                if now_wp == wp {
                    if moved.elapsed() > cfg.stall {
                        log::warn!("stream {}: ring idle for {:?}, reattaching", r.name, cfg.stall);
                        break;
                    }
                    continue;
                }
                wp = now_wp;
                let seen = Instant::now();
                moved = seen;
                f.poll(&shm, &mut frames);
                if f.rejects != rejects {
                    rejects = f.rejects;
                    log::warn!("stream {}: resync ({}), {} so far", r.name, f.last_reject.unwrap_or("?"), rejects);
                }
                for fr in frames.drain(..) {
                    if fr.audio {
                        r.audio.store(true, Ordering::Relaxed);
                    } else {
                        r.hevc.store(fr.hevc, Ordering::Relaxed);
                    }
                    if !active {
                        continue;
                    }
                    st.bytes += fr.data.len() as u64;
                    r.hub.send(&Arc::new(fr));
                    st.frames += 1;
                    let l = seen.elapsed().as_micros();
                    st.lat_sum += l;
                    st.lat_max = st.lat_max.max(l);
                }
                if last_log.elapsed() >= Duration::from_secs(60) {
                    if st.frames > 0 {
                        log::info!(
                            "stream {}: {} records, {} kB, {} clients, ring->queued avg {} us max {} us",
                            r.name,
                            st.frames,
                            st.bytes / 1000,
                            r.hub.clients(),
                            st.lat_sum / st.frames.max(1) as u128,
                            st.lat_max
                        );
                    }
                    st = Stats::default();
                    last_log = Instant::now();
                }
            }
        }
    }

    fn accept(l: TcpListener, rings: Arc<Vec<Ring>>, auth: Arc<dyn Authenticator>, cfg: StreamConfig) {
        // Connections, authenticated or not, each with a thread.
        let conns = Arc::new(AtomicUsize::new(0));
        let cap = cfg.max_clients * rings.len() + 2;
        for s in l.incoming() {
            let s = match s {
                Ok(s) => s,
                Err(e) => {
                    // EMFILE and friends repeat at once: do not spin.
                    log::warn!("stream: accept: {e}");
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
            };
            if conns.fetch_add(1, Ordering::Relaxed) >= cap {
                conns.fetch_sub(1, Ordering::Relaxed);
                drop(s);
                continue;
            }
            let slot = Slot(conns.clone());
            let (rings, auth, cfg) = (rings.clone(), auth.clone(), cfg.clone());
            let _ = std::thread::Builder::new().name("stream-client".into()).spawn(move || {
                let _slot = slot;
                let peer = s.peer_addr().ok();
                if let Err(e) = client(s, &rings, &*auth, &cfg) {
                    log::debug!("stream: client {peer:?}: {e}");
                }
            });
        }
    }

    /// True when the peer has closed (EOF on a non-blocking peek).
    fn closed(s: &TcpStream) -> bool {
        let mut b = [0u8; 1];
        if s.set_nonblocking(true).is_err() {
            return true;
        }
        let r = s.peek(&mut b);
        let _ = s.set_nonblocking(false);
        matches!(r, Ok(0)) || matches!(&r, Err(e) if e.kind() != std::io::ErrorKind::WouldBlock)
    }

    fn reply(s: &mut TcpStream, status: &str, extra: &str) -> std::io::Result<()> {
        s.write_all(format!("HTTP/1.0 {status}\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n").as_bytes())
    }

    fn client(mut s: TcpStream, rings: &[Ring], auth: &dyn Authenticator, cfg: &StreamConfig) -> std::io::Result<()> {
        s.set_nodelay(true)?;
        let deadline = Instant::now() + HEADER_DEADLINE;
        let mut req = Vec::new();
        let mut buf = [0u8; 512];
        while !req.windows(4).any(|w| w == b"\r\n\r\n") {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            s.set_read_timeout(Some(left))?;
            let n = s.read(&mut buf)?;
            if n == 0 || req.len() > 8192 {
                return Ok(());
            }
            req.extend_from_slice(&buf[..n]);
        }
        let text = String::from_utf8_lossy(&req);
        let Some(target) = text.strip_prefix("GET ").and_then(|r| r.split(' ').next()) else {
            return reply(&mut s, "405 Method Not Allowed", "");
        };
        if cfg.auth {
            let cred = text
                .lines()
                .find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("authorization")).map(|(_, v)| v))
                .and_then(basic_credentials);
            let ok = match cred {
                None => AuthResult::BadCredentials,
                Some((u, p)) => auth.check(&u, &p),
            };
            match ok {
                AuthResult::Ok => {}
                AuthResult::BadCredentials => return reply(&mut s, "401 Unauthorized", "WWW-Authenticate: Basic realm=\"ptzd\"\r\n"),
                AuthResult::Unavailable => return reply(&mut s, "503 Service Unavailable", ""),
            }
        }
        let names: Vec<String> = rings.iter().map(|r| r.name.clone()).collect();
        let Some((ri, fmt)) = route(target, &names) else {
            return reply(&mut s, "404 Not Found", "");
        };
        let ring = &rings[ri];
        let Some(me) = ring.hub.join(cfg.max_clients) else {
            return reply(&mut s, "503 Service Unavailable", "");
        };
        let ctype = match fmt {
            Format::Ts => "video/mp2t",
            Format::Raw if ring.hevc.load(Ordering::Relaxed) => "video/h265",
            Format::Raw => "video/h264",
        };
        s.write_all(format!("HTTP/1.0 200 OK\r\nContent-Type: {ctype}\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n").as_bytes())?;
        s.set_write_timeout(Some(Duration::from_secs(2)))?;
        log::info!("stream {}: client {:?} joined ({fmt:?})", ring.name, s.peer_addr().ok());
        let mut mux: Option<TsMux> = None;
        let mut out = Vec::new();
        loop {
            match me.rx.recv_timeout(Duration::from_secs(2)) {
                Ok(f) => match fmt {
                    Format::Raw if f.audio => {}
                    Format::Raw => s.write_all(&f.data)?,
                    Format::Ts => {
                        let m = mux.get_or_insert_with(|| TsMux::new(f.hevc, ring.audio.load(Ordering::Relaxed)));
                        out.clear();
                        m.frame(&f, &mut out);
                        if !out.is_empty() {
                            s.write_all(&out)?;
                        }
                    }
                },
                // No frames (ring stalled, or no I-frame yet): leave if the peer did.
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) if !closed(&s) => {}
                Err(_) => return Ok(()),
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub use imp::spawn;

#[cfg(test)]
mod tests {
    use super::*;

    fn fr(key: bool) -> Arc<Frame> {
        Arc::new(Frame { key, hevc: false, audio: false, ts_us: 1, data: vec![1] })
    }

    #[test]
    fn routes() {
        let n: Vec<String> = ["sub", "main"].iter().map(|s| s.to_string()).collect();
        assert_eq!(route("/", &n), Some((0, Format::Raw)));
        assert_eq!(route("/?x=1", &n), Some((0, Format::Raw)));
        assert_eq!(route("/main", &n), Some((1, Format::Raw)));
        assert_eq!(route("/main.ts", &n), Some((1, Format::Ts)));
        assert_eq!(route("/sub.ts?a", &n), Some((0, Format::Ts)));
        assert_eq!(route("/tele", &n), None);
        assert_eq!(route("main", &n), None);
        assert_eq!(route("/", &[]), None);
    }

    #[test]
    fn basic_decodes() {
        assert_eq!(basic_credentials("Basic YWRtaW46c2VjcmV0"), Some(("admin".into(), "secret".into())));
        assert_eq!(basic_credentials(" Basic dTpwOng= "), Some(("u".into(), "p:x".into())));
        assert_eq!(basic_credentials("Bearer x"), None);
        assert_eq!(basic_credentials("Basic !!"), None);
    }

    #[test]
    fn hub_caps_and_frees_unstarted_slots() {
        let h = Hub::default();
        let a = h.join(2).unwrap();
        let _b = h.join(2).unwrap();
        assert!(h.join(2).is_none(), "cap checked under the lock");
        drop(a);
        assert_eq!(h.clients(), 1, "a client gone before its first I-frame frees its slot");
        assert!(h.join(2).is_some());
    }

    #[test]
    fn hub_starts_clients_at_key_and_drops_slow_ones() {
        let h = Hub::default();
        let me = h.join(4).unwrap();
        let rx = &me.rx;
        h.send(&fr(false));
        assert!(rx.try_recv().is_err(), "no P-frame before the first key");
        h.send(&fr(true));
        h.send(&fr(false));
        assert!(rx.try_recv().unwrap().key);
        assert!(!rx.try_recv().unwrap().key);
        for _ in 0..CLIENT_QUEUE + 1 {
            h.send(&fr(false));
        }
        assert_eq!(h.clients(), 0, "full queue drops the client");
        let rx2 = h.join(4).unwrap();
        drop(rx2);
        h.send(&fr(true));
        assert_eq!(h.clients(), 0, "closed receiver goes");
        drop(me);
    }
}
