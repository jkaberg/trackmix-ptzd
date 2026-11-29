//! Low-latency streams straight from Reolink's encoder rings
//! (docs/stream.md). One reader thread per ring follows it read-only and
//! hands each finished frame to the HTTP clients: raw Annex-B or MPEG-TS.
#![deny(unsafe_code)]
pub mod bcmedia;
pub mod ring;
// The only unsafe code: SysV shmat/shmdt and reads from the mapping.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub mod shm;
mod sink;
pub mod ts;

use std::net::IpAddr;
use std::time::Duration;

pub use sink::{basic_credentials, route, Format, Hub};

/// Ring keys checked on the camera (docs/stream.md §2): the header
/// segment key of each stream; the first one is also served at `/`.
pub const DEFAULT_RINGS: [(&str, i32); 4] = [("sub", 0x11), ("main", 0x10), ("tele_main", 0x1f), ("tele_sub", 0x20)];

#[derive(Clone, Debug)]
pub struct StreamConfig {
    /// (path name, header segment key).
    pub rings: Vec<(String, i32)>,
    /// Ring poll interval while a client is connected. 5 ms: 8.3% of one
    /// core with four clients against 12.8% at 1 ms, +2.5 ms on average.
    pub poll: Duration,
    pub bind: IpAddr,
    /// HTTP pull port; 0 = off.
    pub port: u16,
    /// Require Basic auth (camera accounts) on the HTTP port.
    pub auth: bool,
    /// Clients per ring.
    pub max_clients: usize,
    /// Reattach when the ring shows no new record this long.
    pub stall: Duration,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            rings: DEFAULT_RINGS.iter().map(|(n, k)| (n.to_string(), *k)).collect(),
            poll: Duration::from_millis(5),
            bind: IpAddr::from([0, 0, 0, 0]),
            port: 8557,
            auth: true,
            max_clients: 4,
            stall: Duration::from_secs(5),
        }
    }
}

impl StreamConfig {
    pub fn enabled(&self) -> bool {
        self.port != 0 && !self.rings.is_empty()
    }
}

#[cfg(target_os = "linux")]
pub use sink::spawn;
