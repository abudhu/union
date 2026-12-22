//! Bounded Media Foundation sample normalization for the offline reader.
//! Select HEVC's referenced PPS before creating the decoder. Parameter sets
//! are immutable thereafter; a change requires a new recording.
use union_core::codec_bench::{Codec, HEIGHT, MAX_FRAME, MAX_HEADER, WIDTH};

type Result<T, E = &'static str> = std::result::Result<T, E>;

fn take<'a>(bytes: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (head, tail) = bytes
        .split_at_checked(n)
        .ok_or("truncated NAL or configuration")?;
    *bytes = tail;
    Ok(head)
}
fn size(src: &mut &[u8], n: usize) -> Result<usize> {
    Ok(take(src, n)?
        .iter()
        .fold(0, |a, &b| (a << 8) | usize::from(b)))
}

fn annex_b<'a>(src: &'a [u8], mut accept: impl FnMut(&'a [u8]) -> Result<()>) -> Result<()> {
    let mut start = None;
    let mut zeros = 0;
    for (i, &b) in src.iter().enumerate() {
        if b == 1 && zeros >= 2 {
            if let Some(at) = start {
                accept(&src[at..i - zeros])?;
            } else if i != zeros {
                return Err("junk before start code");
            }
            start = Some(i + 1);
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    let at = start.ok_or("missing Annex B prefix")?;
    accept(&src[at..src.len() - zeros])
}

fn kind(codec: Codec, nal: &[u8]) -> Result<u8> {
    if nal.len() < 2 || nal[0] & 128 != 0 {
        return Err("bad NAL header");
    }
    if codec == Codec::H264 {
        let k = nal[0] & 31;
        if !(1..=23).contains(&k) {
            return Err("unsupported H.264 NAL");
        }
        Ok(k)
    } else {
        if nal.len() < 3 || nal[0] & 1 != 0 || nal[1] >> 3 != 0 || nal[1] & 7 == 0 {
            return Err("invalid or multilayer HEVC NAL");
        }
        Ok(nal[0] >> 1)
    }
}

// The first two HEVC PPS fields are ue(v) IDs (0..63 and 0..15).
// Slice headers have one flag, plus a second flag for IRAP, before the
// PPS ID. These bounded prefixes cannot span 16 consecutive zero bits,
// so no emulation-prevention removal or whole-slice allocation is needed.
fn prefix_id(payload: &[u8], offset: &mut usize, limit: u32) -> Result<u32> {
    let mut bit = || {
        let byte = payload
            .get(*offset / 8)
            .ok_or("truncated HEVC parameter ID")?;
        let v = (byte >> (7 - *offset % 8)) & 1;
        *offset += 1;
        Ok(u32::from(v))
    };
    let mut zeros = 0;
    while bit()? == 0 {
        zeros += 1;
        if zeros > 6 {
            return Err("oversized HEVC parameter ID");
        }
    }
    let mut code = 1;
    for _ in 0..zeros {
        code = (code << 1) | bit()?;
    }
    if code - 1 > limit {
        return Err("HEVC parameter ID out of range");
    }
    Ok(code - 1)
}

fn pps_ids(nal: &[u8]) -> Result<(u32, u32)> {
    let mut offset = 0;
    let payload = nal.get(2..).ok_or("missing HEVC PPS")?;
    Ok((
        prefix_id(payload, &mut offset, 63)?,
        prefix_id(payload, &mut offset, 15)?,
    ))
}

pub struct Stream {
    codec: Codec,
    pub sets: Vec<Vec<u8>>,
    length: Option<usize>,
    started: bool,
    active_pps: Option<u32>,
}

impl Stream {
    fn parameter(&mut self, nal: &[u8]) -> Result<bool> {
        let k = kind(self.codec, nal)?;
        let index = match (self.codec, k) {
            (Codec::H264, 7 | 8) => k - 7,
            (Codec::H264, _) => return Ok(false),
            (_, 32..=34) => k - 32,
            _ => return Ok(false),
        };
        if nal.len() > MAX_HEADER {
            return Err("oversized parameter set");
        }
        let old = &mut self.sets[usize::from(index)];
        if old.is_empty() {
            old.extend_from_slice(nal);
        } else if old != nal {
            return Err("changing parameter sets");
        }
        Ok(true)
    }

    fn group(&mut self, src: &mut &[u8], expected: u8, count: usize) -> Result<()> {
        if count > 64 {
            return Err("excessive configuration array");
        }
        for _ in 0..count {
            let n = size(src, 2)?;
            let nal = take(src, n)?;
            if kind(self.codec, nal)? != expected {
                return Err("wrong configuration NAL type");
            }
            self.parameter(nal)?;
        }
        Ok(())
    }

    pub fn new(codec: Codec, mut header: &[u8]) -> Result<Self> {
        let h264 = codec == Codec::H264;
        let mut s = Self {
            codec,
            sets: vec![vec![]; if h264 { 2 } else { 3 }],
            length: None,
            started: false,
            active_pps: None,
        };
        if header.is_empty() {
            return Ok(s);
        }
        if header[0] != 1 {
            annex_b(header, |nal| s.parameter(nal).map(|_| ()))?;
            return Ok(s);
        }
        let prefix = take(&mut header, if h264 { 6 } else { 23 })?;
        let length = usize::from(prefix[prefix.len() - 2] & 3) + 1;
        if length == 3 {
            return Err("reserved NAL length size");
        }
        s.length = Some(length);
        if h264 {
            s.group(&mut header, 7, (prefix[5] & 31) as usize)?;
            let count = size(&mut header, 1)?;
            s.group(&mut header, 8, count)?;
        } else {
            for _ in 0..prefix[22] {
                let k = take(&mut header, 1)?[0] & 63;
                let count = size(&mut header, 2)?;
                s.group(&mut header, k, count)?;
            }
        }
        if !header.is_empty() {
            return Err("unrecognized configuration extension");
        }
        Ok(s)
    }

    fn reference_pps(&mut self, id: u32, in_band: Option<&[u8]>) -> Result<()> {
        if let Some(active) = self.active_pps {
            return if active == id {
                Ok(())
            } else {
                Err("changed HEVC slice PPS ID")
            };
        }
        // Media Foundation can advertise a different, unused PPS in the
        // sequence header. Only a distinct ID before the first slice may
        // supersede it, and only if the slice actually references that ID.
        let configured = &mut self.sets[2];
        if let Some(nal) = in_band {
            let (candidate, _) = pps_ids(nal)?;
            if !configured.is_empty() && configured != nal && pps_ids(configured)?.0 == candidate {
                return Err("conflicting HEVC PPS for the same ID");
            }
            if candidate == id && configured != nal {
                configured.clear();
                configured.extend_from_slice(nal);
            }
        }
        if pps_ids(configured)?.0 != id {
            return Err("HEVC slice references an unknown PPS");
        }
        self.active_pps = Some(id);
        Ok(())
    }

    /// Normalize one picture into a reused 4-byte length-prefixed buffer.
    pub fn picture<'a>(&mut self, mut src: &'a [u8], dst: &mut Vec<u8>) -> Result<bool> {
        dst.clear();
        let mut count = 0;
        let mut key = None;
        let length = self.length;
        let mut in_band_pps = None;
        let mut accept = |nal: &'a [u8]| {
            count += 1;
            if count > 1024 {
                return Err("excessive NAL count");
            }
            let k = kind(self.codec, nal)?;
            if self.codec != Codec::H264 && k == 34 && !self.started && key.is_none() {
                if nal.len() > MAX_HEADER || in_band_pps.is_some_and(|previous| previous != nal) {
                    return Err("oversized or conflicting initial HEVC PPS");
                }
                in_band_pps = Some(nal);
                return Ok(());
            }
            if self.parameter(nal)? {
                return Ok(());
            }
            let slice = match (self.codec, k) {
                (Codec::H264, 1 | 5) => Some(k == 5),
                (Codec::H264, 6 | 9..=12) => None,
                (Codec::H264, _) => return Err("unexpected H.264 picture type"),
                (Codec::Hevc | Codec::Main10, 0..=9 | 16..=21) => Some((16..=21).contains(&k)),
                (_, 35..=40) => None,
                _ => return Err("unexpected HEVC picture type"),
            };
            if let Some(is_key) = slice {
                // AVC first_mb_in_slice == ue(0) starts with one; HEVC
                // first_slice_segment_in_pic_flag is the first payload bit.
                let header = if self.codec == Codec::H264 { 1 } else { 2 };
                if (nal[header] & 0x80 != 0) != key.is_none() {
                    return Err("expected one picture beginning with its first slice");
                }
                if key.is_some_and(|prior| prior != is_key) {
                    return Err("mixed random access and predicted slices");
                }
                if self.codec != Codec::H264 {
                    let mut offset = if is_key { 2 } else { 1 };
                    let id = prefix_id(&nal[2..], &mut offset, 63)?;
                    self.reference_pps(id, in_band_pps)?;
                }
                key = Some(is_key);
            }
            if dst.len() + nal.len() + 4 > MAX_FRAME {
                return Err("normalized AU too large");
            }
            dst.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            dst.extend_from_slice(nal);
            Ok(())
        };
        if let Some(n) = length {
            while !src.is_empty() {
                let len = size(&mut src, n)?;
                accept(take(&mut src, len)?)?;
            }
        } else {
            annex_b(src, accept)?;
        }
        let key = key.ok_or("no coded picture")?;
        if !self.started {
            if !key || self.sets.iter().any(Vec::is_empty) {
                return Err("first picture lacks a random access point or parameter sets");
            }
            if self.codec == Codec::H264 {
                use union_core::video::{CodecConfig, ColorMatrix, ColorRange, ConfigMeta};
                let config = CodecConfig::new(
                    ConfigMeta {
                        generation: 1,
                        config_id: 1,
                        width: WIDTH as u16,
                        height: HEIGHT as u16,
                        matrix: ColorMatrix::Bt709,
                        range: ColorRange::Limited,
                    },
                    &self.sets[0],
                    &self.sets[1],
                )
                .map_err(|_| "invalid AVC SPS/PPS")?;
                union_client_macos::h264::StreamParameters::validate(config).map_err(
                    |_| "expected live-compatible AVC Baseline parameters and dimensions",
                )?;
            } else {
                let sps_id = hevc_dimensions(self.codec, &self.sets[1])?;
                if pps_ids(&self.sets[2])?.1 != sps_id {
                    return Err("HEVC PPS references an unknown SPS");
                }
            }
            self.started = true;
        }
        Ok(key)
    }
}

