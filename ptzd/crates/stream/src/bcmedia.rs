//! Reolink BcMedia records as `device` writes them into the stream rings.
//! Layout per neolink `crates/core/src/bcmedia/de.rs`, checked against the
//! rings on the camera (docs/stream.md §2). Every read is bounds-checked: a
//! panic here would abort ptzd (release profile is panic = "abort").

/// What one record is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// I- or P-frame; `payload` is Annex-B H.264 (or H.265 when `hevc`).
    Video { key: bool, hevc: bool, ts_us: u64, payload_at: usize, payload_len: usize },
    /// "05wb": AAC in ADTS frames, no timestamp (checked on the camera:
    /// ADTS AAC-LC 16 kHz mono, one frame per record).
    Aac { payload_at: usize, payload_len: usize },
    /// ADPCM audio or info record: skipped.
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rec {
    pub kind: Kind,
    /// Whole record including padding.
    pub len: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bad {
    /// Fewer bytes than the header needs (or than the record claims).
    Short,
    Tag,
    Size,
    StartCode,
}

pub const VIDEO_HDR: usize = 24;
const MAX_PAYLOAD: usize = 4 << 20;
const MAX_ADD_HDR: usize = 1024;

fn u16_at(b: &[u8], o: usize) -> Option<usize> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?) as usize)
}
fn u32_at(b: &[u8], o: usize) -> Option<usize> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?) as usize)
}
fn pad8(n: usize) -> usize {
    (8 - n % 8) % 8
}

/// Parses the record header at the start of `b`. `b` holds at least the
/// header (24 bytes for video); the payload need not be in `b`, only `avail`
/// says how many bytes the record may span.
pub fn parse(b: &[u8], avail: usize) -> Result<Rec, Bad> {
    let tag = b.get(0..4).ok_or(Bad::Short)?;
    let digit = |c: u8| c.is_ascii_digit();
    let rec = if digit(tag[0]) && (tag[1] == b'0' || tag[1] == b'1') && &tag[2..4] == b"dc" {
        let codec = b.get(4..8).ok_or(Bad::Short)?;
        if codec != b"H264" && codec != b"H265" {
            return Err(Bad::Tag);
        }
        let plen = u32_at(b, 8).ok_or(Bad::Short)?;
        let add = u32_at(b, 12).ok_or(Bad::Short)?;
        let lo = u32_at(b, 16).ok_or(Bad::Short)? as u64;
        let hi = u32_at(b, 20).ok_or(Bad::Short)? as u64;
        if !(5..=MAX_PAYLOAD).contains(&plen) || add > MAX_ADD_HDR || !add.is_multiple_of(4) {
            return Err(Bad::Size);
        }
        let at = VIDEO_HDR + add;
        Rec {
            kind: Kind::Video { key: tag[1] == b'0', hevc: codec == b"H265", ts_us: hi << 32 | lo, payload_at: at, payload_len: plen },
            len: at + plen + pad8(plen),
        }
    } else if digit(tag[0]) && digit(tag[1]) && &tag[2..4] == b"wb" {
        let n = u16_at(b, 4).ok_or(Bad::Short)?;
        let kind = if &tag[0..2] == b"05" && n >= 7 { Kind::Aac { payload_at: 8, payload_len: n } } else { Kind::Other };
        Rec { kind, len: 8 + n + pad8(n) }
    } else if tag == b"1001" || tag == b"2001" {
        let n = u32_at(b, 4).ok_or(Bad::Short)?;
        if !(8..=256).contains(&n) {
            return Err(Bad::Size);
        }
        Rec { kind: Kind::Other, len: n + pad8(n) }
    } else {
        return Err(Bad::Tag);
    };
    if rec.len > avail {
        return Err(Bad::Short);
    }
    Ok(rec)
}

/// The start of an I-frame record header ("C0dc").
pub fn is_key_tag(b: &[u8]) -> bool {
    b.len() >= 4 && b[0].is_ascii_digit() && b[1] == b'0' && &b[2..4] == b"dc"
}

/// ADTS sync word at the beginning of an AAC payload.
pub fn starts_adts(p: &[u8]) -> bool {
    p.len() >= 7 && p[0] == 0xff && p[1] & 0xf0 == 0xf0
}

