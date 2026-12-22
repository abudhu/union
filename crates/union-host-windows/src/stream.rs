//! Portable decisions for the narrow Media Foundation streaming contract.
#[path = "stream_picture.rs"]
mod picture;

use crate::codec;
use std::time::{Duration, Instant};
use union_core::video::{
    self, AccessUnit, AuMeta, CodecConfig, ColorMatrix, ColorRange, ConfigMeta,
};

type Result<T> = std::result::Result<T, &'static str>;
const MAX_CREDITS: u8 = 64; // Credits are counters, not sample references.
// Allow one bounded in-band SPS/PPS pair in addition to the AU. Both lengths
// are checked independently; Annex B -> AVCC can grow when using 3-byte codes.
pub const MAX_SOURCE_BYTES: usize = video::MAX_AU_BYTES + 2 * (video::MAX_PARAMETER_SET_BYTES + 4);
const SOURCE_SIZE_ERROR: &str = "empty or oversized native H.264 sample";

#[derive(Debug)]
pub struct SourceSizeError(usize);

impl std::fmt::Display for SourceSizeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = if self.0 == 0 { "zero" } else { "above_cap" };
        write!(
            f,
            "{SOURCE_SIZE_ERROR}: advertised_bytes={}, reason={reason}, cap_bytes={MAX_SOURCE_BYTES}",
            self.0,
        )
    }
}

