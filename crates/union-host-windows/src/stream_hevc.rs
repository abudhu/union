//! MFVideoFormat_HEVC is frame aligned. Only Annex B is admitted here; the
//! writer gets one validated, four-byte length-prefixed picture per sample.
use super::{ConfigMeta, OwnedAu, OwnedConfig, Produced, Result, Stamp, VideoCodec, codec, video};
use union_core::hevc::{Parameters, pps_id};

#[derive(Default)]
pub(super) struct State {
    // Keep the advertised header separate: its unused PPS can differ from
    // the active one, but neither is allowed to change within a generation.
    header: Option<OwnedConfig>,
    active: Option<Active>,
}

struct Active {
    config: OwnedConfig,
    parameters: Parameters,
    sequence: u64,
    capture_us: u64,
}

impl State {
    pub(super) fn update_header(&mut self, meta: ConfigMeta, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        if bytes.len() > codec::MAX_CONFIG_BYTES {
            return Err("oversized HEVC sequence header");
        }
        let parsed = Parsed::annex_b(bytes, true)?;
        let sets = parsed.sets.ok_or("missing HEVC sequence header sets")?;
        if let Some(known) = self
            .header
            .as_ref()
            .or_else(|| self.active.as_ref().map(|a| &a.config))
        {
            if !sets.matches(known) {
                return Err("MFT HEVC sequence header changed within generation");
            }
        } else {
            // Qualcomm can advertise an unusable PPS with a distinct ID. Do
            // not interpret that PPS as active syntax before the first IDR.
            pps_id(sets.pps)?;
            self.header = Some(sets.owned(meta));
        }
        Ok(())
    }

    pub(super) fn sample(
        &mut self,
        meta: ConfigMeta,
        sequence: u64,
        stamp: Stamp,
        source: &[u8],
        clean: Option<bool>,
    ) -> Result<Produced> {
        stamp.native()?;
        match &self.active {
            Some(active)
                if active.sequence.checked_add(1) == Some(sequence)
                    && stamp.capture_us > active.capture_us => {}
            None if sequence == 0 => (),
            _ => return Err("unexpected HEVC sequence or non-increasing timestamp"),
        }
        let parsed = Parsed::annex_b(source, false)?;
        if clean.is_some_and(|clean| clean != parsed.idr) || (sequence == 0 && !parsed.idr) {
            return Err("HEVC clean-point mismatch or missing initial IDR");
        }
        if let Some(active) = &mut self.active {
            if let Some(sets) = parsed.sets
                && !sets.matches(&active.config)
            {
                return Err("in-band HEVC parameter sets changed within generation");
            }
            let frame = parsed.frame(meta, sequence, stamp)?;
            active.parameters.check_picture(frame.record()?)?;
            active.sequence = sequence;
            active.capture_us = stamp.capture_us;
            return Ok(Produced::Frame(frame));
        }

        let config = match (&self.header, parsed.sets) {
            (None, None) => return Err("first HEVC picture lacks VPS/SPS/PPS"),
            (None, Some(sets)) => sets.owned(meta),
            (Some(header), None) => header.clone(),
            (Some(header), Some(sets)) => {
                if !sets.same_sequence(header) {
                    return Err("HEVC in-band VPS/SPS conflict with sequence header");
                }
                let mut chosen = header.clone();
                if sets.pps != header.pps.as_ref() {
                    if pps_id(sets.pps)? == pps_id(&header.pps)? {
                        return Err("conflicting HEVC PPS for the same ID");
                    }
                    chosen.pps = sets.pps.into();
                }
                chosen
            }
        };
        // No state change until the selected triplet and *every* slice agree.
        let parameters = Parameters::validate(config.record()?)?;
        let first = parsed.frame(meta, sequence, stamp)?;
        parameters.check_picture(first.record()?)?;
        self.active = Some(Active {
            config: config.clone(),
            parameters,
            sequence,
            capture_us: stamp.capture_us,
        });
        Ok(Produced::Bootstrap { config, first })
    }
}

