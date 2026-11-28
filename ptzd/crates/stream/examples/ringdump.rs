//! Read-only dump of one encoder ring (SHM_RDONLY), through the same follower
//! as the tap: raw Annex-B on stdout, a summary on stderr.
//! usage: ringdump <shm_key, hex or decimal> <secs> > out.annexb
use ptzd_stream::ring::{Follower, Frame};
use ptzd_stream::shm::Shm;
use std::io::Write;
use std::time::{Duration, Instant};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    if a.len() != 3 {
        eprintln!("usage: ringdump <shm_key> <secs>");
        std::process::exit(2);
    }
    let key = match a[1].strip_prefix("0x") {
        Some(h) => i32::from_str_radix(h, 16),
        None => a[1].parse(),
    };
    let (Ok(key), Ok(secs)) = (key, a[2].parse::<f64>()) else {
        eprintln!("bad arguments");
        std::process::exit(2);
    };
    let shm = match Shm::open(key) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("attach {key:#x}: {e}");
            std::process::exit(1);
        }
    };
    let mut f = Follower::new();
    let mut out: Vec<Frame> = Vec::new();
    let mut so = std::io::stdout().lock();
    let (mut n, mut keys, mut bytes, mut first, mut last) = (0u64, 0u64, 0u64, None, 0u64);
    let end = Instant::now() + Duration::from_secs_f64(secs);
    while Instant::now() < end {
        f.poll(&shm, &mut out);
        for fr in out.drain(..) {
            n += 1;
            keys += fr.key as u64;
            bytes += fr.data.len() as u64;
            first.get_or_insert(fr.ts_us);
            last = fr.ts_us;
            if so.write_all(&fr.data).is_err() {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let span = last.saturating_sub(first.unwrap_or(last)) as f64 / 1e6;
    eprintln!(
        "key {key:#x}: {n} frames, {keys} I-frames, {} kB, ts span {span:.2} s, {:.1} fps, {:.0} kbit/s, rejects {}",
        bytes / 1000,
        if span > 0.0 { (n.saturating_sub(1)) as f64 / span } else { 0.0 },
        if span > 0.0 { bytes as f64 * 8.0 / span / 1000.0 } else { 0.0 },
        f.rejects
    );
}
