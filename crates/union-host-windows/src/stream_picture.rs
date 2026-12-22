//! Restricted Baseline parameter-set and slice-header checks, not an H.264
//! decoder. Slice data and reference-picture reconstruction are opaque here.
use super::Result;

// Read RBSP lazily: validating escapes never copies the slice body.
struct Bits<'a> {
    bytes: &'a [u8],
    zeros: u8,
    byte: u8,
    left: u8,
}
impl<'a> Bits<'a> {
    fn new(nal: &'a [u8]) -> Self {
        Self {
            bytes: &nal[1..],
            zeros: 0,
            byte: 0,
            left: 0,
        }
    }

    fn next_byte(&mut self) -> Result<u8> {
        let (&first, rest) = self.bytes.split_first().ok_or("truncated H.264 RBSP")?;
        let (byte, rest) = if self.zeros == 2 && first <= 3 {
            let (&escaped, rest) = rest
                .split_first()
                .ok_or("truncated H.264 emulation prevention")?;
            if first != 3 || escaped > 3 {
                return Err("invalid H.264 emulation prevention");
            }
            self.zeros = 0;
            (escaped, rest)
        } else {
            (first, rest)
        };
        self.bytes = rest;
        self.zeros = if byte == 0 { self.zeros + 1 } else { 0 };
        Ok(byte)
    }

    fn n(&mut self, count: u32) -> Result<u32> {
        let mut value = 0;
        for _ in 0..count {
            if self.left == 0 {
                self.byte = self.next_byte()?;
                self.left = 8;
            }
            self.left -= 1;
            value = (value << 1) | u32::from((self.byte >> self.left) & 1);
        }
        Ok(value)
    }

    fn flag(&mut self) -> Result<bool> {
        Ok(self.n(1)? != 0)
    }

    fn ue(&mut self, max: u32) -> Result<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros > 31 {
                return Err("H.264 Exp-Golomb prefix exceeds bound");
            }
        }
        let value = ((1u32 << zeros) - 1) + self.n(zeros)?;
        if value > max {
            return Err("H.264 Exp-Golomb value exceeds bound");
        }
        Ok(value)
    }

    fn se(&mut self) -> Result<i32> {
        let code = self.ue(65_535)? as i32;
        Ok(if code % 2 == 0 {
            -(code / 2)
        } else {
            (code + 1) / 2
        })
    }

    fn finish(mut self) -> Result<()> {
        if !self.flag()? || self.n(u32::from(self.left))? != 0 || !self.bytes.is_empty() {
            return Err("invalid or unsupported RBSP trailing bits");
        }
        Ok(())
    }

    fn require_slice_tail(&mut self) -> Result<()> {
        // The RBSP stop bit cannot also be a header field. Validate the rest
        // of the escapes even if there is already an unread set bit. This
        // checks framing, not the contents of the slice data.
        let mut has_unread_set_bit = u16::from(self.byte) & ((1 << self.left) - 1) != 0;
        while !self.bytes.is_empty() {
            has_unread_set_bit |= self.next_byte()? != 0;
        }
        if !has_unread_set_bit {
            return Err("H.264 slice header consumed the RBSP stop bit or lacks a tail");
        }
        Ok(())
    }

    fn vui(&mut self) -> Result<()> {
        if self.flag()? {
            match self.n(8)? {
                0 | 1 => (), // Unspecified or square, consistent with the negotiated type.
                255 if self.n(16)? == 1 && self.n(16)? == 1 => (),
                _ => return Err("unsupported H.264 sample aspect ratio"),
            }
        }
        if self.flag()? {
            self.flag()?;
        }
        if self.flag()? {
            self.n(3)?; // video_format
            if self.flag()? {
                return Err("H.264 VUI contradicts limited-range NV12");
            }
            if self.flag()? {
                for _ in 0..3 {
                    if !matches!(self.n(8)?, 1 | 2) {
                        // BT.709 or unspecified
                        return Err("H.264 VUI contradicts BT.709 media type");
                    }
                }
            }
        }
        if self.flag()? {
            self.ue(5)?;
            self.ue(5)?;
        }
        if self.flag()? {
            if self.n(32)? == 0 || self.n(32)? == 0 {
                return Err("invalid H.264 timing");
            }
            self.flag()?;
        }
        let nal_hrd = self.flag()?;
        if nal_hrd {
            self.hrd()?;
        }
        let vcl_hrd = self.flag()?;
        if vcl_hrd {
            self.hrd()?;
        }
        if nal_hrd || vcl_hrd {
            self.flag()?;
        }
        self.flag()?; // pic_struct_present_flag
        if self.flag()? {
            self.flag()?;
            for _ in 0..6 {
                self.ue(16)?;
            }
        }
        Ok(())
    }

    fn hrd(&mut self) -> Result<()> {
        let count = self.ue(31)? + 1;
        self.n(8)?;
        for _ in 0..count {
            self.ue(1 << 30)?;
            self.ue(1 << 30)?;
            self.flag()?;
        }
        self.n(20)?;
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) struct Parameters {
    frame_bits: u32,
    poc_bits: Option<u32>,
    delta_bottom: bool,
    pps: u32,
    mbs: u32,
    initial_qp: i32,
    deblocking: bool,
}

