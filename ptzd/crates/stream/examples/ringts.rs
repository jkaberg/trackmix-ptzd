//! Read-only dump of one video ring with timing: raw Annex-B to <out>, and per
//! frame on stdout "V <mono_ns when seen> <ring ts_us> <bytes> <key>", plus
//! "C <mono_ns> <realtime_ns>" once, to map the ring clock.
//! usage: ringts <shm_key> <secs> <out.annexb>
use nix::libc;
use ptzd_stream::ring::{Follower, Frame};
use ptzd_stream::shm::Shm;
use std::io::Write;
use std::time::{Duration, Instant};

fn now(c: libc::clockid_t) -> u64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(c, &mut t) };
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let key = i32::from_str_radix(a[1].trim_start_matches("0x"), 16).expect("key");
    let secs: f64 = a[2].parse().expect("secs");
    let mut file = std::io::BufWriter::new(std::fs::File::create(&a[3]).expect("out"));
    let shm = Shm::open(key).expect("attach");
    let mut f = Follower::new();
    let mut out: Vec<Frame> = Vec::new();
    let mut so = std::io::BufWriter::new(std::io::stdout().lock());
    writeln!(so, "C {} {} {}", now(libc::CLOCK_MONOTONIC), now(libc::CLOCK_REALTIME), now(libc::CLOCK_BOOTTIME)).unwrap();
    let end = Instant::now() + Duration::from_secs_f64(secs);
    while Instant::now() < end {
        f.poll(&shm, &mut out);
        let t = now(libc::CLOCK_MONOTONIC);
        for fr in out.drain(..) {
            if fr.audio {
                continue;
            }
            writeln!(so, "V {} {} {} {}", t, fr.ts_us, fr.data.len(), fr.key as u8).unwrap();
            file.write_all(&fr.data).unwrap();
        }
        so.flush().unwrap();
        std::thread::sleep(Duration::from_micros(500));
    }
}
