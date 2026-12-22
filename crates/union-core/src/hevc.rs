//! Live HEVC subset: Main, one progressive layer and temporal ID, no reorder,
//! independent IDR or trailing P slices, short-term past references only.
//! Parse parameter sets and slice headers, not CABAC or reference reconstruction.
//! The wire carries the active VPS/SPS/PPS separately, never inside a picture.

use crate::video::{
    AccessUnit, CodecConfig, ConfigMeta, MAX_NALS, MAX_PARAMETER_SET_BYTES, VideoCodec,
};

type Result<T, E = &'static str> = std::result::Result<T, E>;

fn next_nal<'a>(bytes: &mut &'a [u8]) -> Result<&'a [u8]> {
    let (len, rest) = bytes.split_first_chunk().ok_or("missing HEVC NAL length")?;
    let (nal, tail) = rest
        .split_at_checked(u32::from_be_bytes(*len) as usize)
        .ok_or("truncated HEVC NAL")?;
    *bytes = tail;
    Ok(nal)
}

/// Structural wire admission, before a configuration is available. The caller
/// caps the total record size; each NAL needs a two-byte header and payload.
pub fn check_nals(mut bytes: &[u8], keyframe: bool) -> Result<()> {
    let mut picture = None;
    let mut suffix = false;
    let mut count = 0;
    while !bytes.is_empty() {
        count += 1;
        if count > MAX_NALS {
            return Err("too many HEVC NALs");
        }
        let nal = next_nal(&mut bytes)?;
        if nal.len() < 3 || nal[0] & 0x81 != 0 || nal[1] != 1 {
            return Err("invalid or layered HEVC NAL");
        }
        match nal[0] >> 1 {
            kind @ (0 | 1 | 19 | 20) => {
                let first = nal[2] & 0x80 != 0;
                if suffix || first != picture.is_none() || picture.is_some_and(|k| k != kind) {
                    return Err("expected one HEVC picture starting with its first slice");
                }
                if keyframe != matches!(kind, 19 | 20) {
                    return Err("HEVC IDR flag mismatch");
                }
                picture = Some(kind);
            }
            35 if count == 1 => (),                        // AUD
            39 if picture.is_none() => (),                 // prefix SEI
            38 | 40 if picture.is_some() => suffix = true, // filler / suffix SEI
            _ => return Err("unsupported or misplaced HEVC NAL"),
        }
    }
    picture.map(|_| ()).ok_or("missing HEVC picture")
}

// Unescape on demand. A multi-megabyte slice needs only a few header bytes.
struct Bits<'a> {
    src: &'a [u8],
    zeros: u8,
    byte: u8,
    left: u8,
}

impl<'a> Bits<'a> {
    fn new(nal: &'a [u8]) -> Self {
        Self {
            src: &nal[2..],
            zeros: 0,
            byte: 0,
            left: 0,
        }
    }

    fn flag(&mut self) -> Result<bool> {
        if self.left == 0 {
            if self.zeros == 2 {
                match self.src {
                    [3, 0..=3, ..] => {
                        self.src = &self.src[1..];
                        self.zeros = 0;
                    }
                    [0..=3, ..] => return Err("invalid HEVC emulation prevention"),
                    _ => (),
                }
            }
            let (&byte, rest) = self.src.split_first().ok_or("truncated HEVC syntax")?;
            self.src = rest;
            self.zeros = if byte == 0 { self.zeros + 1 } else { 0 };
            self.byte = byte;
            self.left = 8;
        }
        self.left -= 1;
        Ok((self.byte >> self.left) & 1 != 0)
    }

    fn n(&mut self, count: u32) -> Result<u32> {
        let mut value = 0;
        for _ in 0..count {
            value = (value << 1) | u32::from(self.flag()?);
        }
        Ok(value)
    }