#[derive(Default)]
pub(super) struct Shape(Option<(Picture, u32)>);
#[derive(PartialEq, Eq)]
struct Picture {
    reference: bool,
    frame: u32,
    idr: Option<u32>,
    poc: Option<(u32, Option<i32>)>,
}

impl Parameters {
    pub(super) fn new(sps: &[u8], pps: &[u8], width: u16, height: u16) -> Result<Self> {
        let mut s = Bits::new(sps);
        if s.n(8)? != 66 || s.n(8)? & 3 != 0 {
            return Err("requires H.264 Baseline 8-bit 4:2:0");
        }
        // Match the B3 consumer's level_idc allowlist, not a level/DPB model.
        if !matches!(s.n(8)?, 10..=13 | 20..=22 | 30..=32 | 40..=42 | 50..=52 | 60..=62) {
            return Err("unsupported H.264 level_idc");
        }
        let sps_id = s.ue(31)?;
        let frame_bits = s.ue(12)? + 4;
        let poc_bits = match s.ue(2)? {
            0 => Some(s.ue(12)? + 4),
            2 => None,
            _ => return Err("H.264 POC type 1 is unsupported"),
        };
        s.ue(16)?; // max_num_ref_frames
        s.flag()?; // gaps_in_frame_num_value_allowed_flag
        let (w, h) = (s.ue(239)? + 1, s.ue(134)? + 1);
        if !s.flag()? {
            return Err("interlaced H.264 is unsupported");
        }
        s.flag()?; // direct_8x8_inference_flag
        let (mut visible_w, mut visible_h) = (Some(w * 16), Some(h * 16));
        if s.flag()? {
            visible_w = (w * 16).checked_sub(2 * (s.ue(1920)? + s.ue(1920)?));
            visible_h = (h * 16).checked_sub(2 * (s.ue(1080)? + s.ue(1080)?));
        }
        if (visible_w, visible_h) != (Some(u32::from(width)), Some(u32::from(height))) {
            return Err("H.264 SPS dimensions contradict NV12 media type");
        }
        if s.flag()? {
            s.vui()?;
        }
        s.finish()?;

        let mut p = Bits::new(pps);
        let pps = p.ue(255)?;
        if p.ue(31)? != sps_id || p.flag()? {
            return Err("H.264 PPS references a different SPS or requires CABAC");
        }
        let delta_bottom = p.flag()?;
        if p.ue(7)? != 0 {
            return Err("H.264 FMO is unsupported");
        }
        p.ue(31)?; // num_ref_idx_l0_default_active_minus1
        p.ue(31)?; // num_ref_idx_l1_default_active_minus1
        if p.n(3)? != 0 {
            // weighted_pred_flag, weighted_bipred_idc
            return Err("H.264 weighted prediction is unsupported");
        }
        let qp = p.se()?;
        let qs = p.se()?;
        let chroma_qp = p.se()?;
        if !(-26..=25).contains(&qp)
            || !(-26..=25).contains(&qs)
            || !(-12..=12).contains(&chroma_qp)
        {
            return Err("H.264 PPS quantizer offset out of range");
        }
        let deblocking = p.flag()?;
        p.flag()?; // constrained_intra_pred_flag
        if p.flag()? {
            return Err("H.264 redundant pictures are unsupported");
        }
        // Baseline PPS extensions are not supported.
        p.finish()?;
        Ok(Self {
            frame_bits,
            poc_bits,
            delta_bottom,
            pps,
            mbs: w * h,
            initial_qp: 26 + qp,
            deblocking,
        })
    }

