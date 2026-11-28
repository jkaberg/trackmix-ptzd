//! Minimal MPEG-TS muxer (ISO/IEC 13818-1) for one ring: one program, video
//! on PID 0x100 (H.264 0x1b or H.265 0x24, PCR here), ADTS AAC on 0x101
//! (stream type 0x0f). PTS from the ring's µs timestamps; DTS = PTS (the
//! rings carry no B-frames, docs/stream.md §2).
//!
//! Latency: ffmpeg's mpegts demuxer hands a PES on as soon as its declared
//! length is complete, but holds an unbounded one (length 0) until the next
//! PES starts on that PID, one frame interval later. So a frame that fits
//! gets a bounded PES; a bigger one (4K I-frames, once per GOP) goes in one
//! unbounded PES, as the standard allows for video. Splitting it into
//! several bounded PES instead was tried: go2rtc 1.9.14 takes each PES as a
//! frame and the HEVC decodes corrupt (docs/stream.md).
use crate::ring::Frame;

const PID_PMT: u16 = 0x1000;
const PID_VIDEO: u16 = 0x100;
const PID_AUDIO: u16 = 0x101;
/// PES_packet_length counts the 3 flag bytes and the 5-byte PTS too.
const MAX_PES_PAYLOAD: usize = 65535 - 8;
/// Audio is re-anchored to the video clock when it drifts this far (90 kHz).
const MAX_AUDIO_DRIFT: u64 = 27_000;
/// Video PTS of the first frame, so early audio never goes negative.
const PTS_START: u64 = 90_000;
/// A ring clock step back, or forward by more than this (µs), re-bases the
/// PTS so it keeps counting instead of freezing or leaping.
const MAX_STEP_US: u64 = 1_000_000;
/// PTS step used across a re-base: one frame at 25 fps.
const REBASE_STEP: u64 = 3600;
const PTS_MASK: u64 = (1 << 33) - 1;

pub struct TsMux {
    hevc: bool,
    audio: bool,
    pmt_version: u8,
    cc_pat: u8,
    cc_pmt: u8,
    cc_video: u8,
    cc_audio: u8,
    /// Ring time and the PTS it maps to.
    base_us: Option<u64>,
    base_pts: u64,
    last_us: u64,
    last_pts: u64,
    next_apts: Option<u64>,
}

impl TsMux {
    /// `audio`: declare the AAC stream from the first PMT.
    pub fn new(hevc: bool, audio: bool) -> Self {
        Self { hevc, audio, pmt_version: 0, cc_pat: 0, cc_pmt: 0, cc_video: 0, cc_audio: 0, base_us: None, base_pts: PTS_START, last_us: 0, last_pts: PTS_START, next_apts: None }
    }

    fn pts_of(&self, ts_us: u64) -> u64 {
        let base = self.base_us.unwrap_or(ts_us);
        (self.base_pts + ts_us.saturating_sub(base) * 9 / 100) & PTS_MASK
    }

    /// Video PTS for `ts_us`; re-bases on a clock step (encoder restart,
    /// ring reattach) so the PTS stays monotonic.
    fn video_pts(&mut self, ts_us: u64) -> u64 {
        if ts_us < self.last_us || ts_us - self.last_us > MAX_STEP_US {
            self.base_us = Some(ts_us);
            self.base_pts = (self.last_pts + REBASE_STEP) & PTS_MASK;
        }
        self.last_us = ts_us;
        self.last_pts = self.pts_of(ts_us);
        self.last_pts
    }

    /// Appends the TS packets for `f`. Video must start at an I-frame.
    pub fn frame(&mut self, f: &Frame, out: &mut Vec<u8>) {
        if f.audio {
            self.audio_frame(f, out);
            return;
        }
        if self.base_us.is_none() {
            if !f.key {
                return;
            }
            self.base_us = Some(f.ts_us);
            self.last_us = f.ts_us;
        }
        if f.key {
            self.tables(out);
        }
        let pts = self.video_pts(f.ts_us);
        let mut cc = self.cc_video;
        let pes = pes(0xe0, pts, &f.data, f.data.len() <= MAX_PES_PAYLOAD);
        packets(out, PID_VIDEO, &mut cc, &pes, Some((pts * 300, f.key)));
        self.cc_video = cc;
    }