    fn ue(&mut self, max: u32) -> Result<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros > 31 {
                return Err("HEVC Exp-Golomb overflow");
            }
        }
        let value = (1u32 << zeros) - 1 + self.n(zeros)?;
        if value > max {
            return Err("HEVC field out of range");
        }
        Ok(value)
    }

    fn se(&mut self, min: i32, max: i32) -> Result<i32> {
        let code = self.ue(102)? as i32;
        let value = if code & 1 == 0 {
            -code / 2
        } else {
            (code + 1) / 2
        };
        if !(min..=max).contains(&value) {
            return Err("HEVC signed field out of range");
        }
        Ok(value)
    }

    fn align(&mut self) -> Result<()> {
        if !self.flag()? || self.n(self.left.into())? != 0 {
            return Err("invalid HEVC alignment bits");
        }
        Ok(())
    }

    fn finish_parameter_set(&mut self) -> Result<()> {
        if self.flag()? {
            return Err("HEVC parameter extensions unsupported");
        }
        self.align()?;
        if !self.src.is_empty() {
            return Err("trailing HEVC parameter data");
        }
        Ok(())
    }

    fn profile_tier_level(&mut self) -> Result<u32> {
        let profile = self.n(8)?;
        self.n(32)?; // profile compatibility is not a substitute for profile_idc
        if profile & !0x20 != 1 || self.n(2)? != 2 {
            return Err("expected progressive HEVC Main");
        }
        self.n(2)?; // non-packed and frame-only constraints
        if self.n(32)? != 0 || self.n(11)? != 0 {
            return Err("unsupported HEVC profile constraints");
        }
        self.flag()?; // general_inbld_flag
        let level = self.n(8)?;
        if !matches!(
            level,
            30 | 60 | 63 | 90 | 93 | 120 | 123 | 150 | 153 | 156 | 180 | 183 | 186
        ) || (profile & 0x20 != 0 && level < 120)
        {
            return Err("invalid HEVC level or tier");
        }
        Ok(level)
    }

    fn ordering(&mut self, limit: u32) -> Result<u32> {
        self.flag()?; // one sub-layer, so exactly one ordering tuple
        let max_refs = self.ue(limit)?;
        self.ue(0)?; // max_num_reorder_pics
        self.ue(u32::MAX - 1)?; // max_latency_increase_plus1
        Ok(max_refs)
    }

    fn timing(&mut self) -> Result<()> {
        if self.n(32)? == 0 || self.n(32)? == 0 {
            return Err("invalid HEVC timing");
        }
        if self.flag()? {
            self.ue(u32::MAX - 1)?; // num_ticks_poc_diff_one_minus1
        }
        Ok(())
    }

    fn vui(&mut self) -> Result<()> {
        if self.flag()? {
            match self.n(8)? {
                0 | 1 => (), // unspecified or square
                255 => {
                    let width = self.n(16)?;
                    if width == 0 || width != self.n(16)? {
                        return Err("invalid or non-square HEVC extended SAR");
                    }
                }
                _ => return Err("unsupported HEVC sample aspect ratio"),
            }
        }
        if self.flag()? {
            self.flag()?; // overscan
        }
        if self.flag()? {
            self.n(3)?; // video format
            if self.flag()? {
                return Err("HEVC requires limited range");
            }
            // Unspecified descriptions inherit BT.709 from the wire.
            if self.flag()? {
                for _ in 0..3 {
                    if !matches!(self.n(8)?, 1 | 2) {
                        return Err("HEVC color conflicts with BT.709");
                    }
                }
            }
        }
        if self.flag()? {
            self.ue(5)?;
            self.ue(5)?;
        }
        self.flag()?; // neutral_chroma_indication_flag
        if self.flag()? || self.flag()? || self.flag()? {
            return Err("HEVC field signaling or extra display window unsupported");
        }
        if self.flag()? {
            self.timing()?;
            if self.flag()? {
                return Err("HEVC VUI HRD unsupported");
            }
        }
        if self.flag()? {
            self.n(3)?; // tile, motion-vector and reference list restrictions
            self.ue(4095)?;
            for max in [16, 16, 15, 15] {
                self.ue(max)?;
            }
        }
        Ok(())
    }

    // A negative-only, explicitly signaled short-term reference picture set.
    // Keep inline descriptions comparable across slices, including unused refs.
    fn references(&mut self, index: u32, max_refs: u32) -> Result<[u32; 15]> {
        if index != 0 && self.flag()? {
            return Err("HEVC predicted reference sets unsupported");
        }
        let count = self.ue(max_refs)?;
        self.ue(0)?; // no positive POC deltas
        let mut refs = [0; 15];
        for entry in &mut refs[..count as usize] {
            *entry = ((self.ue(32767)? + 1) << 1) | u32::from(self.flag()?);
        }
        if !refs.iter().any(|r| r & 1 != 0) {
            return Err("HEVC P picture needs a past reference");
        }
        Ok(refs)
    }

    fn deblocking(&mut self) -> Result<bool> {
        let disabled = self.flag()?;
        if !disabled {
            self.se(-6, 6)?;
            self.se(-6, 6)?;
        }
        Ok(disabled)
    }
}