    pub(super) fn check_slice(self, nal: &[u8], shape: &mut Shape) -> Result<()> {
        let kind = nal[0] & 31;
        if !matches!(kind, 1 | 5) {
            return Ok(());
        } // Other types checked by the B3 record parser.
        let mut slice = Bits::new(nal);
        let mb = slice.ue(self.mbs - 1)?;
        let ty = slice.ue(9)? % 5;
        if !matches!(ty, 0 | 2) || (kind == 5 && ty != 2) || slice.ue(255)? != self.pps {
            return Err("unsupported H.264 slice type or PPS reference");
        }
        let frame = slice.n(self.frame_bits)?;
        let idr = if kind == 5 {
            if frame != 0 {
                return Err("IDR frame_num must be zero");
            }
            Some(slice.ue(65_535)?)
        } else {
            None
        };
        let poc = if let Some(bits) = self.poc_bits {
            let lsb = slice.n(bits)?;
            let delta = if self.delta_bottom {
                Some(slice.se()?)
            } else {
                None
            };
            Some((lsb, delta))
        } else {
            None
        };
        let reference = nal[0] & 0x60 != 0;
        self.finish_slice_header(&mut slice, ty, kind == 5, reference)?;
        let pic = Picture {
            reference,
            frame,
            idr,
            poc,
        };
        match &shape.0 {
            None if mb == 0 => (),
            Some((prior, last_mb)) if *prior == pic && mb > *last_mb => (),
            _ => return Err("H.264 sample lacks a single ordered picture"),
        }
        shape.0 = Some((pic, mb));
        Ok(())
    }

    // At this point the PPS/SPS and admitted I/P types exclude redundant
    // pictures, B/SP/SI syntax, fields, CABAC and prediction weights.
    fn finish_slice_header(
        self,
        slice: &mut Bits<'_>,
        ty: u32,
        idr: bool,
        reference: bool,
    ) -> Result<()> {
        if ty == 0 {
            if slice.flag()? {
                // num_ref_idx_active_override_flag
                slice.ue(31)?; // num_ref_idx_l0_active_minus1
            }
            if slice.flag()? {
                // ref_pic_list_modification_flag_l0
                return Err("H.264 reference-list modification is unsupported");
            }
        }
        if idr {
            slice.flag()?; // no_output_of_prior_pics_flag
            slice.flag()?; // long_term_reference_flag
        } else if reference && slice.flag()? {
            // adaptive_ref_pic_marking_mode_flag
            return Err("H.264 adaptive reference marking is unsupported");
        }
        if !(0..=51).contains(&(self.initial_qp + slice.se()?)) {
            return Err("H.264 slice luma QP out of range");
        }
        if self.deblocking && slice.ue(2)? != 1 {
            let alpha = slice.se()?;
            let beta = slice.se()?;
            if !(-6..=6).contains(&alpha) || !(-6..=6).contains(&beta) {
                return Err("H.264 slice deblocking offset out of range");
            }
        }
        slice.require_slice_tail()
    }
}

#[cfg(test)]
mod tests {
    use super::Bits;

    #[test]
    fn slice_tail_requires_an_unread_rbsp_set_bit() {
        // Raw bytes and escape markers do not by themselves establish that
        // the RBSP still contains a set bit beyond the parsed header.
        let mut bits = Bits::new(&[0x41, 0x80, 0, 0, 3, 0]);
        assert!(bits.flag().unwrap());
        assert!(bits.require_slice_tail().is_err());

        let mut bits = Bits::new(&[0x41, 0x80, 0, 0, 3, 1, 0x80]);
        assert!(bits.flag().unwrap());
        assert!(bits.require_slice_tail().is_ok());
    }

    #[test]
    fn slice_tail_validates_escape_grammar_to_the_end() {
        // Test the private byte reader only; these are not encoded pictures.
        let mut bits = Bits::new(&[0x41, 0xc0, 0, 0, 3]);
        assert!(bits.flag().unwrap());
        assert!(bits.require_slice_tail().is_err());
    }
}