/// Annex-B start code at the beginning of a payload.
pub fn starts_annexb(p: &[u8]) -> bool {
    p.starts_with(&[0, 0, 0, 1]) || p.starts_with(&[0, 0, 1])
}

#[cfg(test)]
pub(crate) fn video(key: bool, ts_us: u64, add: usize, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(if key { b"00dc" } else { b"01dc" });
    v.extend_from_slice(b"H264");
    v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    v.extend_from_slice(&(add as u32).to_le_bytes());
    v.extend_from_slice(&ts_us.to_le_bytes());
    v.extend(std::iter::repeat_n(0xaa, add));
    v.extend_from_slice(payload);
    v.extend(std::iter::repeat_n(0, pad8(payload.len())));
    v
}

#[cfg(test)]
pub(crate) fn audio(n: usize) -> Vec<u8> {
    // ADPCM: skipped by the follower.
    let mut v = b"01wb".to_vec();
    v.extend_from_slice(&(n as u16).to_le_bytes());
    v.extend_from_slice(&(n as u16).to_le_bytes());
    v.extend(std::iter::repeat_n(0x55, n + pad8(n)));
    v
}

/// "05wb" record with one ADTS frame of `n` bytes (header included), as on
/// the camera: AAC-LC, 16 kHz, mono.
#[cfg(test)]
pub(crate) fn aac(n: usize) -> Vec<u8> {
    let mut v = b"05wb".to_vec();
    v.extend_from_slice(&(n as u16).to_le_bytes());
    v.extend_from_slice(&(n as u16).to_le_bytes());
    let mut f = vec![0xff, 0xf9, 0x60, 0x40, 0, 0x1f, 0xfc];
    f[3] |= ((n >> 11) & 3) as u8;
    f[4] = (n >> 3) as u8;
    f[5] |= ((n & 7) << 5) as u8;
    f.resize(n, 0x21);
    v.extend_from_slice(&f);
    v.extend(std::iter::repeat_n(0, pad8(n)));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_p_frame_header() {
        // First 0x58 bytes of the P-frame at 0x275330 in the wide sub ring.
        let h = [
            0x30, 0x31, 0x64, 0x63, 0x48, 0x32, 0x36, 0x34, 0x21, 0, 0, 0, 0x40, 0, 0, 0, //
            0x9c, 0xec, 0xda, 0xc2, 0x3a, 0, 0, 0,
        ];
        let r = parse(&h, 1 << 20).unwrap();
        assert_eq!(r.len, 128);
        assert_eq!(r.kind, Kind::Video { key: false, hevc: false, ts_us: 0x3a_c2da_ec9c, payload_at: 0x58, payload_len: 0x21 });
    }

    #[test]
    fn audio_and_info_records() {
        let a = audio(0x120);
        assert_eq!(parse(&a, a.len()).unwrap(), Rec { kind: Kind::Other, len: 0x128 });
        // Camera "05wb" header: e6 00 e6 00, then ADTS.
        let a = aac(0xe6);
        assert_eq!(parse(&a, a.len()).unwrap(), Rec { kind: Kind::Aac { payload_at: 8, payload_len: 0xe6 }, len: 0xf0 });
        assert!(starts_adts(&a[8..]));
        let mut i = b"1001".to_vec();
        i.extend_from_slice(&32u32.to_le_bytes());
        assert_eq!(parse(&i, 64).unwrap().len, 32);
    }

    #[test]
    fn rejects() {
        let v = video(true, 1, 72, &[0, 0, 0, 1, 0x67, 1, 2]);
        assert_eq!(parse(&v, v.len() - 1), Err(Bad::Short));
        assert_eq!(parse(b"xxxxH264", 99), Err(Bad::Tag));
        assert_eq!(parse(b"00dcMJPG", 99), Err(Bad::Tag));
        let mut big = v.clone();
        big[8..12].copy_from_slice(&(64u32 << 20).to_le_bytes());
        assert_eq!(parse(&big, usize::MAX), Err(Bad::Size));
        assert_eq!(parse(b"00", 99), Err(Bad::Short));
        assert!(starts_annexb(&[0, 0, 1, 9]) && !starts_annexb(&[0, 1, 1]));
    }
}