/// Inspect the PPS ID only. An encoder's unused sequence-header PPS need not
/// be the active one. Always validate the selected configuration in full.
pub fn pps_id(nal: &[u8]) -> Result<u32> {
    if nal.len() > MAX_PARAMETER_SET_BYTES || !nal.starts_with(&[34 << 1, 1]) {
        return Err("invalid HEVC PPS");
    }
    Bits::new(nal).ue(63)
}

#[derive(Clone, Debug)]
struct Sequence {
    id: u32,
    poc_bits: u32,
    max_refs: u32,
    reference_sets: u32,
    sao: bool,
    temporal_mvp: bool,
    ctb_log2: u32,
    max_depth: u32,
    width_ctbs: u32,
    height_ctbs: u32,
}

impl Sequence {
    // H.265 Annex A, Table A.8: MaxLumaPs limits coded pixels, before cropping.
    fn dpb_limit(level: u32, width: u32, height: u32) -> Result<u32> {
        let max = match level {
            30 => 36_864,
            60 => 122_880,
            63 => 245_760,
            90 => 552_960,
            93 => 983_040,
            120 | 123 => 2_228_224,
            150 | 153 | 156 => 8_912_896,
            180 | 183 | 186 => 35_651_584,
            _ => return Err("invalid HEVC level"),
        };
        let area = width * height;
        if area > max || width * width > 8 * max || height * height > 8 * max {
            return Err("HEVC coded dimensions exceed SPS level");
        }
        // Main profile MaxDpbPicBuf = 6. Smaller pictures can use more slots.
        Ok(if area <= max / 4 {
            16
        } else if area <= max / 2 {
            12
        } else if area <= 3 * max / 4 {
            8
        } else {
            6
        })
    }

