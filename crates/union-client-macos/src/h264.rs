//! A deliberately bounded probe subset: progressive 8-bit 4:2:0 H.264,
//! one SPS/PPS at a time, no B pictures or FMO. Not a general media demuxer.
use union_core::video::{
    AccessUnit as WireAccessUnit, CodecConfig, ColorMatrix, ColorRange, VideoCodec,
};

pub const MAX_NAL: usize = 4 * 1024 * 1024;
pub const MAX_PARAMETER_SET: usize = 4096;
pub const MAX_FILE: usize = 64 * 1024 * 1024;
const MAX_UNITS: usize = 4096;

pub fn split_annex_b(bytes: &[u8]) -> Result<Vec<&[u8]>, String> {
    if bytes.is_empty() || bytes.len() > MAX_FILE {
        return Err("empty or oversized Annex B input".into());
    }
    let mut starts = Vec::new();
    let mut zeros = 0;
    for (i, &b) in bytes.iter().enumerate() {
        if b == 1 && zeros >= 2 {
            starts.push((i - zeros, i + 1));
            if starts.len() > MAX_UNITS * 8 {
                return Err("too many NALs".into());
            }
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    if starts.is_empty() || bytes[..starts[0].0].iter().any(|&b| b != 0) {
        return Err("missing Annex B prefix or leading junk".into());
    }
    let mut nals = Vec::with_capacity(starts.len());
    for (i, &(_, start)) in starts.iter().enumerate() {
        let mut end = starts.get(i + 1).map_or(bytes.len(), |s| s.0);
        while end > start && bytes[end - 1] == 0 {
            end -= 1;
        }
        let nal = &bytes[start..end];
        check_nal(nal)?;
        nals.push(nal);
    }
    Ok(nals)
}
fn check_nal(nal: &[u8]) -> Result<(), String> {
    if nal.len() < 2 || nal.len() > MAX_NAL || nal[0] & 0x80 != 0 || nal[0] & 31 == 0 {
        return Err("empty, truncated, oversized or forbidden NAL".into());
    }
    Ok(())
}
pub fn avcc(nals: &[&[u8]]) -> Result<Vec<u8>, String> {
    if nals.is_empty() {
        return Err("empty access unit".into());
    }
    let mut out = Vec::new();
    for &nal in nals {
        check_nal(nal)?;
        if out.len() + 4 + nal.len() > MAX_NAL {
            return Err("access unit exceeds 4 MiB".into());
        }
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
    Ok(out)
}

struct Bits {
    bytes: Vec<u8>,
    at: usize,
}
impl Bits {
    fn new(nal: &[u8]) -> Result<Self, String> {
        check_nal(nal)?;
        let mut bytes = Vec::with_capacity(nal.len());
        let mut zeros = 0;
        for (i, &b) in nal[1..].iter().enumerate() {
            if zeros >= 2 && b == 3 {
                if nal.get(i + 2).is_none_or(|&b| b > 3) {
                    return Err("bad emulation prevention".into());
                }
                zeros = 0;
                continue;
            }
            bytes.push(b);
            zeros = if b == 0 { zeros + 1 } else { 0 };
        }
        Ok(Self { bytes, at: 0 })
    }
    fn n(&mut self, n: usize) -> Result<u32, String> {
        if n > 32 || self.at + n > self.bytes.len() * 8 {
            return Err("truncated RBSP".into());
        }
        let mut v = 0;
        for _ in 0..n {
            v = (v << 1) | u32::from((self.bytes[self.at / 8] >> (7 - self.at % 8)) & 1);
            self.at += 1;
        }
        Ok(v)
    }
    fn ue(&mut self, max: u32) -> Result<u32, String> {
        let mut zeros = 0;
        while self.n(1)? == 0 {
            zeros += 1;
            if zeros > 30 {
                return Err("Exp-Golomb overflow".into());
            }
        }
        let v = ((1u32 << zeros) - 1) + self.n(zeros)?;
        if v > max {
            return Err("H.264 field out of bounds".into());
        }
        Ok(v)
    }
    fn trailing_only(&self) -> bool {
        let remaining = self.bytes.len() * 8 - self.at;
        remaining > 0
            && remaining <= 8
            && (0..remaining).all(|offset| {
                let at = self.at + offset;
                let bit = (self.bytes[at / 8] >> (7 - at % 8)) & 1;
                bit == u8::from(offset == 0)
            })
    }
    fn finish(&mut self) -> Result<(), String> {
        if !self.trailing_only() {
            return Err("invalid or missing RBSP trailing bits".into());
        }
        self.at = self.bytes.len() * 8;
        Ok(())
    }
    fn hrd(&mut self) -> Result<(), String> {
        let count = self.ue(31)? + 1;
        self.n(4)?;
        self.n(4)?;
        for _ in 0..count {
            self.ue(1 << 30)?;
            self.ue(1 << 30)?;
            self.n(1)?;
        }
        self.n(5)?;
        self.n(5)?;
        self.n(5)?;
        self.n(5)?;
        Ok(())
    }
    fn vui(&mut self) -> Result<VuiColor, String> {
        let mut color = VuiColor::default();
        if self.n(1)? != 0 && self.n(8)? == 255 {
            self.n(16)?;
            self.n(16)?;
        }
        if self.n(1)? != 0 {
            self.n(1)?;
        }
        if self.n(1)? != 0 {
            self.n(3)?;
            color.full_range = self.n(1)? != 0;
            if self.n(1)? != 0 {
                color.description = Some([self.n(8)?, self.n(8)?, self.n(8)?]);
            }
        }
        if self.n(1)? != 0 {
            self.ue(5)?;
            self.ue(5)?;
        }
        if self.n(1)? != 0 {
            let units = self.n(32)?;
            let scale = self.n(32)?;
            if units == 0 || scale == 0 {
                return Err("invalid VUI timing".into());
            }
            self.n(1)?;
        }
        let nal_hrd = self.n(1)? != 0;
        if nal_hrd {
            self.hrd()?;
        }
        let vcl_hrd = self.n(1)? != 0;
        if vcl_hrd {
            self.hrd()?;
        }
        if nal_hrd || vcl_hrd {
            self.n(1)?;
        }
        self.n(1)?;
        if self.n(1)? != 0 {
            self.n(1)?;
            for _ in 0..4 {
                self.ue(16)?;
            }
            self.ue(16)?;
            self.ue(16)?;
        }
        Ok(color)
    }
    fn se(&mut self) -> Result<i32, String> {
        let n = self.ue(65535)?;
        Ok(if n.is_multiple_of(2) {
            -(n as i32 / 2)
        } else {
            (n as i32 + 1) / 2
        })
    }
}
#[derive(Clone, Copy, Debug, Default)]
struct VuiColor {
    full_range: bool,
    // Color primaries, transfer characteristics, matrix coefficients, in VUI order.
    description: Option<[u32; 3]>,
}

#[derive(Clone, Copy, Debug, Default)]
enum PictureOrder {
    Lsb(usize),
    Delta {
        always_zero: bool,
    },
    #[default]
    Implicit,
}

#[derive(Clone, Copy, Debug, Default)]
struct PictureSyntax {
    baseline: bool,
    frame_num_bits: usize,
    mb_count: u32,
    poc: PictureOrder,
    bottom_delta: bool,
    color: VuiColor,
}

#[derive(Clone, Debug, Default)]
pub struct Parameters {
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pps_id: u32,
    syntax: PictureSyntax,
}
impl Parameters {
    pub fn update(&mut self, sps: &[u8], pps: &[u8]) -> Result<u64, String> {
        if sps.len() > MAX_PARAMETER_SET
            || pps.len() > MAX_PARAMETER_SET
            || sps.first().map(|b| b & 31) != Some(7)
            || pps.first().map(|b| b & 31) != Some(8)
        {
            return Err("invalid SPS/PPS type or size".into());
        }
        let mut s = Bits::new(sps)?;
        let profile = s.n(8)?;
        let constraints = s.n(8)?;
        let level = s.n(8)?;
        let sps_id = s.ue(31)?;
        match profile {
            66 | 77 | 88 => (),
            100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135 => {
                if s.ue(3)? != 1 || s.ue(6)? != 0 || s.ue(6)? != 0 {
                    return Err("only 8-bit 4:2:0 supported".into());
                }
                s.n(1)?;
                if s.n(1)? != 0 {
                    return Err("scaling matrices not supported by probe".into());
                }
            }
            _ => return Err("unsupported H.264 profile".into()),
        }
        let frame_num_bits = (s.ue(12)? + 4) as usize;
        let poc = match s.ue(2)? {
            0 => PictureOrder::Lsb((s.ue(12)? + 4) as usize),
            1 => {
                let always_zero = s.n(1)? != 0;
                s.se()?;
                s.se()?;
                let n = s.ue(255)?;
                for _ in 0..n {
                    s.se()?;
                }
                PictureOrder::Delta { always_zero }
            }
            _ => PictureOrder::Implicit,
        };
        s.ue(16)?;
        s.n(1)?;
        let mw = s.ue(239)? + 1;
        let mh = s.ue(134)? + 1;
        if s.n(1)? != 1 {
            return Err("interlaced H.264 not supported".into());
        }
        s.n(1)?;
        let (mut width, mut height) = (mw * 16, mh * 16);
        if s.n(1)? != 0 {
            let left = s.ue(1920)?;
            let right = s.ue(1920)?;
            let top = s.ue(1080)?;
            let bottom = s.ue(1080)?;
            width = width
                .checked_sub((left + right) * 2)
                .ok_or("invalid crop")?;
            height = height
                .checked_sub((top + bottom) * 2)
                .ok_or("invalid crop")?;
        }
        let color = if s.n(1)? != 0 {
            s.vui()?
        } else {
            VuiColor::default()
        };
        s.finish()?;
        if width == 0 || height == 0 || width > 3840 || height > 2160 {
            return Err("dimensions out of bounds".into());
        }
        let mut p = Bits::new(pps)?;
        let pps_id = p.ue(255)?;
        if p.ue(31)? != sps_id {
            return Err("PPS references a different SPS".into());
        }
        let entropy_coding = p.n(1)? != 0;
        let bottom_delta = p.n(1)? != 0;
        if p.ue(7)? != 0 {
            return Err("FMO not supported".into());
        }
        p.ue(31)?;
        p.ue(31)?;
        let weighted_pred = p.n(1)? != 0;
        let weighted_bipred = p.n(2)?;
        let qp = p.se()?;
        let qs = p.se()?;
        let chroma_qp = p.se()?;
        p.n(1)?;
        p.n(1)?;
        let redundant = p.n(1)? != 0;
        let has_extension = !p.trailing_only();
        if has_extension {
            p.n(1)?; // transform_8x8_mode_flag
            if p.n(1)? != 0 {
                return Err("PPS scaling matrices unsupported".into());
            }
            p.se()?;
        }
        p.finish()?;
        if self.sps != sps || self.pps != pps {
            self.generation = self
                .generation
                .checked_add(1)
                .ok_or("generation overflow")?;
            self.sps = sps.to_vec();
            self.pps = pps.to_vec();
            self.width = width;
            self.height = height;
            self.pps_id = pps_id;
            self.syntax = PictureSyntax {
                baseline: profile == 66
                    && constraints & 3 == 0
                    && matches!(
                        level,
                        10 | 11
                            | 12
                            | 13
                            | 20
                            | 21
                            | 22
                            | 30
                            | 31
                            | 32
                            | 40
                            | 41
                            | 42
                            | 50
                            | 51
                            | 52
                            | 60
                            | 61
                            | 62
                    )
                    && !entropy_coding
                    && !weighted_pred
                    && weighted_bipred == 0
                    && (-26..=25).contains(&qp)
                    && (-26..=25).contains(&qs)
                    && (-12..=12).contains(&chroma_qp)
                    && !redundant
                    && !has_extension,
                frame_num_bits,
                mb_count: mw * mh,
                poc,
                bottom_delta,
                color,
            };
        }
        Ok(self.generation)
    }
}
fn slice_prefix(b: &mut Bits) -> Result<(u32, u32, u32), String> {
    Ok((b.ue(32400)?, b.ue(9)? % 5, b.ue(255)?))
}

/// Negotiated B3 subset, intentionally narrower than the finite file probe.
/// Baseline (including Constrained Baseline), progressive 8-bit 4:2:0,
/// limited range and BT.709 only. Absent/unspecified VUI color descriptions
/// use the declared wire matrix; any conflicting explicit SPS color fails.
/// This admits compressed YUV, not a color-managed RGB presentation path.
pub struct StreamParameters(Parameters);

impl StreamParameters {
    pub fn validate(config: CodecConfig<'_>) -> Result<Self, String> {
        if config.codec() != VideoCodec::H264 {
            return Err("expected H.264 configuration".into());
        }
        let mut p = Parameters::default();
        p.update(config.sps(), config.pps())?;
        let meta = config.meta();
        if (p.width, p.height) != (u32::from(meta.width), u32::from(meta.height)) {
            return Err("declared dimensions disagree with cropped SPS dimensions".into());
        }
        if !p.syntax.baseline {
            return Err("stream requires supported Baseline/Constrained Baseline SPS/PPS".into());
        }
        let color = p.syntax.color;
        if meta.range != ColorRange::Limited
            || meta.matrix != ColorMatrix::Bt709
            || color.full_range
            || color
                .description
                .is_some_and(|codes| codes.iter().any(|code| !matches!(code, 1 | 2)))
        {
            return Err(
                "stream requires limited range and BT.709 without conflicting SPS color".into(),
            );
        }
        Ok(Self(p))
    }

    pub fn parameters(&self) -> &Parameters {
        &self.0
    }

    /// Check the slice prefix and primary picture identifiers (H.264
    /// 7.4.1.2.4) across the core-validated AVCC NALs. Macroblock decoding
    /// and reference-picture reconstruction are left to VideoToolbox. On
    /// success the Boolean is the picture's `nal_ref_idc != 0` status.
    pub fn check_picture(&self, au: WireAccessUnit<'_>) -> Result<bool, String> {
        if au.codec() != VideoCodec::H264 {
            return Err("expected H.264 access unit".into());
        }
        let p = &self.0;
        let mut bytes = au.avcc();
        let mut previous = None;
        while let Some((length, rest)) = bytes.split_first_chunk::<4>() {
            // AccessUnit has already checked these lengths and NAL types.
            let (nal, tail) = rest.split_at(u32::from_be_bytes(*length) as usize);
            bytes = tail;
            let kind = nal[0] & 31;
            if !matches!(kind, 1 | 5) {
                // After a VCL NAL, SEI begins the next AU (H.264 7.4.1.2.3).
                if kind == 6 && previous.is_some() {
                    return Err("SEI must precede the first VCL NAL of an access unit".into());
                }
                continue;
            }
            let idr = kind == 5;
            let mut b = Bits::new(nal)?;
            let (first, slice_type, pps) = slice_prefix(&mut b)?;
            if first >= p.syntax.mb_count
                || pps != p.pps_id
                || !matches!(slice_type, 0 | 2)
                || (idr && slice_type != 2)
            {
                return Err("unsupported slice type, PPS or macroblock index".into());
            }
            let frame = b.n(p.syntax.frame_num_bits)?;
            if idr && frame != 0 {
                return Err("IDR frame_num must be zero".into());
            }
            let idr_id = if idr { Some(b.ue(65535)?) } else { None };
            let order = match p.syntax.poc {
                PictureOrder::Lsb(bits) => (
                    b.n(bits)? as i32,
                    if p.syntax.bottom_delta { b.se()? } else { 0 },
                ),
                PictureOrder::Delta { always_zero: false } => {
                    (b.se()?, if p.syntax.bottom_delta { b.se()? } else { 0 })
                }
                _ => (0, 0),
            };
            let identity = (frame, idr_id, order, nal[0] & 0x60 != 0);
            if previous.map_or(first != 0, |(last, prior)| {
                first <= last || identity != prior
            }) {
                return Err("AVCC sample must contain one ordered primary picture".into());
            }
            previous = Some((first, identity));
        }
        previous
            .map(|(_, (_, _, _, reference))| reference)
            .ok_or_else(|| "no coded primary picture".into())
    }
}

#[derive(Debug)]
pub struct AccessUnit {
    pub avcc: Vec<u8>,
    pub parameters: Parameters,
    pub idr: bool,
}
pub fn access_units(bytes: &[u8]) -> Result<Vec<AccessUnit>, String> {
    let nals = split_annex_b(bytes)?;
    let mut sps = &[][..];
    let mut pps = &[][..];
    let mut parameters = Parameters::default();
    let mut units = Vec::new();
    let mut slices = Vec::new();
    let mut idr = false;
    let mut generation_started = 0;
    fn finish(
        units: &mut Vec<AccessUnit>,
        slices: &mut Vec<&[u8]>,
        p: &Parameters,
        idr: bool,
    ) -> Result<(), String> {
        if !slices.is_empty() {
            if units.len() >= MAX_UNITS {
                return Err("too many access units".into());
            }
            units.push(AccessUnit {
                avcc: avcc(slices)?,
                parameters: p.clone(),
                idr,
            });
            slices.clear();
        }
        Ok(())
    }
    for nal in nals {
        match nal[0] & 31 {
            7..=11 => {
                finish(&mut units, &mut slices, &parameters, idr)?;
                if nal[0] & 31 == 7 {
                    sps = nal;
                }
                if nal[0] & 31 == 8 {
                    pps = nal;
                }
            }
            1 | 5 => {
                let mut b = Bits::new(nal)?;
                let (first_mb, slice_type, pps_id) = slice_prefix(&mut b)?;
                if slice_type == 1 {
                    return Err("B pictures unsupported by fixed-PTS probe".into());
                }
                if first_mb == 0 {
                    finish(&mut units, &mut slices, &parameters, idr)?;
                    parameters.update(sps, pps)?;
                    idr = nal[0] & 31 == 5;
                    if generation_started != parameters.generation {
                        if !idr {
                            return Err("new parameter generation must start with IDR".into());
                        }
                        generation_started = parameters.generation;
                    }
                } else if slices.is_empty() {
                    return Err("missing first slice".into());
                }
                if pps_id != parameters.pps_id || idr != (nal[0] & 31 == 5) {
                    return Err("inconsistent picture slices".into());
                }
                slices.push(nal);
            }
            6 | 12 => (), // nonessential SEI / filler: not needed by this synthetic probe
            _ => return Err("unsupported NAL type".into()),
        }
    }
    finish(&mut units, &mut slices, &parameters, idr)?;
    if units.is_empty() {
        return Err("no coded pictures".into());
    }
    Ok(units)
}
