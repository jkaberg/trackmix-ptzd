//! Low-latency detect stream straight from Reolink's encoder ring
//! (docs/stream.md). One reader thread follows the ring read-only and hands
//! each finished frame to the sinks: UDP push and/or HTTP pull, both raw
//! Annex-B H.264.
#![deny(unsafe_code)]
pub mod bcmedia;
pub mod ring;
// The only unsafe code: SysV shmat/shmdt and reads from the mapping.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub mod shm;
mod sink;

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

pub use sink::{basic_credentials, Hub};

#[derive(Clone, Debug)]
pub struct StreamConfig {
    /// Header segment key; 0x11 = wide sub stream.
    pub shm_key: i32,
    pub poll: Duration,
    /// UDP push targets.
    pub udp: Vec<SocketAddr>,
    /// UDP payload per datagram.
    pub udp_chunk: usize,
    pub bind: IpAddr,
    /// HTTP pull port; 0 = off.
    pub port: u16,
    /// Require Basic auth (camera accounts) on the HTTP port.
    pub auth: bool,
    pub max_clients: usize,
    /// Reattach when the ring shows no new record this long.
    pub stall: Duration,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            shm_key: 0x11,
            poll: Duration::from_millis(1),
            udp: vec![],
            udp_chunk: 1400,
            bind: IpAddr::from([0, 0, 0, 0]),
            port: 0,
            auth: true,
            max_clients: 4,
            stall: Duration::from_secs(5),
        }
    }
}

impl StreamConfig {
    pub fn enabled(&self) -> bool {
        self.port != 0 || !self.udp.is_empty()
    }
}

#[cfg(target_os = "linux")]
pub use sink::spawn;