    fn audio_frame(&mut self, f: &Frame, out: &mut Vec<u8>) {
        if self.base_us.is_none() {
            return;
        }
        let Some(dur) = adts_duration_90k(&f.data) else { return };
        if !self.audio {
            // Audio showed up after the first PMT: announce it.
            self.audio = true;
            self.pmt_version = (self.pmt_version + 1) & 0x1f;
            self.tables(out);
        }
        let vid = self.pts_of(f.ts_us);
        let pts = match self.next_apts {
            Some(p) if p.abs_diff(vid) <= MAX_AUDIO_DRIFT => p,
            _ => vid,
        };
        self.next_apts = Some((pts + dur) & PTS_MASK);
        let pes = pes(0xc0, pts, &f.data[..f.data.len().min(MAX_PES_PAYLOAD)], true);
        let mut cc = self.cc_audio;
        packets(out, PID_AUDIO, &mut cc, &pes, None);
        self.cc_audio = cc;
    }

    fn tables(&mut self, out: &mut Vec<u8>) {
        // PAT: program 1 -> PMT PID.
        let pat = section(0x00, 1, 0, &[0x00, 0x01, 0xe0 | (PID_PMT >> 8) as u8, PID_PMT as u8]);
        let mut cc = self.cc_pat;
        packets(out, 0, &mut cc, &psi(&pat), None);
        self.cc_pat = cc;
        let mut body = vec![0xe0 | (PID_VIDEO >> 8) as u8, PID_VIDEO as u8, 0xf0, 0x00];
        body.extend_from_slice(&[if self.hevc { 0x24 } else { 0x1b }, 0xe0 | (PID_VIDEO >> 8) as u8, PID_VIDEO as u8, 0xf0, 0x00]);
        if self.audio {
            body.extend_from_slice(&[0x0f, 0xe0 | (PID_AUDIO >> 8) as u8, PID_AUDIO as u8, 0xf0, 0x00]);
        }
        let pmt = section(0x02, 1, self.pmt_version, &body);
        let mut cc = self.cc_pmt;
        packets(out, PID_PMT, &mut cc, &psi(&pmt), None);
        self.cc_pmt = cc;
    }
}

/// 90 kHz duration of one ADTS frame: 1024 samples per raw data block.
fn adts_duration_90k(b: &[u8]) -> Option<u64> {
    const RATES: [u64; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];
    if b.len() < 7 || b[0] != 0xff || b[1] & 0xf0 != 0xf0 {
        return None;
    }
    let rate = *RATES.get(((b[2] >> 2) & 0x0f) as usize)?;
    let blocks = (b[6] & 3) as u64 + 1;
    Some(blocks * 1024 * 90_000 / rate)
}

fn pts_bytes(pts: u64) -> [u8; 5] {
    [
        0x21 | ((pts >> 29) & 0x0e) as u8,
        (pts >> 22) as u8,
        0x01 | ((pts >> 14) & 0xfe) as u8,
        (pts >> 7) as u8,
        0x01 | ((pts << 1) & 0xfe) as u8,
    ]
}

/// PES with a PTS. `bounded`: set PES_packet_length (payload at most
/// `MAX_PES_PAYLOAD`); otherwise 0, which only video may use.
fn pes(stream_id: u8, pts: u64, payload: &[u8], bounded: bool) -> Vec<u8> {
    let len = if bounded { (payload.len() + 8).min(65535) as u16 } else { 0 };
    let mut v = Vec::with_capacity(payload.len() + 14);
    v.extend_from_slice(&[0, 0, 1, stream_id]);
    v.extend_from_slice(&len.to_be_bytes());
    v.extend_from_slice(&[0x80, 0x80, 5]);
    v.extend_from_slice(&pts_bytes(pts));
    v.extend_from_slice(payload);
    v
}

