//! Read-only probe: polls GET_STATE and GET_POS of both motors every 1 ms and
//! prints every change with a timestamp. Safe next to a running ptzd: it
//! never writes to the driver. Runs for the given seconds (default 30).
use ptzd_hw::abi::PosArg;
use ptzd_hw::{LensZfiFd, RawZfi};
use std::time::{Duration, Instant};

fn main() {
    let secs: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(30);
    let mut d = LensZfiFd::open(LensZfiFd::DEFAULT_PATH).expect("open");
    let t0 = Instant::now();
    let mut last = [(-9i32, 0u32); 2];
    while t0.elapsed() < Duration::from_secs(secs) {
        for (k, m) in [3u32, 4].into_iter().enumerate() {
            let st = d.get_state(m).unwrap_or(-1);
            let mut a = PosArg {
                motor: m,
                pos: 0,
                w2: 0,
                w3: 0,
            };
            let pos = if d.get_pos(&mut a).is_ok() {
                a.pos
            } else {
                u32::MAX
            };
            if (st, pos) != last[k] {
                println!(
                    "{:9.3} m{} state {} pos {}",
                    t0.elapsed().as_secs_f64(),
                    m,
                    st,
                    pos
                );
                last[k] = (st, pos);
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}
