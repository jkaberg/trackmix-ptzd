//! Read-only probe of the in-camera video path, on one clock (CLOCK_MONOTONIC):
//! tilt motor position (GET_POS), each video record written to a Reolink
//! stream ring (SysV shm attached SHM_RDONLY) and each reader's read offset.
//! Never writes to the driver or the rings.
//! usage: frameprobe <hdr_shmid> <data_shmid> <secs>
//! lines: "P <ns> <pos>", "F <ns> <off> <ts_us>", "R <ns> <slot> <off>"
use ptzd_hw::abi::PosArg;
use ptzd_hw::{LensZfiFd, RawZfi};
use nix::libc;
use std::io::Write;

fn mono() -> u64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}
fn attach(id: i32) -> (*const u8, usize) {
    let mut ds: libc::shmid_ds = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::shmctl(id, libc::IPC_STAT, &mut ds) }, 0, "shmctl");
    let p = unsafe { libc::shmat(id, std::ptr::null(), libc::SHM_RDONLY) };
    assert!(p as isize != -1, "shmat");
    (p as *const u8, ds.shm_segsz as usize)
}
fn rd(p: *const u8, off: usize) -> u32 {
    unsafe { std::ptr::read_volatile(p.add(off) as *const u32) }
}
const WP: usize = 0x5c; // write offset into the data ring
const SLOT0: usize = 0x8b8; // reader slots: [active, read_off, ...], 0x2c each
const SLOTS: usize = 8;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (h, _) = attach(a[1].parse().unwrap());
    let (d, dn) = attach(a[2].parse().unwrap());
    let secs: u64 = a[3].parse().unwrap();
    let mut z = LensZfiFd::open(LensZfiFd::DEFAULT_PATH).expect("open");
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let t0 = mono();
    let mut wp = rd(h, WP) as usize;
    let mut rs = [u32::MAX; SLOTS];
    let mut pos = u32::MAX;
    while mono() - t0 < secs * 1_000_000_000 {
        let mut pa = PosArg { motor: 4, pos: 0, w2: 0, w3: 0 };
        if z.get_pos(&mut pa).is_ok() && pa.pos != pos {
            pos = pa.pos;
            writeln!(out, "P {} {}", mono(), pos).unwrap();
        }
        let nw = rd(h, WP) as usize;
        if nw != wp && nw < dn {
            let t = mono();
            // scan [wp, nw) (with wrap) for record tags
            let mut o = wp;
            let len = if nw >= wp { nw - wp } else { dn - wp + nw };
            for _ in 0..len {
                if o + 20 <= dn {
                    let tag = rd(d, o);
                    if tag == u32::from_le_bytes(*b"01dc") {
                        let ts = rd(d, o + 0x10) as u64 | (rd(d, o + 0x14) as u64) << 32;
                        writeln!(out, "F {} {} {}", t, o, ts).unwrap();
                    }
                }
                o += 4;
                if o >= dn {
                    o = 0;
                }
                if o == nw || (o > nw && o - nw < 4 && nw >= wp) {
                    break;
                }
            }
            wp = nw;
        }
        for k in 0..SLOTS {
            let s = SLOT0 + k * 0x2c;
            if rd(h, s) == 1 {
                let r = rd(h, s + 4);
                if r != rs[k] {
                    rs[k] = r;
                    writeln!(out, "R {} {} {}", mono(), k, r).unwrap();
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_micros(300));
    }
}
