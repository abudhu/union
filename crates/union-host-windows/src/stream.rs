//! Portable decisions for the narrow Media Foundation streaming contract.
#[path = "stream_hevc.rs"]
mod hevc;
#[path = "stream_picture.rs"]
mod picture;

use crate::codec;
use std::sync::Arc;
use std::time::{Duration, Instant};
use union_core::video::{
    self, AccessUnit, AuMeta, CodecConfig, ColorMatrix, ColorRange, ConfigMeta, VideoCodec,
};

type Result<T> = std::result::Result<T, &'static str>;
const MAX_CREDITS: u8 = 64; // Credits are counters, not sample references.
// Allow one bounded group of in-band parameter sets. Independently cap the
// normalized AU: replacing three-byte start codes with lengths can grow it.
pub const fn max_source_bytes(codec: VideoCodec) -> usize {
    let sets = match codec {
        VideoCodec::H264 => 2,
        VideoCodec::Hevc => 3,
    };
    video::MAX_AU_BYTES + sets * (video::MAX_PARAMETER_SET_BYTES + 4)
}

#[derive(Debug)]
pub struct SourceSizeError(VideoCodec, usize);

impl SourceSizeError {
    fn message(&self) -> &'static str {
        match self.0 {
            VideoCodec::H264 => "empty or oversized native H.264 sample",
            VideoCodec::Hevc => "empty or oversized native HEVC sample",
        }
    }
}

impl std::fmt::Display for SourceSizeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = if self.1 == 0 { "zero" } else { "above_cap" };
        write!(
            f,
            "{}: advertised_bytes={}, reason={reason}, cap_bytes={}",
            self.message(),
            self.1,
            max_source_bytes(self.0),
        )
    }
}

pub fn validate_source_size(
    codec: VideoCodec,
    len: usize,
) -> std::result::Result<(), SourceSizeError> {
    if !(1..=max_source_bytes(codec)).contains(&len) {
        return Err(SourceSizeError(codec, len));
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

// The writer and the running generation share one immutable copy of each set.
#[derive(Clone)]
pub struct OwnedConfig {
    meta: ConfigMeta,
    vps: Option<Arc<[u8]>>,
    sps: Arc<[u8]>,
    pps: Arc<[u8]>,
}
impl OwnedConfig {
    pub fn record(&self) -> Result<CodecConfig<'_>> {
        match &self.vps {
            Some(vps) => CodecConfig::hevc(self.meta, vps, &self.sps, &self.pps)
                .map_err(|_| "invalid B3 HEVC VPS/SPS/PPS config"),
            None => CodecConfig::new(self.meta, &self.sps, &self.pps)
                .map_err(|_| "invalid B3 SPS/PPS config"),
        }
    }
}

pub struct OwnedAu {
    codec: VideoCodec,
    meta: AuMeta,
    bytes: Vec<u8>,
}
impl OwnedAu {
    fn new(
        codec: VideoCodec,
        config: ConfigMeta,
        sequence: u64,
        stamp: Stamp,
        keyframe: bool,
        bytes: Vec<u8>,
    ) -> Self {
        Self {
            codec,
            meta: AuMeta {
                generation: config.generation,
                sequence,
                config_id: config.config_id,
                capture_us: stamp.capture_us,
                duration_us: stamp.duration_us,
                keyframe,
            },
            bytes,
        }
    }

    /// Already validated by GenerationConfig. No payload copy or second scan.
    pub fn description(&self) -> (AuMeta, usize) {
        (self.meta, self.bytes.len())
    }

    pub fn record(&self) -> Result<AccessUnit<'_>> {
        match self.codec {
            VideoCodec::H264 => {
                AccessUnit::new(self.meta, &self.bytes).map_err(|_| "invalid B3 AVCC access unit")
            }
            VideoCodec::Hevc => {
                AccessUnit::hevc(self.meta, &self.bytes).map_err(|_| "invalid B3 HEVC access unit")
            }
        }
    }
}

#[derive(Clone)]
struct H264Config {
    owned: OwnedConfig,
    parameters: picture::Parameters,
}

enum Format {
    H264 {
        header: Option<H264Config>,
        established: Option<H264Config>,
    },
    Hevc(hevc::State),
}

pub struct GenerationConfig {
    meta: ConfigMeta,
    format: Format,
}
impl GenerationConfig {
    pub fn new(generation: u64, width: u16, height: u16) -> Result<Self> {
        Self::with_format(
            generation,
            width,
            height,
            Format::H264 {
                header: None,
                established: None,
            },
        )
    }