pub fn validate_source_size(len: usize) -> std::result::Result<(), SourceSizeError> {
    if !(1..=MAX_SOURCE_BYTES).contains(&len) {
        return Err(SourceSizeError(len));
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub struct Deadline(Instant);
impl Deadline {
    pub fn new(now: Instant, overall: Instant, budget: Duration) -> Self {
        Self(
            now.checked_add(budget)
                .map_or(overall, |end| end.min(overall)),
        )
    }

    pub fn remaining(self, now: Instant) -> Result<Duration> {
        self.0
            .checked_duration_since(now)
            .filter(|left| !left.is_zero())
            .ok_or("hardware MFT phase deadline expired")
    }
}

/// MF stores an unsigned rational in the high/low halves. Do not accept
/// fractional rates via truncating division (e.g. 60000/1001).
pub fn check_frame_rate(expected: union_core::session::ViewRate, packed: u64) -> Result<()> {
    let numerator = packed >> 32;
    let denominator = packed & u64::from(u32::MAX);
    if denominator == 0 || numerator != denominator * expected as u64 {
        return Err("hardware MFT changed requested frame rate");
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub struct Stamp {
    pub capture_us: u64,
    pub duration_us: u32,
}
impl Stamp {
    pub fn native(self) -> Result<(i64, i64)> {
        let time = i64::try_from(self.capture_us)
            .ok()
            .and_then(|us| us.checked_mul(10));
        match (time, self.duration_us) {
            (Some(time), duration)
                if duration != 0 && time.checked_add(i64::from(duration) * 10).is_some() =>
            {
                Ok((time, i64::from(duration) * 10))
            }
            _ => Err("unrepresentable Media Foundation time/duration"),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Event {
    NeedInput,
    HaveOutput,
    DrainComplete,
}

#[derive(Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Running,
    Draining,
    Drained,
}

#[derive(Default)]
pub struct Flow {
    phase: Phase,
    credits: u8,
    next: u64,
    last_capture: Option<u64>,
    pending: Option<Stamp>,
    output_event: bool,
}
impl Flow {
    pub fn has_credit(&self) -> bool {
        self.credits != 0
    }

    pub fn event(&mut self, event: Event) -> Result<()> {
        match event {
            Event::NeedInput if self.phase == Phase::Draining => Ok(()),
            Event::NeedInput if self.phase == Phase::Running && self.credits < MAX_CREDITS => {
                self.credits += 1;
                Ok(())
            }
            Event::HaveOutput
                if self.phase == Phase::Running && self.pending.is_some() && !self.output_event =>
            {
                self.output_event = true;
                Ok(())
            }
            Event::DrainComplete if self.phase == Phase::Draining && self.pending.is_none() => {
                self.phase = Phase::Drained;
                Ok(())
            }
            _ => Err("unexpected MFT event for current input/output/drain state"),
        }
    }

    pub fn submit(&mut self, stamp: Stamp) -> Result<u64> {
        if self.phase != Phase::Running || !self.has_credit() || self.pending.is_some() {
            return Err("submission requires NeedInput credit and an empty encoder slot");
        }
        stamp.native()?;
        if self
            .last_capture
            .is_some_and(|last| stamp.capture_us <= last)
        {
            return Err("input timestamps must strictly increase");
        }
        let sequence = self.next;
        self.next = sequence
            .checked_add(1)
            .ok_or("encoder sequence exhausted")?;
        self.credits -= 1;
        self.pending = Some(stamp);
        self.last_capture = Some(stamp.capture_us);
        Ok(sequence)
    }

    pub fn check_output(&self, native: (i64, i64)) -> Result<()> {
        if self.output_event && self.pending.map(Stamp::native).transpose()? == Some(native) {
            return Ok(());
        }
        Err("output lacks HaveOutput or does not match pending sample time/duration")
    }

    pub fn complete_output(&mut self) {
        self.pending = None;
        self.output_event = false;
    }

    pub fn request_drain(&mut self) -> Result<()> {
        if self.phase != Phase::Running || self.pending.is_some() || self.next == 0 {
            return Err("retirement requires an active generation with no outstanding sample");
        }
        self.credits = 0;
        self.phase = Phase::Draining;
        Ok(())
    }
}

// Own the bootstrap bytes, but expose a config and IDR separately so the
// typed writer can send the exact config before publishing the first AU.
pub enum Produced {
    Bootstrap { config: OwnedConfig, first: OwnedAu },
    Frame(OwnedAu),
}

#[derive(Clone)]
pub struct OwnedConfig {
    meta: ConfigMeta,
    sps: Vec<u8>,
    pps: Vec<u8>,
    // The checked syntax always travels with the exact bytes it describes.
    parameters: picture::Parameters,
}
impl OwnedConfig {
    pub fn record(&self) -> Result<CodecConfig<'_>> {
        CodecConfig::new(self.meta, &self.sps, &self.pps).map_err(|_| "invalid B3 SPS/PPS config")
    }
}

pub struct OwnedAu {
    meta: AuMeta,
    bytes: Vec<u8>,
}
impl OwnedAu {
    /// Already validated by GenerationConfig. No payload copy or second scan.
    pub fn description(&self) -> (AuMeta, usize) {
        (self.meta, self.bytes.len())
    }

    pub fn record(&self) -> Result<AccessUnit<'_>> {
        AccessUnit::new(self.meta, &self.bytes).map_err(|_| "invalid B3 AVCC access unit")
    }
}

pub struct GenerationConfig {
    meta: ConfigMeta,
    header: Option<OwnedConfig>,
    established: Option<OwnedConfig>,
}
impl GenerationConfig {
    pub fn new(generation: u64, width: u16, height: u16) -> Result<Self> {
        if generation == 0
            || [width, height]
                .into_iter()
                .any(|d| d == 0 || !d.is_multiple_of(2))
        {
            return Err("invalid generation or NV12 dimensions");
        }
        Ok(Self {
            meta: ConfigMeta {
                generation,
                config_id: 1,
                width,
                height,
                range: ColorRange::Limited,
                matrix: ColorMatrix::Bt709,
            },
            header: None,
            established: None,
        })
    }

    pub fn update_header(&mut self, header: codec::CodecConfig) -> Result<()> {
        if header.length_size.is_some() {
            return Err(
                "avcC sequence header unsupported by frame-aligned MF H264 Annex B producer",
            );
        }
        let annex = self.config(&header.sps, &header.pps)?;
        if self
            .header
            .iter()
            .chain(&self.established)
            .any(|old| old.sps != annex.sps || old.pps != annex.pps)
        {
            return Err("MFT sequence header changed within generation");
        }
        self.header = Some(annex);
        Ok(())
    }

    fn config(&self, sps: &[Vec<u8>], pps: &[Vec<u8>]) -> Result<OwnedConfig> {
        let ([sps], [pps]) = (sps, pps) else {
            return Err("requires exactly one SPS/PPS pair");
        };
        CodecConfig::new(self.meta, sps, pps).map_err(|_| "invalid B3 SPS/PPS config")?;
        let parameters = picture::Parameters::new(sps, pps, self.meta.width, self.meta.height)?;
        Ok(OwnedConfig {
            meta: self.meta,
            sps: sps.clone(),
            pps: pps.clone(),
            parameters,
        })
    }

    pub fn sample(
        &mut self,
        sequence: u64,
        stamp: Stamp,
        source: &[u8],
        clean: Option<bool>,
    ) -> Result<Produced> {
        validate_source_size(source.len()).map_err(|_| SOURCE_SIZE_ERROR)?;
        // MFVideoFormat_H264 is the explicitly negotiated frame-aligned type.
        // Never reinterpret malformed Annex B as AVCC, even after an IDR.
        let parsed = codec::parse_h264(source, None)?;
        let mut seen_picture = false;
        for &kind in &parsed.nal_types {
            seen_picture |= matches!(kind, 1..=5);
            if seen_picture && kind == 6 {
                return Err("SEI must precede picture data in one MFT sample");
            }
            if seen_picture && matches!(kind, 7 | 8) {
                return Err("parameter sets follow picture data in one MFT sample");
            }
        }
        let keyframe = parsed.first_idr.is_some();
        if clean.is_some_and(|clean| clean != keyframe) || (sequence == 0 && !keyframe) {
            return Err("H.264 clean-point mismatch or missing initial IDR");
        }
        let (bootstrap, parameters) = match (&self.established, sequence) {
            (Some(known), 1..) => {
                check_in_band(known, &parsed)?;
                (None, known.parameters)
            }
            (None, 0) => {
                let config = match &self.header {
                    Some(header) => {
                        check_in_band(header, &parsed)?;
                        header.clone()
                    }
                    None => self.config(&parsed.sps, &parsed.pps)?,
                };
                let parameters = config.parameters;
                (Some(config), parameters)
            }
            _ => return Err("generation must begin with one bootstrap"),
        };
        let non_config = || {
            parsed
                .nals
                .iter()
                .copied()
                .filter(|nal| !matches!(nal[0] & 31, 7 | 8))
        };
        let mut shape = picture::Shape::default();
        let len = non_config().try_fold(0usize, |total, nal| {
            let total = total
                .checked_add(4 + nal.len())
                .filter(|&len| len <= video::MAX_AU_BYTES)
                .ok_or("AVCC access unit exceeds 4 MiB")?;
            parameters.check_slice(nal, &mut shape)?;
            Ok(total)
        })?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(len)
            .map_err(|_| "could not allocate bounded AVCC buffer")?;
        for nal in non_config() {
            bytes.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            bytes.extend_from_slice(nal);
        }
        let frame = OwnedAu {
            meta: AuMeta {
                generation: self.meta.generation,
                sequence,
                config_id: self.meta.config_id,
                capture_us: stamp.capture_us,
                duration_us: stamp.duration_us,
                keyframe,
            },
            bytes,
        };
        frame.record()?;
        if let Some(config) = bootstrap {
            self.established = Some(config.clone());
            Ok(Produced::Bootstrap {
                config,
                first: frame,
            })
        } else {
            Ok(Produced::Frame(frame))
        }
    }
}

fn check_in_band(config: &OwnedConfig, parsed: &codec::ParsedH264<'_>) -> Result<()> {
    for (nals, known) in [(&parsed.sps, &config.sps), (&parsed.pps, &config.pps)] {
        if !nals.is_empty() && !matches!(nals.as_slice(), [nal] if nal == known) {
            return Err("in-band SPS/PPS changed or duplicated within generation");
        }
    }
    Ok(())
}