#[derive(Clone, Copy)]
struct Sets<'a> {
    vps: &'a [u8],
    sps: &'a [u8],
    pps: &'a [u8],
}

impl Sets<'_> {
    fn owned(self, meta: ConfigMeta) -> OwnedConfig {
        OwnedConfig {
            meta,
            vps: Some(self.vps.into()),
            sps: self.sps.into(),
            pps: self.pps.into(),
        }
    }

    fn same_sequence(self, config: &OwnedConfig) -> bool {
        config.vps.as_deref() == Some(self.vps) && self.sps == config.sps.as_ref()
    }

    fn matches(self, config: &OwnedConfig) -> bool {
        self.same_sequence(config) && self.pps == config.pps.as_ref()
    }
}

#[derive(Default)]
struct Parsed<'a> {
    sets: Option<Sets<'a>>,
    nals: Vec<&'a [u8]>,
    length: usize,
    idr: bool,
}

impl<'a> Parsed<'a> {
    fn annex_b(bytes: &'a [u8], header: bool) -> Result<Self> {
        let mut parsed = Self::default();
        let mut sets = [&[][..]; 3];
        let mut count = 0;
        let mut accept = |nal: &'a [u8]| -> Result<()> {
            if nal.len() < 3 || nal[0] & 0x81 != 0 || nal[1] != 1 {
                return Err("invalid, multilayer or temporal HEVC NAL");
            }
            if count + parsed.nals.len() >= video::MAX_NALS {
                return Err("excessive HEVC NAL count");
            }
            let kind = nal[0] >> 1;
            if matches!(kind, 32..=34) {
                // Only a leading AUD may precede the complete, ordered triplet.
                if usize::from(kind - 32) != count
                    || nal.len() > video::MAX_PARAMETER_SET_BYTES
                    || parsed.nals.last().is_some_and(|n| n[0] >> 1 != 35)
                {
                    return Err("late, duplicate, out-of-order or oversized HEVC parameter set");
                }
                sets[count] = nal;
                count += 1;
                return Ok(());
            }
            if header || (kind == 35 && (count != 0 || !parsed.nals.is_empty())) {
                return Err("unexpected HEVC header NAL or misplaced delimiter");
            }
            parsed.idr |= matches!(kind, 19 | 20);
            parsed.length = parsed
                .length
                .checked_add(nal.len() + 4)
                .filter(|&len| len <= video::MAX_AU_BYTES)
                .ok_or("normalized HEVC access unit exceeds 4 MiB")?;
            parsed.nals.push(nal);
            Ok(())
        };
        let mut start = None;
        let mut zeros = 0;
        for (i, &byte) in bytes.iter().enumerate() {
            if byte == 1 && zeros >= 2 {
                if let Some(at) = start {
                    accept(&bytes[at..i - zeros])?;
                } else if i != zeros {
                    return Err("unexpected bytes before HEVC Annex B prefix");
                }
                start = Some(i + 1);
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
        }
        let at = start.ok_or("missing HEVC Annex B prefix")?;
        accept(&bytes[at..bytes.len() - zeros])?;
        match count {
            0 => (),
            3 => {
                let [vps, sps, pps] = sets;
                parsed.sets = Some(Sets { vps, sps, pps });
            }
            _ => return Err("incomplete HEVC VPS/SPS/PPS"),
        }
        Ok(parsed)
    }

    fn frame(self, meta: ConfigMeta, sequence: u64, stamp: Stamp) -> Result<OwnedAu> {
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(self.length)
            .map_err(|_| "could not allocate bounded HEVC access unit")?;
        for nal in self.nals {
            bytes.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            bytes.extend_from_slice(nal);
        }
        Ok(OwnedAu::new(
            VideoCodec::Hevc,
            meta,
            sequence,
            stamp,
            self.idr,
            bytes,
        ))
    }
}