    pub fn new_hevc(generation: u64, width: u16, height: u16) -> Result<Self> {
        Self::with_format(
            generation,
            width,
            height,
            Format::Hevc(hevc::State::default()),
        )
    }

    fn with_format(generation: u64, width: u16, height: u16, format: Format) -> Result<Self> {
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
            format,
        })
    }

    pub fn codec(&self) -> VideoCodec {
        match self.format {
            Format::H264 { .. } => VideoCodec::H264,
            Format::Hevc(_) => VideoCodec::Hevc,
        }
    }

    pub fn update_hevc_header(&mut self, bytes: &[u8]) -> Result<()> {
        let Format::Hevc(state) = &mut self.format else {
            return Err("HEVC sequence header in H.264 generation");
        };
        state.update_header(self.meta, bytes)
    }

    pub fn update_header(&mut self, header: codec::CodecConfig) -> Result<()> {
        let Format::H264 {
            header: current,
            established,
        } = &mut self.format
        else {
            return Err("H.264 sequence header in HEVC generation");
        };
        if header.length_size.is_some() {
            return Err(
                "avcC sequence header unsupported by frame-aligned MF H264 Annex B producer",
            );
        }
        if let Some(known) = current.as_ref().or(established.as_ref()) {
            let old = &known.owned;
            if !matches!(header.sps.as_slice(), [sps] if sps.as_slice() == old.sps.as_ref())
                || !matches!(header.pps.as_slice(), [pps] if pps.as_slice() == old.pps.as_ref())
            {
                return Err("MFT sequence header changed within generation");
            }
        } else {
            *current = Some(H264Config::new(self.meta, &header.sps, &header.pps)?);
        }
        Ok(())
    }

    pub fn sample(
        &mut self,
        sequence: u64,
        stamp: Stamp,
        source: &[u8],
        clean: Option<bool>,
    ) -> Result<Produced> {
        validate_source_size(self.codec(), source.len()).map_err(|error| error.message())?;
        let (header, established) = match &mut self.format {
            Format::H264 {
                header,
                established,
            } => (header, established),
            Format::Hevc(state) => return state.sample(self.meta, sequence, stamp, source, clean),
        };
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
        let (bootstrap, parameters) = match (established.as_ref(), sequence) {
            (Some(known), 1..) => {
                check_in_band(&known.owned, &parsed)?;
                (None, known.parameters)
            }
            (None, 0) => {
                let config = match header.as_ref() {
                    Some(header) => {
                        check_in_band(&header.owned, &parsed)?;
                        header.clone()
                    }
                    None => H264Config::new(self.meta, &parsed.sps, &parsed.pps)?,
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
        let frame = OwnedAu::new(
            VideoCodec::H264,
            self.meta,
            sequence,
            stamp,
            keyframe,
            bytes,
        );
        frame.record()?;
        if let Some(checked) = bootstrap {
            let config = checked.owned.clone();
            *established = Some(checked);
            *header = None;
            Ok(Produced::Bootstrap {
                config,
                first: frame,
            })
        } else {
            Ok(Produced::Frame(frame))
        }
    }
}

impl H264Config {
    fn new(meta: ConfigMeta, sps: &[Vec<u8>], pps: &[Vec<u8>]) -> Result<Self> {
        let ([sps], [pps]) = (sps, pps) else {
            return Err("requires exactly one SPS/PPS pair");
        };
        CodecConfig::new(meta, sps, pps).map_err(|_| "invalid B3 SPS/PPS config")?;
        let parameters = picture::Parameters::new(sps, pps, meta.width, meta.height)?;
        Ok(Self {
            owned: OwnedConfig {
                meta,
                vps: None,
                sps: sps.as_slice().into(),
                pps: pps.as_slice().into(),
            },
            parameters,
        })
    }
}

fn check_in_band(config: &OwnedConfig, parsed: &codec::ParsedH264<'_>) -> Result<()> {
    for (nals, known) in [(&parsed.sps, &config.sps), (&parsed.pps, &config.pps)] {
        if !nals.is_empty() && !matches!(nals.as_slice(), [nal] if nal.as_slice() == known.as_ref())
        {
            return Err("in-band SPS/PPS changed or duplicated within generation");
        }
    }
    Ok(())
}
