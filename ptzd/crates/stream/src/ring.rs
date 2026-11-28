//! Follows one Reolink stream ring read-only (docs/stream.md §2). The ring
//! is a plain byte ring: a record that reaches the end continues at offset 0
//! (seen on the camera: an I-frame at 0x278cb8 running on to 0x7800). The
//! writer may publish its offset while a record is still being written.
use crate::bcmedia::{self, Kind, VIDEO_HDR};

/// Header offsets.
pub const H_SIZE: usize = 0x58;
pub const H_WRITE: usize = 0x5c;

/// Access unit delimiter appended to every frame so ffmpeg's parser closes
/// the frame at once instead of waiting for the next one. H.264: NAL type 9,
/// primary_pic_type 7. H.265: NAL type 35, pic_type 2 (I, P, B).
pub const AUD: [u8; 6] = [0, 0, 0, 1, 0x09, 0xf0];
pub const AUD_HEVC: [u8; 7] = [0, 0, 0, 1, 0x46, 0x01, 0x50];

/// The two shared segments, as seen by the reader.
pub trait Mem {
    /// u32 from the header segment, 0 when out of range.
    fn word(&self, off: usize) -> u32;
    /// Size of the data segment.
    fn data_len(&self) -> usize;
    /// Copies `out.len()` bytes of the data segment at `off`; false if out of range.
    fn copy(&self, off: usize, out: &mut [u8]) -> bool;
}

/// Copies from the ring at `off`, continuing at 0 past `size`.
fn copy_ring<M: Mem>(m: &M, size: usize, off: usize, out: &mut [u8]) -> bool {
    let first = out.len().min(size - off);
    let (a, b) = out.split_at_mut(first);
    m.copy(off, a) && (b.is_empty() || m.copy(0, b))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    /// I-frame (never set on audio).
    pub key: bool,
    pub hevc: bool,
    /// One ADTS AAC frame instead of video.
    pub audio: bool,
    /// Video: the record's timestamp. Audio: the last video frame's.
    pub ts_us: u64,
    /// Video: Annex-B payload followed by the codec's AUD. Audio: ADTS.
    pub data: Vec<u8>,
}

#[derive(Default)]
pub struct Follower {
    off: Option<usize>,
    last_ts: u64,
    need_key: bool,
    /// Looking for the next record header, 8 bytes at a time.
    scanning: bool,
    /// Resyncs since start.
    pub rejects: u64,
    pub last_reject: Option<&'static str>,
}

/// A frame older than the previous one, or this much newer, is not the
/// stream's next frame.
const MAX_TS_JUMP_US: u64 = 10_000_000;
/// Records handled per poll at most; one poll normally sees one or two.
const MAX_PER_POLL: usize = 4096;

impl Follower {
    pub fn new() -> Self {
        Self { need_key: true, ..Self::default() }
    }

    fn ts_next(&self, ts: u64) -> bool {
        self.last_ts == 0 || (ts > self.last_ts && ts - self.last_ts < MAX_TS_JUMP_US)
    }

    fn reject(&mut self, why: &'static str) {
        if !self.scanning {
            self.rejects += 1;
            self.last_reject = Some(why);
        }
        self.scanning = true;
        self.need_key = true;
    }

    /// Copies `len` bytes at ring offset `at` of the record at `off`; None
    /// with a reject when the writer lapped the record during the copy
    /// (`off` is then moved to the writer).
    fn take<M: Mem>(&mut self, m: &M, size: usize, wp: usize, off: &mut usize, at: usize, out: &mut [u8]) -> Option<bool> {
        // Bytes the writer still had to write before reaching `off`.
        let room = (*off + size - wp) % size;
        let copied = copy_ring(m, size, at, out);
        let moved = (m.word(H_WRITE) as usize + size - wp) % size;
        if copied && moved >= room {
            self.reject("overrun");
            *off = m.word(H_WRITE) as usize & !7;
            return None;
        }
        Some(copied)
    }