    fn parse(config: CodecConfig<'_>) -> Result<Self> {
        let mut v = Bits::new(config.vps().ok_or("expected HEVC configuration")?);
        let vps_id = v.n(4)?;
        // Internal/available base layer only, one nested temporal layer.
        if v.n(2)? != 3 || v.n(9)? != 0 || !v.flag()? || v.n(16)? != 0xffff {
            return Err("unsupported HEVC VPS layers");
        }
        let level = v.profile_tier_level()?;
        let max_refs = v.ordering(15)?;
        if v.n(6)? != 0 {
            return Err("unexpected HEVC layer ID");
        }
        v.ue(0)?; // vps_num_layer_sets_minus1
        if v.flag()? {
            v.timing()?;
            v.ue(0)?; // no HRD parameter sets
        }
        v.finish_parameter_set()?;

        let mut s = Bits::new(config.sps());
        if s.n(4)? != vps_id || s.n(4)? != 1 {
            return Err("HEVC SPS disagrees with VPS");
        }
        let sps_level = s.profile_tier_level()?;
        if sps_level > level {
            return Err("HEVC SPS disagrees with VPS");
        }
        let id = s.ue(15)?;
        if s.ue(3)? != 1 {
            return Err("HEVC requires 4:2:0");
        }
        let width = s.ue(3840)?;
        let height = s.ue(2176)?; // allow CTB padding at 2160p
        let dpb = Self::dpb_limit(sps_level, width, height)?;
        let (mut w, mut h) = (width, height);
        if s.flag()? {
            w = w
                .checked_sub(2 * (s.ue(1920)? + s.ue(1920)?))
                .ok_or("bad HEVC crop")?;
            h = h
                .checked_sub(2 * (s.ue(1088)? + s.ue(1088)?))
                .ok_or("bad HEVC crop")?;
        }
        let meta = config.meta();
        if h > 2160 || w != u32::from(meta.width) || h != u32::from(meta.height) {
            return Err("HEVC dimensions disagree with configuration or exceed 3840x2160");
        }
        s.ue(0)?; // bit_depth_luma_minus8
        s.ue(0)?; // bit_depth_chroma_minus8
        let poc_bits = 4 + s.ue(12)?;
        let max_refs = s.ordering(max_refs.min(dpb - 1))?;
        let min_cb = 3 + s.ue(3)?;
        let max_depth = s.ue(6 - min_cb)?;
        let ctb_log2 = min_cb + max_depth;
        let min_tb = 2 + s.ue(3)?;
        if ctb_log2 < 4
            || min_tb >= min_cb
            || !width.is_multiple_of(1 << min_cb)
            || !height.is_multiple_of(1 << min_cb)
        {
            return Err("invalid HEVC coding block dimensions");
        }
        s.ue(ctb_log2.min(5) - min_tb)?;
        s.ue(ctb_log2 - min_tb)?;
        s.ue(ctb_log2 - min_tb)?;
        if s.flag()? && s.flag()? {
            return Err("custom HEVC scaling lists unsupported");
        }
        s.flag()?; // amp_enabled_flag
        let sao = s.flag()?;
        if s.flag()? {
            return Err("HEVC PCM unsupported");
        }
        let reference_sets = s.ue(64)?;
        for index in 0..reference_sets {
            s.references(index, max_refs)?;
        }
        if s.flag()? {
            return Err("HEVC long-term references unsupported");
        }
        let temporal_mvp = s.flag()?;
        s.flag()?; // strong_intra_smoothing_enabled_flag
        if s.flag()? {
            s.vui()?;
        }
        s.finish_parameter_set()?;
        Ok(Self {
            id,
            poc_bits,
            max_refs,
            reference_sets,
            sao,
            temporal_mvp,
            ctb_log2,
            max_depth,
            width_ctbs: width.div_ceil(1 << ctb_log2),
            height_ctbs: height.div_ceil(1 << ctb_log2),
        })
    }
}

// HEVC addresses are raster indices but slice order follows tile scan. Store
// internal boundaries only; there are at most 20 columns and 22 rows.
#[derive(Clone, Debug)]
struct Tiles {
    columns: [u32; 19],
    rows: [u32; 21],
    tile_columns: u32,
    wavefront: bool,
    max_offsets: Option<u32>,
}

impl Tiles {
    fn parse(p: &mut Bits<'_>, s: &Sequence) -> Result<Self> {
        let mut columns = [u32::MAX; 19];
        let mut rows = [u32::MAX; 21];
        let tiled = p.flag()?;
        let wavefront = p.flag()?;
        let mut tile_columns = 1;
        let max_offsets = if tiled {
            if wavefront {
                return Err("simultaneous HEVC tiles and wavefront unsupported");
            }
            let cols = p.ue(19.min(s.width_ctbs - 1))?;
            tile_columns = cols + 1;
            let lines = p.ue(21.min(s.height_ctbs - 1))?;
            let uniform = p.flag()?;
            for (bounds, last, size) in [
                (&mut columns[..], cols, s.width_ctbs),
                (&mut rows[..], lines, s.height_ctbs),
            ] {
                let mut end = 0;
                for i in 0..last {
                    end = if uniform {
                        (i + 1) * size / (last + 1)
                    } else {
                        end + p.ue(size - 1)? + 1
                    };
                    if end >= size {
                        return Err("HEVC tile outside picture");
                    }
                    bounds[i as usize] = end;
                }
            }
            p.flag()?; // loop_filter_across_tiles_enabled_flag
            Some((cols + 1) * (lines + 1) - 1)
        } else if wavefront {
            Some(s.height_ctbs - 1)
        } else {
            None
        };
        Ok(Self {
            columns,
            rows,
            tile_columns,
            wavefront,
            max_offsets,
        })
    }

