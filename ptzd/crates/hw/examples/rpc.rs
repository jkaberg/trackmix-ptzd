//! One synchronous message to a Reolink module over the router (/dev/ROUT),
//! without registering. Prints the ack header, payload hex and round trip.
//! usage: rpc <to hex> <msg_id hex> <timeout_ms> [u32 params, decimal or 0x..]...
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Instant;

const MAGIC: u32 = 0xA5F3_2C6D;

fn num(s: &str) -> u32 {
    match s.strip_prefix("0x") {
        Some(h) => u32::from_str_radix(h, 16).expect("hex"),
        None => s.parse::<i64>().expect("num") as u32,
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let to = num(&a[1]);
    let msg = num(&a[2]);
    let tmo = num(&a[3]);
    let params: Vec<u8> = a[4..].iter().flat_map(|p| num(p).to_le_bytes()).collect();

    // rpc_msg_t: msg_id, pad, u64 chnbit, param_len, params, 4 pad
    let mut body = Vec::new();
    body.extend(msg.to_le_bytes());
    body.extend(0u32.to_le_bytes());
    body.extend(u64::MAX.to_le_bytes());
    body.extend((params.len() as u32).to_le_bytes());
    body.extend(&params);
    body.extend(0u32.to_le_bytes());

    let pid: u32 = 0x5054_0001;
    let mut hdr = Vec::new();
    for v in [MAGIC, pid, tmo, 2, 0, to, 0, 0, body.len() as u32] {
        hdr.extend(v.to_le_bytes());
    }

    let mut s = UnixStream::connect("/dev/ROUT").expect("connect");
    s.set_read_timeout(Some(std::time::Duration::from_millis(tmo as u64 + 2000))).unwrap();
    let t0 = Instant::now();
    let mut m = nix::libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { nix::libc::clock_gettime(nix::libc::CLOCK_MONOTONIC, &mut m) };
    println!("sent mono_ns {}", m.tv_sec as u64 * 1_000_000_000 + m.tv_nsec as u64);
    s.write_all(&[hdr, body].concat()).expect("write");

    let mut h = [0u8; 36];
    s.read_exact(&mut h).expect("read hdr");
    let dt = t0.elapsed();
    let f: Vec<u32> = h.chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
    let mut p = vec![0u8; f[8] as usize];
    s.read_exact(&mut p).expect("read body");
    println!(
        "ack magic={:#x} pid={:#x} flag={} from={:#x} to={:#x} ack={} ret={} len={} rtt_us={}",
        f[0], f[1], f[3], f[4], f[5], f[6], f[7] as i32, f[8], dt.as_micros()
    );
    let words: Vec<String> = p
        .chunks(4)
        .map(|c| {
            let mut b = [0u8; 4];
            b[..c.len()].copy_from_slice(c);
            format!("{}", u32::from_le_bytes(b) as i32)
        })
        .collect();
    println!("payload i32: {}", words.join(" "));
}