    /// Takes every record finished since the last call. Video frames go to
    /// `out`; P-frames are held back after a (re)start until the next I-frame.
    pub fn poll<M: Mem>(&mut self, m: &M, out: &mut Vec<Frame>) {
        let size = m.word(H_SIZE) as usize;
        let wp = m.word(H_WRITE) as usize;
        std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
        if size == 0 || size > m.data_len() || wp >= size {
            self.reject("header");
            self.off = None;
            return;
        }
        if self.off.is_some_and(|o| o >= size) {
            // The ring changed size under us: join again.
            self.off = None;
        }
        let Some(mut off) = self.off else {
            // Joining: the write offset may sit inside a record, so scan
            // from there (records are 8-byte aligned) without counting it.
            self.off = Some(wp & !7);
            self.need_key = true;
            self.scanning = true;
            return;
        };
        let mut hdr = [0u8; VIDEO_HDR];
        for _ in 0..MAX_PER_POLL {
            let avail = (wp + size - off) % size;
            if avail == 0 {
                break;
            }
            let n = VIDEO_HDR.min(avail);
            let parsed = if n >= 4 && copy_ring(m, size, off, &mut hdr[..n]) { bcmedia::parse(&hdr[..n], usize::MAX) } else { Err(bcmedia::Bad::Short) };
            // A record as long as the whole ring is not one; a shorter one
            // past the write offset is still being written.
            let parsed = parsed.and_then(|r| match r.len {
                l if l >= size => Err(bcmedia::Bad::Size),
                l if l > avail => Err(bcmedia::Bad::Short),
                _ => Ok(r),
            });
            let rec = match parsed {
                Ok(r) => r,
                // While scanning, an unfinished header that is not an
                // I-frame would be skipped anyway: do not wait on it.
                Err(bcmedia::Bad::Short) if self.scanning && !bcmedia::is_key_tag(&hdr[..n]) => {
                    off = (off + 8) % size;
                    continue;
                }
                // Not all written yet: wait for the rest.
                Err(bcmedia::Bad::Short) => break,
                Err(e) => {
                    self.reject(match e {
                        bcmedia::Bad::Short => "short",
                        bcmedia::Bad::Tag => "tag",
                        bcmedia::Bad::Size => "size",
                        bcmedia::Bad::StartCode => "start code",
                    });
                    off = (off + 8) % size;
                    continue;
                }
            };
            // While scanning only an I-frame header ends the scan.
            if self.scanning && !matches!(rec.kind, Kind::Video { key: true, .. }) {
                off = (off + 8) % size;
                continue;
            }
            if let Kind::Aac { payload_at, payload_len } = rec.kind {
                if !self.need_key {
                    let mut data = vec![0u8; payload_len];
                    let at = (off + payload_at) % size;
                    match self.take(m, size, wp, &mut off, at, &mut data) {
                        None => continue,
                        // Not ADTS: skip the record, the video is unaffected.
                        Some(true) if bcmedia::starts_adts(&data) => {
                            out.push(Frame { key: false, hevc: false, audio: true, ts_us: self.last_ts, data })
                        }
                        Some(_) => {}
                    }
                }
            }
            if let Kind::Video { key, hevc, ts_us, payload_at, payload_len } = rec.kind {
                // After a scan the first I-frame sets the clock anew.
                if !self.ts_next(ts_us) && !self.scanning {
                    self.reject("timestamp");
                    off = (off + 8) % size;
                    continue;
                }
                let at = (off + payload_at) % size;
                let mut head = [0u8; 4];
                if !copy_ring(m, size, at, &mut head) || !bcmedia::starts_annexb(&head) {
                    self.reject("start code");
                    off = (off + 8) % size;
                    continue;
                }
                let aud: &[u8] = if hevc { &AUD_HEVC } else { &AUD };
                let mut data = vec![0u8; payload_len + aud.len()];
                let Some(copied) = self.take(m, size, wp, &mut off, at, &mut data[..payload_len]) else { continue };
                if !copied || !bcmedia::starts_annexb(&data) {
                    self.reject("start code");
                    off = (off + 8) % size;
                    continue;
                }
                data[payload_len..].copy_from_slice(aud);
                self.last_ts = ts_us;
                if key {
                    self.need_key = false;
                    self.scanning = false;
                }
                if !self.need_key {
                    out.push(Frame { key, hevc, audio: false, ts_us, data });
                }
            }
            off = (off + rec.len) % size;
        }
        self.off = Some(off);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bcmedia::{audio, video};
    use std::cell::RefCell;

    struct Fake {
        hdr: RefCell<[u32; 32]>,
        data: RefCell<Vec<u8>>,
        wp: RefCell<usize>,
    }
    impl Fake {
        fn new(size: usize) -> Self {
            let f = Fake { hdr: RefCell::new([0; 32]), data: RefCell::new(vec![0xee; size + 4096]), wp: RefCell::new(0) };
            f.hdr.borrow_mut()[H_SIZE / 4] = size as u32;
            f
        }
        fn size(&self) -> usize {
            self.hdr.borrow()[H_SIZE / 4] as usize
        }
        /// Writes like `device`: a byte ring, records continue at 0.
        fn put(&self, rec: &[u8]) {
            let size = self.size();
            let mut wp = *self.wp.borrow();
            for b in rec {
                self.data.borrow_mut()[wp] = *b;
                wp = (wp + 1) % size;
            }
            *self.wp.borrow_mut() = wp;
            self.hdr.borrow_mut()[H_WRITE / 4] = wp as u32;
        }
    }
    impl Mem for Fake {
        fn word(&self, off: usize) -> u32 {
            self.hdr.borrow().get(off / 4).copied().unwrap_or(0)
        }
        fn data_len(&self) -> usize {
            self.data.borrow().len()
        }
        fn copy(&self, off: usize, out: &mut [u8]) -> bool {
            match self.data.borrow().get(off..off + out.len()) {
                Some(s) => {
                    out.copy_from_slice(s);
                    true
                }
                None => false,
            }
        }
    }

    fn nal(tag: u8, n: usize) -> Vec<u8> {
        let mut v = vec![0, 0, 0, 1, tag];
        v.extend(std::iter::repeat_n(tag, n));
        v
    }

    #[test]
    fn starts_at_writer_then_waits_for_key() {
        let f = Fake::new(4096);
        f.put(&video(true, 100, 72, &nal(0x65, 50)));
        let mut r = Follower::new();
        let mut out = vec![];
        r.poll(&f, &mut out);
        assert!(out.is_empty(), "joins at the write offset");
        f.put(&video(false, 200, 64, &nal(0x41, 10)));
        f.put(&audio(100));
        r.poll(&f, &mut out);
        assert!(out.is_empty(), "P-frame before the first I-frame is held back");
        f.put(&video(true, 300, 72, &nal(0x65, 30)));
        f.put(&video(false, 400, 64, &nal(0x41, 11)));
        r.poll(&f, &mut out);
        assert_eq!(out.len(), 2);
        assert!(out[0].key && !out[1].key);
        assert_eq!(out[1].ts_us, 400);
        assert_eq!(&out[1].data[..5], &[0, 0, 0, 1, 0x41]);
        assert!(out[1].data.ends_with(&AUD));
        assert_eq!(out[1].data.len(), 5 + 11 + AUD.len());
    }

    #[test]
    fn follows_records_across_the_end() {
        let f = Fake::new(2048);
        let mut r = Follower::new();
        let mut out = vec![];
        r.poll(&f, &mut out);
        let mut ts = 1000;
        let mut n = 0;
        // Several laps with records of mixed sizes, many split by the end.
        for i in 0..200 {
            ts += 50_000;
            let size = [10, 300, 40, 700, 25][i % 5];
            f.put(&video(i % 10 == 0, ts, 64, &nal(0x41, size)));
            if i % 3 == 0 {
                f.put(&audio(64));
            }
            r.poll(&f, &mut out);
            n += 1;
            if i % 7 == 0 {
                // Two records between polls, one of them may wrap.
                ts += 50_000;
                f.put(&video(false, ts, 64, &nal(0x41, 500)));
                n += 1;
            }
        }
        r.poll(&f, &mut out);
        assert_eq!(r.rejects, 0, "{:?}", r.last_reject);
        assert_eq!(out.len(), n);
        assert!(out.windows(2).all(|w| w[1].ts_us > w[0].ts_us));
    }

    #[test]
    fn garbage_resyncs_to_the_next_key() {
        let f = Fake::new(4096);
        let mut r = Follower::new();
        let mut out = vec![];
        r.poll(&f, &mut out);
        f.put(&video(true, 10, 72, &nal(0x65, 20)));
        r.poll(&f, &mut out);
        assert_eq!(out.len(), 1);
        f.put(&[b'x'; 64]);
        r.poll(&f, &mut out);
        assert_eq!((r.rejects, r.last_reject), (1, Some("tag")));
        f.put(&video(false, 30, 64, &nal(0x41, 20)));
        r.poll(&f, &mut out);
        assert_eq!(out.len(), 1, "P-frame after a resync is held back");
        f.put(&video(true, 40, 72, &nal(0x65, 20)));
        r.poll(&f, &mut out);
        assert_eq!(out.len(), 2);
        // Timestamp going backwards: resync.
        f.put(&video(false, 5, 64, &nal(0x41, 20)));
        r.poll(&f, &mut out);
        assert_eq!(r.last_reject, Some("timestamp"));
        f.put(&video(true, 50, 72, &nal(0x65, 20)));
        r.poll(&f, &mut out);
        assert_eq!(out.len(), 3, "the next I-frame ends the scan");
        // Payload without a start code; one resync per episode.
        f.put(&video(true, 60, 72, &[9; 20]));
        f.put(&[b'y'; 40]);
        r.poll(&f, &mut out);
        assert_eq!((r.rejects, r.last_reject), (3, Some("start code")));
        f.put(&video(false, 70, 64, &nal(0x41, 20)));
        f.put(&video(true, 80, 72, &nal(0x65, 20)));
        r.poll(&f, &mut out);
        assert_eq!(out.len(), 4);
        assert_eq!(out[3].ts_us, 80);
    }

    #[test]
    fn waits_for_a_record_published_in_parts() {
        let f = Fake::new(4096);
        let mut r = Follower::new();
        let mut out = vec![];
        r.poll(&f, &mut out);
        let rec = video(true, 10, 72, &nal(0x65, 300));
        f.data.borrow_mut()[..rec.len()].copy_from_slice(&rec);
        for part in [4, 40, 200, rec.len()] {
            f.hdr.borrow_mut()[H_WRITE / 4] = part as u32;
            r.poll(&f, &mut out);
        }
        assert_eq!(r.rejects, 0, "{:?}", r.last_reject);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn joins_mid_record() {
        let f = Fake::new(8192);
        f.put(&video(true, 10, 72, &nal(0x65, 900)));
        // Writer offset published inside the next record.
        let rec = video(false, 20, 64, &nal(0x41, 400));
        let start = *f.wp.borrow();
        f.data.borrow_mut()[start..start + rec.len()].copy_from_slice(&rec);
        f.hdr.borrow_mut()[H_WRITE / 4] = (start + 200) as u32;
        let mut r = Follower::new();
        let mut out = vec![];
        r.poll(&f, &mut out);
        *f.wp.borrow_mut() = start + rec.len();
        f.put(&video(false, 30, 64, &nal(0x41, 100)));
        f.put(&video(true, 40, 72, &nal(0x65, 100)));
        f.put(&video(false, 50, 64, &nal(0x41, 100)));
        r.poll(&f, &mut out);
        assert_eq!(r.rejects, 0, "joining is not a resync");
        assert_eq!(out.iter().map(|f| f.ts_us).collect::<Vec<_>>(), vec![40, 50]);
    }

    #[test]
    fn record_ending_exactly_at_the_end() {
        let rec = video(false, 0, 64, &nal(0x41, 59));
        assert_eq!(rec.len(), 152);
        let f = Fake::new(152 * 4);
        let mut r = Follower::new();
        let mut out = vec![];
        r.poll(&f, &mut out);
        f.put(&video(true, 10, 64, &nal(0x65, 59)));
        for i in 0..20 {
            f.put(&video(false, 20 + i, 64, &nal(0x41, 59)));
            r.poll(&f, &mut out);
        }
        assert_eq!(r.rejects, 0, "{:?}", r.last_reject);
        assert_eq!(out.len(), 21);
    }

    #[test]
    fn oversized_header_is_skipped_not_waited_on() {
        let f = Fake::new(4096);
        let mut r = Follower::new();
        let mut out = vec![];
        r.poll(&f, &mut out);
        f.put(&video(true, 10, 72, &nal(0x65, 20)));
        r.poll(&f, &mut out);
        // A header claiming more than the ring, then a good I-frame.
        let mut bad = video(false, 20, 64, &nal(0x41, 20));
        bad[8..12].copy_from_slice(&(1u32 << 20).to_le_bytes());
        f.put(&bad);
        f.put(&video(true, 30, 72, &nal(0x65, 20)));
        r.poll(&f, &mut out);
        assert_eq!((r.rejects, r.last_reject), (1, Some("size")));
        assert_eq!(out.iter().map(|f| f.ts_us).collect::<Vec<_>>(), vec![10, 30]);
    }

    #[test]
    fn ring_shrinking_rejoins() {
        let f = Fake::new(4096);
        let mut r = Follower::new();
        let mut out = vec![];
        for _ in 0..3 {
            f.put(&video(false, 1, 64, &nal(0x41, 900)));
        }
        r.poll(&f, &mut out);
        f.hdr.borrow_mut()[H_SIZE / 4] = 1024;
        f.hdr.borrow_mut()[H_WRITE / 4] = 8;
        r.poll(&f, &mut out);
        r.poll(&f, &mut out);
        assert!(out.is_empty());
    }

    /// Writer that jumps most of a lap during every payload-sized copy.
    struct Lapping(Fake);
    impl Mem for Lapping {
        fn word(&self, off: usize) -> u32 {
            self.0.word(off)
        }
        fn data_len(&self) -> usize {
            self.0.data_len()
        }
        fn copy(&self, off: usize, out: &mut [u8]) -> bool {
            let ok = self.0.copy(off, out);
            if out.len() > 100 {
                let wp = (self.0.word(H_WRITE) as usize + self.0.size() - 16) % self.0.size();
                self.0.hdr.borrow_mut()[H_WRITE / 4] = wp as u32;
            }
            ok
        }
    }

    #[test]
    fn frame_lapped_during_the_copy_is_rejected() {
        let f = Lapping(Fake::new(4096));
        let mut r = Follower::new();
        let mut out = vec![];
        r.poll(&f, &mut out);
        // Small enough not to lap: ends the join scan.
        f.0.put(&video(true, 10, 72, &nal(0x65, 40)));
        r.poll(&f, &mut out);
        assert_eq!(out.len(), 1);
        f.0.put(&video(false, 20, 64, &nal(0x41, 400)));
        r.poll(&f, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(r.last_reject, Some("overrun"));
    }

    #[test]
    fn aac_passes_after_the_first_key_only() {
        use crate::bcmedia::aac;
        let f = Fake::new(1 << 16);
        let mut r = Follower::new();
        let mut out = vec![];
        r.poll(&f, &mut out);
        f.put(&aac(0xe6));
        f.put(&video(true, 10, 72, &nal(0x65, 20)));
        f.put(&aac(0xe6));
        f.put(&audio(40));
        f.put(&video(false, 20, 64, &nal(0x41, 20)));
        r.poll(&f, &mut out);
        let kinds: Vec<(bool, bool, u64)> = out.iter().map(|f| (f.key, f.audio, f.ts_us)).collect();
        assert_eq!(kinds, vec![(true, false, 10), (false, true, 10), (false, false, 20)]);
        assert!(crate::bcmedia::starts_adts(&out[1].data) && out[1].data.len() == 0xe6);
        assert_eq!(r.rejects, 0);
    }

    #[test]
    fn bad_header_detaches() {
        let f = Fake::new(4096);
        f.hdr.borrow_mut()[H_SIZE / 4] = 1 << 30;
        let mut r = Follower::new();
        r.poll(&f, &mut vec![]);
        assert_eq!(r.last_reject, Some("header"));
    }
}