fn crc32(b: &[u8]) -> u32 {
    let mut c = 0xffff_ffffu32;
    for &x in b {
        c ^= (x as u32) << 24;
        for _ in 0..8 {
            c = if c & 0x8000_0000 != 0 { c << 1 ^ 0x04c1_1db7 } else { c << 1 };
        }
    }
    c
}

/// PSI section: table id, id (program number or TS id), version, body, CRC.
/// For the PMT the body starts with PCR_PID and program_info_length.
fn section(table: u8, id: u16, version: u8, body: &[u8]) -> Vec<u8> {
    let len = 5 + body.len() + 4;
    let mut v = vec![table, 0xb0 | (len >> 8) as u8, len as u8];
    v.extend_from_slice(&id.to_be_bytes());
    v.extend_from_slice(&[0xc1 | (version & 0x1f) << 1, 0, 0]);
    v.extend_from_slice(body);
    let c = crc32(&v);
    v.extend_from_slice(&c.to_be_bytes());
    v
}

/// Pointer field before a section.
fn psi(sec: &[u8]) -> Vec<u8> {
    let mut v = vec![0];
    v.extend_from_slice(sec);
    v
}

/// Splits `payload` into 188-byte packets on `pid`; `pcr` (27 MHz, and
/// whether this is a random access point) goes in the first packet. The last packet is padded with adaptation stuffing, so
/// the payload bytes are exactly `payload`.
fn packets(out: &mut Vec<u8>, pid: u16, cc: &mut u8, payload: &[u8], pcr: Option<(u64, bool)>) {
    let mut i = 0;
    let mut first = true;
    while i < payload.len() || first {
        // Adaptation field content after its length byte; None = no field.
        let mut af: Option<Vec<u8>> = None;
        if let (true, Some((pcr, rai))) = (first, pcr) {
            let (base, ext) = ((pcr / 300) & PTS_MASK, pcr % 300);
            af = Some(vec![
                if rai { 0x50 } else { 0x10 },
                (base >> 25) as u8,
                (base >> 17) as u8,
                (base >> 9) as u8,
                (base >> 1) as u8,
                ((base & 1) << 7) as u8 | 0x7e | (ext >> 8) as u8,
                ext as u8,
            ]);
        }
        let af_len = |af: &Option<Vec<u8>>| af.as_ref().map_or(0, |a| 1 + a.len());
        let left = payload.len() - i;
        let room = 184 - af_len(&af);
        if left < room {
            let stuff = room - left;
            match af.as_mut() {
                Some(a) => a.extend(std::iter::repeat_n(0xff, stuff)),
                // One stuffing byte is the length byte alone; more add a
                // flags byte and 0xff fill.
                None if stuff == 1 => af = Some(vec![]),
                None => {
                    let mut a = vec![0x00];
                    a.extend(std::iter::repeat_n(0xff, stuff - 2));
                    af = Some(a);
                }
            }
        }
        let n = left.min(184 - af_len(&af));
        out.push(0x47);
        out.push(if first { 0x40 } else { 0 } | ((pid >> 8) as u8 & 0x1f));
        out.push(pid as u8);
        out.push(if af.is_some() { 0x30 } else { 0x10 } | *cc);
        if let Some(a) = &af {
            out.push(a.len() as u8);
            out.extend_from_slice(a);
        }
        out.extend_from_slice(&payload[i..i + n]);
        *cc = (*cc + 1) & 0x0f;
        i += n;
        first = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const TS: usize = 188;

    fn vf(key: bool, ts_us: u64, n: usize) -> Frame {
        let mut data = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
        data.resize(n, 0x5a);
        Frame { key, hevc: false, audio: false, ts_us, data }
    }
    fn af(ts_us: u64) -> Frame {
        let mut data = vec![0xff, 0xf9, 0x60, 0x40, 0x1c, 0xdf, 0xfc];
        data.resize(230, 0x11);
        Frame { key: false, hevc: false, audio: true, ts_us, data }
    }

    /// Reassembles PES payloads per PID, checking every packet on the way.
    fn demux(ts: &[u8]) -> Vec<(u16, Vec<u8>)> {
        assert_eq!(ts.len() % TS, 0);
        let mut pes: Vec<(u16, Vec<u8>)> = Vec::new();
        let mut cc: std::collections::HashMap<u16, u8> = Default::default();
        for p in ts.chunks(TS) {
            assert_eq!(p[0], 0x47);
            let pid = ((p[1] as u16 & 0x1f) << 8) | p[2] as u16;
            let pusi = p[1] & 0x40 != 0;
            let c = p[3] & 0x0f;
            if let Some(prev) = cc.insert(pid, c) {
                assert_eq!(c, (prev + 1) & 0x0f, "continuity on {pid:#x}");
            }
            let mut at = 4;
            if p[3] & 0x20 != 0 {
                at += 1 + p[4] as usize;
            }
            assert!(at <= TS);
            if pusi {
                pes.push((pid, Vec::new()));
            }
            pes.last_mut().unwrap().1.extend_from_slice(&p[at..]);
        }
        pes
    }

    fn pts_of(pes: &[u8]) -> u64 {
        let b = &pes[9..14];
        ((b[0] as u64 >> 1) & 7) << 30 | (b[1] as u64) << 22 | ((b[2] as u64) >> 1) << 15 | (b[3] as u64) << 7 | (b[4] as u64) >> 1
    }

    #[test]
    fn crc_matches_mpeg2() {
        // CRC-32/MPEG-2 check value.
        assert_eq!(crc32(b"123456789"), 0x0376_e6e7);
    }

    #[test]
    fn video_frames_and_tables() {
        let mut m = TsMux::new(false, false);
        let mut out = vec![];
        m.frame(&vf(false, 0, 100), &mut out);
        assert!(out.is_empty(), "waits for an I-frame");
        m.frame(&vf(true, 1_000_000, 1000), &mut out);
        m.frame(&vf(false, 1_050_000, 183), &mut out);
        m.frame(&vf(false, 1_100_000, 184), &mut out);
        let d = demux(&out);
        let pids: Vec<u16> = d.iter().map(|p| p.0).collect();
        assert_eq!(pids, vec![0, PID_PMT, PID_VIDEO, PID_VIDEO, PID_VIDEO]);
        // PMT: H.264 stream on the video PID, no audio.
        let pmt = &d[1].1[1..];
        assert_eq!(&pmt[12..17], &[0x1b, 0xe1, 0x00, 0xf0, 0x00]);
        assert_eq!(((pmt[1] as usize & 0x0f) << 8) | pmt[2] as usize, 5 + 4 + 5 + 4);
        let sec_len = 3 + (((pmt[1] as usize & 0x0f) << 8) | pmt[2] as usize);
        assert_eq!(crc32(&pmt[..sec_len]), 0, "CRC over the section incl. CRC is 0");
        for (i, want) in [(2, 90_000), (3, 94_500), (4, 99_000)] {
            let p = &d[i].1;
            assert_eq!(&p[..4], &[0, 0, 1, 0xe0]);
            assert_eq!(pts_of(p), want);
            let len = u16::from_be_bytes([p[4], p[5]]) as usize;
            // Bounded, and stuffing never adds bytes to the PES.
            assert_eq!(p.len(), 6 + len);
        }
    }

    #[test]
    fn big_frames_go_unbounded() {
        let mut m = TsMux::new(true, false);
        let mut out = vec![];
        let f = vf(true, 5, 300_000);
        m.frame(&f, &mut out);
        let d = demux(&out);
        let parts: Vec<&Vec<u8>> = d.iter().filter(|p| p.0 == PID_VIDEO).map(|p| &p.1).collect();
        assert_eq!(parts.len(), 1, "one PES per frame");
        let p = parts[0];
        assert_eq!(u16::from_be_bytes([p[4], p[5]]), 0, "unbounded");
        assert_eq!(&p[14..], &f.data[..], "stuffing sits in adaptation fields, not the PES");
        let pmt = &d[1].1[1..];
        assert_eq!(pmt[12], 0x24, "H.265 stream type");
    }

    #[test]
    fn clock_steps_rebase_instead_of_freezing() {
        let mut m = TsMux::new(false, false);
        let mut out = vec![];
        m.frame(&vf(true, 50_000_000, 500), &mut out);
        m.frame(&vf(false, 50_040_000, 100), &mut out);
        // Encoder restart: the ring clock starts again lower.
        m.frame(&vf(true, 1_000, 500), &mut out);
        m.frame(&vf(false, 41_000, 100), &mut out);
        // Then a jump forward.
        m.frame(&vf(false, 900_000_000, 100), &mut out);
        let d = demux(&out);
        let v: Vec<u64> = d.iter().filter(|p| p.0 == PID_VIDEO).map(|p| pts_of(&p.1)).collect();
        assert_eq!(v, vec![90_000, 93_600, 97_200, 100_800, 104_400]);
        // I-frames carry the random access indicator, P-frames do not.
        let first_video: Vec<u8> = out.chunks(TS).filter(|p| p[1] & 0x40 != 0 && p[2] == 0x00 && p[1] & 0x1f == 1).map(|p| p[5]).collect();
        assert_eq!(first_video, vec![0x50, 0x10, 0x50, 0x10, 0x10]);
    }

    #[test]
    fn audio_follows_the_video_clock() {
        let mut m = TsMux::new(false, true);
        let mut out = vec![];
        m.frame(&af(0), &mut out);
        assert!(out.is_empty(), "no audio before video starts");
        m.frame(&vf(true, 1_000_000, 500), &mut out);
        m.frame(&af(1_000_000), &mut out);
        m.frame(&af(1_000_000), &mut out);
        // Far off the video clock: re-anchored.
        m.frame(&af(3_000_000), &mut out);
        let d = demux(&out);
        let a: Vec<u64> = d.iter().filter(|p| p.0 == PID_AUDIO).map(|p| pts_of(&p.1)).collect();
        // 1024 samples at 16 kHz = 5760 ticks.
        assert_eq!(a, vec![90_000, 95_760, 270_000]);
        let pmt = &d[1].1[1..];
        assert_eq!(&pmt[17..22], &[0x0f, 0xe1, 0x01, 0xf0, 0x00]);
    }

    #[test]
    fn late_audio_bumps_the_pmt() {
        let mut m = TsMux::new(false, false);
        let mut out = vec![];
        m.frame(&vf(true, 0, 500), &mut out);
        m.frame(&af(0), &mut out);
        let d = demux(&out);
        let pmts: Vec<&Vec<u8>> = d.iter().filter(|p| p.0 == PID_PMT).map(|p| &p.1).collect();
        assert_eq!(pmts.len(), 2);
        assert_eq!((pmts[1][6] >> 1) & 0x1f, 1, "version 1");
        assert_eq!(pmts[1][18], 0x0f);
    }

    #[test]
    fn every_payload_length_packs_exactly() {
        for n in 0..600 {
            let mut out = vec![];
            let mut cc = 0;
            let payload: Vec<u8> = (0..n).map(|i| i as u8).collect();
            packets(&mut out, 0x100, &mut cc, &payload, if n % 2 == 0 { Some((12345, n % 4 == 0)) } else { None });
            let d = demux(&out);
            assert_eq!(d.len(), 1);
            assert_eq!(&d[0].1[..n], &payload[..], "n={n}");
        }
    }
}