    // Index of this tile (or wavefront row), and whether its first CTB
    // starts here. A slice cannot advertise an entry into the next slice.
    fn position(&self, addr: u32, width: u32) -> (u32, bool) {
        let (x, y) = (addr % width, addr / width);
        if self.wavefront {
            return (y, x == 0);
        }
        let row = self.rows.partition_point(|&end| end <= y);
        let col = self.columns.partition_point(|&end| end <= x);
        let top = if row == 0 { 0 } else { self.rows[row - 1] };
        let left = if col == 0 { 0 } else { self.columns[col - 1] };
        (
            row as u32 * self.tile_columns + col as u32,
            (x, y) == (left, top),
        )
    }
}

#[derive(Clone, Debug)]
pub struct Parameters {
    meta: ConfigMeta,
    s: Sequence,
    pps_id: u32,
    cabac_init: bool,
    default_refs: u32,
    qp: i32,
    tiles: Tiles,
    loop_filter: bool,
    deblock_override: bool,
    deblock_disabled: bool,
}

#[derive(PartialEq)]
enum Picture {
    Idr {
        no_prior_output: bool,
    },
    Predicted {
        poc: u32,
        set: u32,
        inline: Option<[u32; 15]>,
        temporal_mvp: bool,
    },
}

fn index_bits(count: u32) -> u32 {
    u32::BITS - (count - 1).leading_zeros()
}

impl Parameters {
    /// Validate the complete, immutable active parameter sets before hardware use.
    pub fn validate(config: CodecConfig<'_>) -> Result<Self> {
        let s = Sequence::parse(config)?;
        let mut p = Bits::new(config.pps());
        let pps_id = p.ue(63)?;
        if p.ue(15)? != s.id || p.n(5)? != 0 {
            return Err("wrong HEVC SPS, dependent segments or extra slice flags");
        }
        p.flag()?; // sign_data_hiding_enabled_flag
        let cabac_init = p.flag()?;
        let default_refs = p.ue(14)? + 1;
        p.ue(14)?; // unused list 1
        let qp = 26 + p.se(-26, 25)?;
        p.n(2)?; // constrained intra prediction, transform skip
        if p.flag()? {
            p.ue(s.max_depth)?;
        }
        p.se(-12, 12)?;
        p.se(-12, 12)?;
        if p.n(3)? != 0 {
            return Err("HEVC slice chroma offsets and weighted prediction unsupported");
        }
        p.flag()?; // transquant_bypass_enabled_flag
        let tiles = Tiles::parse(&mut p, &s)?;
        let loop_filter = p.flag()?;
        let (deblock_override, deblock_disabled) = if p.flag()? {
            (p.flag()?, p.deblocking()?)
        } else {
            (false, false)
        };
        if p.n(2)? != 0 {
            return Err("HEVC scaling lists or reference list modification unsupported");
        }
        p.ue(s.ctb_log2 - 2)?;
        if p.flag()? {
            return Err("HEVC slice header extensions unsupported");
        }
        p.finish_parameter_set()?;
        Ok(Self {
            meta: config.meta(),
            s,
            pps_id,
            cabac_init,
            default_refs,
            qp,
            tiles,
            loop_filter,
            deblock_override,
            deblock_disabled,
        })
    }