// HEVC 7.3.2.2.1: validate the emitted SPS, not merely the requested
// profile or the decoded pixel format, which VT can convert automatically.
fn hevc_dimensions(codec: Codec, sps: &[u8]) -> Result<u32> {
    let mut rbsp = Vec::with_capacity(sps.len());
    let mut zeros = 0;
    for &b in &sps[2..] {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        rbsp.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    let mut pos = 0;
    let mut read = |count: usize| -> Result<u32> {
        let mut v = 0u32;
        for _ in 0..count {
            let b = rbsp.get(pos / 8).ok_or("truncated HEVC SPS")?;
            v = (v << 1) | u32::from((b >> (7 - pos % 8)) & 1);
            pos += 1;
        }
        Ok(v)
    };
    read(4)?;
    let layers = read(3)? as usize;
    if layers > 6 {
        return Err("invalid HEVC sublayer count");
    }
    read(1)?;
    let profile = read(8)? & 31;
    if profile != if codec == Codec::Main10 { 2 } else { 1 } {
        return Err("unexpected emitted HEVC profile");
    }
    read(88)?;
    if layers > 0 {
        let mut extra = 0;
        for _ in 0..layers {
            extra += read(1)? * 88 + read(1)? * 8;
        }
        read((8 - layers) * 2 + extra as usize)?;
    }
    fn ue(read: &mut impl FnMut(usize) -> Result<u32>) -> Result<u32> {
        let mut n = 0;
        while read(1)? == 0 {
            n += 1;
            if n > 16 {
                return Err("oversized HEVC SPS field");
            }
        }
        Ok((1 << n) - 1 + read(n)?)
    }
    let sps_id = ue(&mut read)?;
    if sps_id > 15 || ue(&mut read)? != 1 {
        return Err("expected 4:2:0 HEVC");
    }
    let (width, height) = (ue(&mut read)?, ue(&mut read)?);
    // Both dimensions are multiples of 64, no coded padding required.
    if read(1)? != 0 {
        return Err("unexpected HEVC conformance crop");
    }
    if (width as usize, height as usize) != (WIDTH, HEIGHT) {
        return Err("wrong HEVC dimensions");
    }
    let expected = if codec == Codec::Main10 { 2 } else { 0 };
    if ue(&mut read)? != expected || ue(&mut read)? != expected {
        return Err("wrong HEVC component depth");
    }
    Ok(sps_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_partial_picture_or_unknown_layout_reaches_video_toolbox() {
        for codec in [Codec::Hevc, Codec::H264, Codec::Main10] {
            for raw in [
                &[][..],
                &[0, 0, 1],
                &[4, 0, 0, 1, 38, 1, 128],
                &[0, 0, 1, 38, 1, 128],
                &[0, 0, 1, 101, 128],
            ] {
                let mut stream = Stream::new(codec, &[]).unwrap();
                assert!(stream.picture(raw, &mut Vec::new()).is_err());
            }
            for n in 1..6 {
                assert!(Stream::new(codec, &[1; 6][..n]).is_err());
            }
        }
    }

    #[test]
    fn continuation_slices_cannot_start_or_duplicate_a_picture() {
        for (codec, first, tail) in [
            (
                Codec::Hevc,
                &[0, 0, 1, 2, 1, 0xc3][..],
                &[0, 0, 1, 2, 1, 0x42][..],
            ),
            (
                Codec::H264,
                &[0, 0, 1, 0x41, 0x83][..],
                &[0, 0, 1, 0x41, 0x42][..],
            ),
        ] {
            let mut s = Stream::new(codec, &[]).unwrap();
            s.started = true;
            if codec == Codec::Hevc {
                s.active_pps = Some(0);
            }
            let mut dst = Vec::new();
            assert!(s.picture(tail, &mut dst).is_err());
            assert!(s.picture(&[first, first].concat(), &mut dst).is_err());
            assert!(!s.picture(&[first, tail].concat(), &mut dst).unwrap());
        }
    }

    #[test]
    fn first_slice_selects_a_distinct_in_band_pps_then_locks_the_decoder_config() {
        // ue(5),ue(0) in metadata; ue(0),ue(0) in the access unit.
        let metadata = [0, 0, 1, 68, 1, 0x34];
        let mut s = Stream::new(Codec::Hevc, &metadata).unwrap();
        let in_band = [68, 1, 0xc0];
        s.reference_pps(0, Some(&in_band)).unwrap();
        assert_eq!(s.sets[2], in_band);
        assert!(s.reference_pps(5, None).is_err());
        assert!(s.parameter(&metadata[3..]).is_err());
        let mut s = Stream::new(Codec::Hevc, &metadata).unwrap();
        s.reference_pps(5, Some(&in_band)).unwrap();
        assert_eq!(s.sets[2], metadata[3..]);
    }

    #[test]
    fn invalid_pps_references_never_select_a_decoder_config() {
        for (id, pps) in [
            (1, &[68, 1, 0xc0][..]),
            (5, &[68, 1, 0x35]),
            (0, &[68, 1, 0]),
            (0, &[68, 1, 0x02, 0x08]),
        ] {
            let mut s = Stream::new(Codec::Hevc, &[0, 0, 1, 68, 1, 0x34]).unwrap();
            assert!(s.reference_pps(id, Some(pps)).is_err());
            assert_eq!(s.active_pps, None);
        }
    }

    #[test]
    fn explicit_nal_lengths_do_not_fall_back_to_annex_b_or_accept_changed_headers() {
        let mut config = vec![0; 23];
        config[0] = 1;
        config[21] = 3;
        config[22] = 1;
        config.extend_from_slice(&[32, 0, 1, 0, 3, 64, 1, 128]);
        let mut s = Stream::new(Codec::Hevc, &config).unwrap();
        assert_eq!(s.sets[0], [64, 1, 128]);
        assert!(s.parameter(&[64, 1, 127]).is_err());
        assert_eq!(
            s.picture(&[0, 0, 0, 1, 38, 1, 128], &mut Vec::new()),
            Err("bad NAL header")
        );
        config.pop();
        assert!(Stream::new(Codec::Hevc, &config).is_err());
        let config = [
            1, 66, 0, 50, 255, 225, 0, 4, 103, 66, 0, 50, 1, 0, 2, 104, 128,
        ];
        let s = Stream::new(Codec::H264, &config).unwrap();
        assert_eq!(s.sets[1], [104, 128]);
        assert!(Stream::new(Codec::H264, &config[..config.len() - 1]).is_err());
    }
}