    fn slice(&self, nal: &[u8], idr: bool) -> Result<(u32, Picture, u32)> {
        let s = &self.s;
        let mut b = Bits::new(nal);
        let first = b.flag()?;
        let no_prior_output = idr && b.flag()?;
        if b.ue(63)? != self.pps_id {
            return Err("unknown HEVC slice PPS");
        }
        let ctbs = s.width_ctbs * s.height_ctbs;
        let addr = if first { 0 } else { b.n(index_bits(ctbs))? };
        if addr >= ctbs || b.ue(2)? != if idr { 2 } else { 1 } {
            return Err("invalid HEVC slice address or non-IDR/P slice type");
        }
        let picture = if idr {
            Picture::Idr { no_prior_output }
        } else {
            let poc = b.n(s.poc_bits)?;
            let (set, inline) = if b.flag()? {
                if s.reference_sets == 0 {
                    return Err("missing HEVC SPS reference set");
                }
                let index = b.n(index_bits(s.reference_sets))?;
                if index >= s.reference_sets {
                    return Err("unknown HEVC SPS reference set");
                }
                (index, None)
            } else {
                (
                    s.reference_sets,
                    Some(b.references(s.reference_sets, s.max_refs)?),
                )
            };
            Picture::Predicted {
                poc,
                set,
                inline,
                temporal_mvp: s.temporal_mvp && b.flag()?,
            }
        };
        let sao = s.sao && b.n(2)? != 0;
        if let Picture::Predicted { temporal_mvp, .. } = picture {
            let refs = if b.flag()? {
                b.ue(14)? + 1
            } else {
                self.default_refs
            };
            if self.cabac_init {
                b.flag()?;
            }
            if temporal_mvp && refs > 1 {
                b.ue(refs - 1)?;
            }
            b.ue(4)?; // five_minus_max_num_merge_cand
        }
        b.se(-self.qp, 51 - self.qp)?;
        let disabled = if self.deblock_override && b.flag()? {
            b.deblocking()?
        } else {
            self.deblock_disabled
        };
        if self.loop_filter && (sao || !disabled) {
            b.flag()?;
        }
        let mut offset = 0u64;
        let mut count = 0;
        if let Some(max_offsets) = self.tiles.max_offsets {
            count = b.ue(max_offsets)?;
            if count != 0 {
                let bits = b.ue(31)? + 1;
                for _ in 0..count {
                    offset += u64::from(b.n(bits)?) + 1;
                }
            }
        }
        b.align()?;
        if offset >= b.src.len() as u64 {
            return Err("empty HEVC slice or entry point outside slice data");
        }
        Ok((addr, picture, count))
    }

    /// Check the AccessUnit's already framed slices for common picture identity
    /// and strictly increasing tile-scan order. Return whether it is a reference.
    pub fn check_picture(&self, au: AccessUnit<'_>) -> Result<bool> {
        let meta = au.meta();
        if au.codec() != VideoCodec::Hevc
            || meta.generation != self.meta.generation
            || meta.config_id != self.meta.config_id
        {
            return Err("wrong HEVC configuration");
        }
        let mut bytes = au.avcc();
        let mut previous = None;
        let mut reference = false;
        while !bytes.is_empty() {
            let nal = next_nal(&mut bytes)?;
            let kind = nal[0] >> 1;
            if kind >= 32 {
                continue;
            }
            let (addr, picture, entries) = self.slice(nal, meta.keyframe)?;
            let (region, first) = self.tiles.position(addr, self.s.width_ctbs);
            let final_region = region + entries;
            if final_region > self.tiles.max_offsets.unwrap_or(0) {
                return Err("HEVC entry point beyond last tile or row");
            }
            if let Some((last, prior, end)) = previous {
                if (region, addr) <= last || picture != prior {
                    return Err("inconsistent or unordered HEVC slices");
                }
                if end > region || (end == region && first) {
                    return Err("HEVC entry point overlaps next slice");
                }
            }
            previous = Some(((region, addr), picture, final_region));
            reference = kind != 0;
        }
        Ok(reference)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::{AuMeta, ColorMatrix, ColorRange};

    // Synthetic syntax only, not decoder input: Main level 4, one past ref,
    // 128x64, 32x32 CTBs, two equal tile columns, limited BT.709 VUI.
    const VPS: &[u8] = &[
        64, 1, 12, 1, 255, 255, 1, 96, 0, 0, 3, 0, 176, 0, 0, 3, 0, 0, 3, 0, 120, 172, 9,
    ];
    const SPS: &[u8] = &[
        66, 1, 1, 1, 96, 0, 0, 3, 0, 176, 0, 0, 3, 0, 0, 3, 0, 120, 160, 16, 32, 65, 101, 174, 228,
        193, 46, 38, 160, 32, 32, 32, 16,
    ];
    const PPS: &[u8] = &[68, 1, 192, 113, 132, 184, 72];
    const IDR: &[u8] = &[38, 1, 175, 128, 128];
    const P: &[u8] = &[2, 1, 208, 13, 224, 128];
    const P_AT_2: &[u8] = &[2, 1, 82, 1, 188, 128];
    const P_AT_4: &[u8] = &[2, 1, 98, 1, 188, 128];

    fn parameters(vps: &[u8], sps: &[u8], pps: &[u8]) -> Result<Parameters> {
        let meta = ConfigMeta {
            generation: 1,
            config_id: 1,
            width: 128,
            height: 64,
            range: ColorRange::Limited,
            matrix: ColorMatrix::Bt709,
        };
        Parameters::validate(CodecConfig::hevc(meta, vps, sps, pps).map_err(|_| "bad config")?)
    }

    fn pack(nals: &[&[u8]]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for nal in nals {
            bytes.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            bytes.extend_from_slice(nal);
        }
        bytes
    }

    fn picture(params: &Parameters, keyframe: bool, nals: &[&[u8]]) -> Result<bool> {
        let bytes = pack(nals);
        let meta = AuMeta {
            generation: 1,
            sequence: 0,
            config_id: 1,
            capture_us: 0,
            duration_us: 1,
            keyframe,
        };
        params.check_picture(AccessUnit::hevc(meta, &bytes).unwrap())
    }

    #[test]
    fn wire_requires_a_single_trailing_or_idr_picture() {
        let aud = &[70, 1, 16][..];
        let prefix = &[78, 1, 128][..];
        let suffix = &[80, 1, 128][..];
        check_nals(&pack(&[aud, prefix, P, P_AT_2, suffix]), false).unwrap();
        for nals in [
            &[prefix][..],
            &[P_AT_2],
            &[P, P],
            &[P, IDR],
            &[SPS, P],
            &[P, prefix],
            &[P, suffix, P_AT_2],
            &[prefix, aud, P],
            &[&[2, 2, 128]],
            &[&[2, 1]],
            &[P, &[0, 1, 0]],
        ] {
            assert!(check_nals(&pack(nals), false).is_err());
        }
        assert!(check_nals(&pack(&[&[42, 1, 128]]), true).is_err()); // CRA
        assert!(check_nals(&pack(&[IDR]), false).is_err());
        assert!(check_nals(&[0, 0, 0, 4, 38, 1, 128], true).is_err());
        let mut many = vec![prefix; MAX_NALS];
        many.push(P);
        assert!(check_nals(&pack(&many), false).is_err());
    }

    #[test]
    fn level_caps_coded_area_and_each_dimension() {
        assert_eq!(Sequence::dpb_limit(30, 256, 144), Ok(6));
        assert!(Sequence::dpb_limit(30, 256, 152).is_err());
        assert!(Sequence::dpb_limit(30, 1024, 32).is_err());
        assert!(Sequence::dpb_limit(123, 2496, 1664).is_err());
        assert_eq!(Sequence::dpb_limit(150, 2496, 1664), Ok(12));
        assert_eq!(Sequence::dpb_limit(150, 3840, 2160), Ok(6));
        assert_eq!(Sequence::dpb_limit(150, 1920, 1080), Ok(16));
    }

    #[test]
    fn parameter_linkage_profile_color_and_complete_rbsp() {
        let mut vps = VPS.to_vec();
        vps[21] &= !8; // max_num_reorder_pics no longer zero
        assert!(parameters(&vps, SPS, PPS).is_err());
        for (index, mask) in [
            (2, 16),   // wrong VPS ID
            (3, 3),    // Main10
            (7, 3),    // missing emulation prevention
            (9, 64),   // interlaced
            (18, 16),  // wrong chroma format
            (20, 32),  // width mismatch
            (22, 64),  // luma depth
            (23, 8),   // reordering
            (28, 64),  // full range
            (31, 128), // conflicting matrix
            (32, 16),  // missing stop bit
        ] {
            let mut sps = SPS.to_vec();
            sps[index] ^= mask;
            assert!(parameters(VPS, &sps, PPS).is_err(), "SPS byte {index}");
        }
        for len in 0..PPS.len() {
            assert!(parameters(VPS, SPS, &PPS[..len]).is_err());
        }
        let mut pps = PPS.to_vec();
        pps[2] ^= 64;
        assert!(parameters(VPS, SPS, &pps).is_err());
        assert_eq!(pps_id(&[68, 1, 52]), Ok(5));
        assert!(pps_id(&[68, 1, 0]).is_err());
    }

    #[test]
    fn square_pixel_vui_and_entry_points_exclude_alignment_bytes() {
        // aspect_ratio_info_present, idc, optional extended SAR, remaining flags clear.
        for (idc, w, h, ok) in [
            (1u8, 0u16, 0u16, true),
            (2, 0, 0, false),
            (255, 1, 1, true),
            (255, 0, 0, false),
            (255, 2, 1, false),
        ] {
            let mut rbsp = vec![66, 1, 0x80 | (idc >> 1), idc << 7];
            if idc == 255 {
                rbsp[3] |= (w >> 9) as u8;
                rbsp.extend([
                    (w >> 1) as u8,
                    ((w << 7) | (h >> 9)) as u8,
                    (h >> 1) as u8,
                    (h << 7) as u8,
                ]);
            }
            rbsp.push(0x20);
            assert_eq!(Bits::new(&rbsp).vui().is_ok(), ok);
        }
        let params = parameters(VPS, SPS, PPS).unwrap();
        // Offset 1 ends exactly at the byte boundary before byte_alignment().
        let slice = [38, 1, 0xae, 0x98, 0x80, 1, 2];
        assert_eq!(picture(&params, true, &[&slice]), Ok(true));
        assert!(picture(&params, true, &[&slice[..6]]).is_err());
        let next = [38, 1, 41, 240, 128];
        assert!(picture(&params, true, &[&slice, &next]).is_err());
        // Second slice starts in the final tile: even one entry is invalid.
        let last = [38, 1, 0x29, 0xd5, 0x80, 1, 2];
        assert_eq!(
            picture(&params, true, &[IDR, &last]),
            Err("HEVC entry point beyond last tile or row")
        );
    }

    #[test]
    fn ordered_independent_slices_share_one_pps_and_picture() {
        let params = parameters(VPS, SPS, PPS).unwrap();
        assert_eq!(
            picture(&params, true, &[IDR, &[38, 1, 41, 240, 128]]),
            Ok(true)
        );
        // Raster CTB 4 belongs to the first tile; CTB 2 starts the second.
        assert_eq!(picture(&params, false, &[P, P_AT_4, P_AT_2]), Ok(true));
        assert!(picture(&params, false, &[P, P_AT_2, P_AT_4]).is_err());
        assert!(picture(&params, false, &[P, P_AT_2, P_AT_2]).is_err());
        assert!(picture(&params, false, &[P, &[2, 1, 82, 2, 188, 128]]).is_err()); // different POC
        assert!(picture(&params, true, &[&[38, 1, 147, 224, 128]]).is_err()); // wrong PPS
        assert!(picture(&params, false, &[&[2, 1, 224, 55, 128, 128]]).is_err()); // B
        assert!(picture(&params, false, &[&P[..5]]).is_err()); // no slice data
        let mut nonref = P.to_vec();
        nonref[0] = 0;
        assert_eq!(picture(&params, false, &[&nonref]), Ok(false));
    }
}
