//! B3 typed video records, independent of transport framing. Integers are unsigned,
//! big-endian; each input slice must be exactly one record, with no trailing bytes.
//!
//! | Tag | Fixed prefix in byte order (including tag) | Body |
//! | --- | --- | --- |
//! | 1 | tag:u8, video generation:u64, config ID:u64, width:u16, height:u16, range:u8, matrix:u8, SPS length:u16, PPS length:u16 (27 bytes) | one raw SPS then one raw PPS, no start codes or length words |
//! | 2 | tag:u8, video generation:u64, sequence:u64, config ID:u64, capture time:u64, duration:u32, flags:u8, payload length:u32 (42 bytes) | four-byte length-prefixed AVCC access unit |
//! | 3 | as tag 1 followed by VPS length:u16 | raw VPS, SPS, PPS in that order |
//! | 4 | as tag 2 | four-byte length-prefixed HEVC Main access unit |
//!
//! Codec is explicit, never sniffed. AVC wire bytes are unchanged. A sender
//! or receiver binds one codec across all generations in a session. HEVC
//! requires a fresh IDR for every bootstrap; see `hevc` for its restrictions.
//!
//! Generation and config ID are nonzero; config IDs are scoped to a video
//! generation. Dimensions are nonzero and even. Capture time and positive
//! duration are microseconds in the host's monotonic timeline; the receiver
//! never subtracts its local clock from a host timestamp. Flag bit 0 means IDR;
//! all other bits are reserved. Range codes are limited (1) and full (2); matrix
//! codes are BT.709 (1) and BT.601 (2).
//!
//! An access unit has at most 1,024 NALs. For AVC all VCL NALs must be type 1 (non-IDR)
//! or all type 5 (IDR); optional SEI, leading AUD, and filler are types 6, 9,
//! and 12. A configuration has one SPS (type 7) and one PPS (type 8), each at
//! most 4,096 bytes. Config changes require a new video generation, not in-band
//! parameter sets. Framing checks lengths, headers and IDR consistency, not
//! H.264 semantics. Adapters must verify one progressive 8-bit 4:2:0 picture per
//! sample (no B pictures or FMO), parameter set contents and associations, and
//! supported dimensions/color before using hardware.

use crate::wire::SessionId;

/// The inclusive AVCC body limit, including its NAL length words but not the record prefix.
pub const MAX_AU_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_PARAMETER_SET_BYTES: usize = 4096;
pub const MAX_NALS: usize = 1024;
pub const CONFIG_PREFIX_LEN: usize = 27;
pub const FRAME_PREFIX_LEN: usize = 42;
pub const FRAME_AGE_LIMIT_US: u64 = 250_000;

const CONFIG_TAG: u8 = 1;
const FRAME_TAG: u8 = 2;
const HEVC_CONFIG_TAG: u8 = 3;
const HEVC_FRAME_TAG: u8 = 4;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    #[default]
    H264,
    Hevc,
}

impl VideoCodec {
    pub const fn name(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoError {
    Length,
    PayloadTooLarge,
    UnsupportedRecord,
    UnsupportedFlags,
    UnsupportedColor,
    Dimensions,
    InvalidNal,
    UnsupportedNal,
    TooManyNals,
    MissingPicture,
    IdrMismatch,
    AnnexBPrefix,
    Timestamp,
    WrongSession,
    WrongControl,
    WrongGeneration,
    WrongConfig,
    WrongSequence,
    WrongCaptureTime,
    NeedIdr,
    OutputUnchecked,
    GenerationExhausted,
    SequenceExhausted,
    Retired,
    NotRetired,
    Outstanding,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ColorRange {
    Limited = 1,
    Full = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ColorMatrix {
    Bt709 = 1,
    Bt601 = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigMeta {
    pub generation: u64,
    pub config_id: u64,
    pub width: u16,
    pub height: u16,
    pub range: ColorRange,
    pub matrix: ColorMatrix,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodecConfig<'a> {
    meta: ConfigMeta,
    vps: Option<&'a [u8]>,
    sps: &'a [u8],
    pps: &'a [u8],
}

impl<'a> CodecConfig<'a> {
    pub fn new(meta: ConfigMeta, sps: &'a [u8], pps: &'a [u8]) -> Result<Self, VideoError> {
        check_ids(meta.generation, meta.config_id)?;
        if [meta.width, meta.height]
            .iter()
            .any(|d| *d == 0 || d % 2 != 0)
        {
            return Err(VideoError::Dimensions);
        }
        check_parameter_lengths(sps.len(), pps.len())?;
        for (nal, expected, minimum) in [(sps, 7, 4), (pps, 8, 2)] {
            let (kind, is_reference) = nal_header(nal)?;
            if kind != expected {
                return Err(VideoError::UnsupportedNal);
            }
            if nal.len() < minimum || !is_reference {
                return Err(VideoError::InvalidNal);
            }
        }
        Ok(Self {
            meta,
            vps: None,
            sps,
            pps,
        })
    }

    pub fn hevc(
        meta: ConfigMeta,
        vps: &'a [u8],
        sps: &'a [u8],
        pps: &'a [u8],
    ) -> Result<Self, VideoError> {
        check_ids(meta.generation, meta.config_id)?;
        if [meta.width, meta.height]
            .iter()
            .any(|d| *d == 0 || d % 2 != 0)
        {
            return Err(VideoError::Dimensions);
        }
        if meta.range != ColorRange::Limited || meta.matrix != ColorMatrix::Bt709 {
            return Err(VideoError::UnsupportedColor);
        }
        for (nal, kind) in [(vps, 32), (sps, 33), (pps, 34)] {
            if nal.len() > MAX_PARAMETER_SET_BYTES {
                return Err(VideoError::PayloadTooLarge);
            }
            if nal.len() < 3 || nal[..2] != [kind << 1, 1] {
                return Err(VideoError::InvalidNal);
            }
        }
        Ok(Self {
            meta,
            vps: Some(vps),
            sps,
            pps,
        })
    }

    pub fn vps(&self) -> Option<&'a [u8]> {
        self.vps
    }

    pub fn codec(&self) -> VideoCodec {
        if self.vps.is_some() {
            VideoCodec::Hevc
        } else {
            VideoCodec::H264
        }
    }

    pub fn meta(&self) -> ConfigMeta {
        self.meta
    }

    pub fn sps(&self) -> &'a [u8] {
        self.sps
    }

    pub fn pps(&self) -> &'a [u8] {
        self.pps
    }

    /// HEVC inserts a u16 VPS length and VPS after this common prefix.
    /// Both codecs end with the SPS and PPS.
    pub fn prefix(&self) -> [u8; CONFIG_PREFIX_LEN] {
        let mut prefix = [0; CONFIG_PREFIX_LEN];
        prefix[0] = if self.vps.is_some() {
            HEVC_CONFIG_TAG
        } else {
            CONFIG_TAG
        };
        prefix[1..9].copy_from_slice(&self.meta.generation.to_be_bytes());
        prefix[9..17].copy_from_slice(&self.meta.config_id.to_be_bytes());
        prefix[17..19].copy_from_slice(&self.meta.width.to_be_bytes());
        prefix[19..21].copy_from_slice(&self.meta.height.to_be_bytes());
        prefix[21] = self.meta.range as u8;
        prefix[22] = self.meta.matrix as u8;
        // Both lengths were checked against MAX_PARAMETER_SET_BYTES at construction.
        prefix[23..25].copy_from_slice(&(self.sps.len() as u16).to_be_bytes());
        prefix[25..27].copy_from_slice(&(self.pps.len() as u16).to_be_bytes());
        prefix
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuMeta {
    pub generation: u64,
    pub sequence: u64,
    pub config_id: u64,
    pub capture_us: u64,
    pub duration_us: u32,
    pub keyframe: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccessUnit<'a> {
    meta: AuMeta,
    codec: VideoCodec,
    avcc: &'a [u8],
}

impl<'a> AccessUnit<'a> {
    pub fn new(meta: AuMeta, avcc: &'a [u8]) -> Result<Self, VideoError> {
        Self::check_meta(meta, avcc.len())?;
        let mut bytes = avcc;
        let mut check = NalCheck::default();
        while !bytes.is_empty() {
            let len = read_u32_len(&mut bytes)?;
            let (nal, rest) = bytes.split_at_checked(len).ok_or(VideoError::Length)?;
            check.push(nal)?;
            bytes = rest;
        }
        check.finish(meta.keyframe)?;
        Ok(Self {
            meta,
            codec: VideoCodec::H264,
            avcc,
        })
    }

    pub fn hevc(meta: AuMeta, bytes: &'a [u8]) -> Result<Self, VideoError> {
        Self::check_meta(meta, bytes.len())?;
        crate::hevc::check_nals(bytes, meta.keyframe).map_err(|_| VideoError::InvalidNal)?;
        Ok(Self {
            meta,
            codec: VideoCodec::Hevc,
            avcc: bytes,
        })
    }

    pub fn codec(&self) -> VideoCodec {
        self.codec
    }

    fn check_meta(meta: AuMeta, len: usize) -> Result<(), VideoError> {
        check_au_size(len)?;
        check_ids(meta.generation, meta.config_id)?;
        if meta.duration_us == 0
            || meta
                .capture_us
                .checked_add(u64::from(meta.duration_us))
                .is_none()
        {
            return Err(VideoError::Timestamp);
        }
        Ok(())
    }

    pub fn meta(&self) -> AuMeta {
        self.meta
    }

    pub fn avcc(&self) -> &'a [u8] {
        self.avcc
    }

    /// Emit this prefix followed by `avcc()`, without copying the access unit.
    pub fn prefix(&self) -> [u8; FRAME_PREFIX_LEN] {
        let mut prefix = [0; FRAME_PREFIX_LEN];
        prefix[0] = match self.codec {
            VideoCodec::H264 => FRAME_TAG,
            VideoCodec::Hevc => HEVC_FRAME_TAG,
        };
        prefix[1..9].copy_from_slice(&self.meta.generation.to_be_bytes());
        prefix[9..17].copy_from_slice(&self.meta.sequence.to_be_bytes());
        prefix[17..25].copy_from_slice(&self.meta.config_id.to_be_bytes());
        prefix[25..33].copy_from_slice(&self.meta.capture_us.to_be_bytes());
        prefix[33..37].copy_from_slice(&self.meta.duration_us.to_be_bytes());
        prefix[37] = u8::from(self.meta.keyframe);
        // The payload cap was checked at construction and fits in u32.
        prefix[38..42].copy_from_slice(&(self.avcc.len() as u32).to_be_bytes());
        prefix
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Record<'a> {
    Config(CodecConfig<'a>),
    AccessUnit(AccessUnit<'a>),
}

impl<'a> Record<'a> {
    /// Validate one complete record without allocating or copying its body.
    pub fn decode(mut bytes: &'a [u8]) -> Result<Self, VideoError> {
        match take::<1>(&mut bytes)?[0] {
            tag @ (CONFIG_TAG | HEVC_CONFIG_TAG) => {
                let generation = u64::from_be_bytes(take(&mut bytes)?);
                let config_id = u64::from_be_bytes(take(&mut bytes)?);
                let width = u16::from_be_bytes(take(&mut bytes)?);
                let height = u16::from_be_bytes(take(&mut bytes)?);
                let range = match take::<1>(&mut bytes)?[0] {
                    1 => ColorRange::Limited,
                    2 => ColorRange::Full,
                    _ => return Err(VideoError::UnsupportedColor),
                };
                let matrix = match take::<1>(&mut bytes)?[0] {
                    1 => ColorMatrix::Bt709,
                    2 => ColorMatrix::Bt601,
                    _ => return Err(VideoError::UnsupportedColor),
                };
                let sps_len = usize::from(u16::from_be_bytes(take(&mut bytes)?));
                let pps_len = usize::from(u16::from_be_bytes(take(&mut bytes)?));
                check_parameter_lengths(sps_len, pps_len)?;
                let vps = if tag == HEVC_CONFIG_TAG {
                    let n = usize::from(u16::from_be_bytes(take(&mut bytes)?));
                    let (vps, rest) = bytes.split_at_checked(n).ok_or(VideoError::Length)?;
                    bytes = rest;
                    Some(vps)
                } else {
                    None
                };
                let (sps, pps) = bytes.split_at_checked(sps_len).ok_or(VideoError::Length)?;
                if pps.len() != pps_len {
                    return Err(VideoError::Length);
                }
                let meta = ConfigMeta {
                    generation,
                    config_id,
                    width,
                    height,
                    range,
                    matrix,
                };
                match vps {
                    Some(vps) => CodecConfig::hevc(meta, vps, sps, pps),
                    None => CodecConfig::new(meta, sps, pps),
                }
                .map(Self::Config)
            }
            tag @ (FRAME_TAG | HEVC_FRAME_TAG) => {
                let generation = u64::from_be_bytes(take(&mut bytes)?);
                let sequence = u64::from_be_bytes(take(&mut bytes)?);
                let config_id = u64::from_be_bytes(take(&mut bytes)?);
                let capture_us = u64::from_be_bytes(take(&mut bytes)?);
                let duration_us = u32::from_be_bytes(take(&mut bytes)?);
                let keyframe = match take::<1>(&mut bytes)?[0] {
                    0 => false,
                    1 => true,
                    _ => return Err(VideoError::UnsupportedFlags),
                };
                let len = read_u32_len(&mut bytes)?;
                check_au_size(len)?;
                if bytes.len() != len {
                    return Err(VideoError::Length);
                }
                let meta = AuMeta {
                    generation,
                    sequence,
                    config_id,
                    capture_us,
                    duration_us,
                    keyframe,
                };
                if tag == HEVC_FRAME_TAG {
                    AccessUnit::hevc(meta, bytes)
                } else {
                    AccessUnit::new(meta, bytes)
                }
                .map(Self::AccessUnit)
            }
            _ => Err(VideoError::UnsupportedRecord),
        }
    }
}

fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], VideoError> {
    let (prefix, rest) = bytes.split_first_chunk().ok_or(VideoError::Length)?;
    *bytes = rest;
    Ok(*prefix)
}

fn read_u32_len(bytes: &mut &[u8]) -> Result<usize, VideoError> {
    usize::try_from(u32::from_be_bytes(take(bytes)?)).map_err(|_| VideoError::PayloadTooLarge)
}

fn check_ids(generation: u64, config_id: u64) -> Result<(), VideoError> {
    if generation == 0 {
        return Err(VideoError::WrongGeneration);
    }
    if config_id == 0 {
        return Err(VideoError::WrongConfig);
    }
    Ok(())
}

fn check_au_size(len: usize) -> Result<(), VideoError> {
    if len > MAX_AU_BYTES {
        return Err(VideoError::PayloadTooLarge);
    }
    Ok(())
}

fn check_parameter_lengths(sps: usize, pps: usize) -> Result<(), VideoError> {
    if sps > MAX_PARAMETER_SET_BYTES || pps > MAX_PARAMETER_SET_BYTES {
        return Err(VideoError::PayloadTooLarge);
    }
    Ok(())
}

fn nal_header(nal: &[u8]) -> Result<(u8, bool), VideoError> {
    if nal.len() < 2 || nal[0] & 0x80 != 0 {
        return Err(VideoError::InvalidNal);
    }
    Ok((nal[0] & 31, nal[0] & 0x60 != 0))
}

#[derive(Default)]
struct NalCheck {
    count: usize,
    idr: Option<bool>,
}

impl NalCheck {
    fn push(&mut self, nal: &[u8]) -> Result<(), VideoError> {
        if self.count == MAX_NALS {
            return Err(VideoError::TooManyNals);
        }
        let (kind, reference) = nal_header(nal)?;
        match kind {
            1 | 5 => {
                let idr = kind == 5;
                if idr && !reference {
                    return Err(VideoError::InvalidNal);
                }
                if self.idr.is_some_and(|prior| prior != idr) {
                    return Err(VideoError::IdrMismatch);
                }
                self.idr = Some(idr);
            }
            6 | 9 | 12 => {
                // SEI, a single leading access-unit delimiter, and filler.
                if reference || (kind == 9 && self.count != 0) {
                    return Err(VideoError::InvalidNal);
                }
            }
            _ => return Err(VideoError::UnsupportedNal),
        }
        self.count += 1;
        Ok(())
    }

    fn finish(self, keyframe: bool) -> Result<(), VideoError> {
        if self.idr.ok_or(VideoError::MissingPicture)? != keyframe {
            return Err(VideoError::IdrMismatch);
        }
        Ok(())
    }
}

/// Convert one *known* Annex B sample containing only the allowed access-unit
/// NALs (types 1, 5, 6, 9 and 12). Accepts three- and four-byte start codes
/// and leading/trailing zero padding. Caller must extract SPS/PPS separately;
/// this does not detect MFT output format or split a byte stream into pictures.
/// Both input bytes and resulting AVCC are capped at 4 MiB. No output is
/// allocated until the first pass has validated and sized it.
pub fn annex_b_to_avcc(bytes: &[u8], keyframe: bool) -> Result<Vec<u8>, VideoError> {
    check_au_size(bytes.len())?;
    let mut check = NalCheck::default();
    let mut len = 0usize;
    visit_annex_b(bytes, |nal| {
        check.push(nal)?;
        len = len
            .checked_add(4)
            .and_then(|n| n.checked_add(nal.len()))
            .ok_or(VideoError::PayloadTooLarge)?;
        check_au_size(len)
    })?;
    check.finish(keyframe)?;

    let mut out = Vec::with_capacity(len);
    visit_annex_b(bytes, |nal| {
        // Each NAL was included in the checked total on the first pass.
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
        Ok(())
    })?;
    Ok(out)
}

fn visit_annex_b(
    mut bytes: &[u8],
    mut visit: impl FnMut(&[u8]) -> Result<(), VideoError>,
) -> Result<(), VideoError> {
    let Some((0, next)) = annex_b_delimiter(bytes) else {
        return Err(VideoError::AnnexBPrefix);
    };
    bytes = &bytes[next..];
    while let Some((end, next)) = annex_b_delimiter(bytes) {
        visit(&bytes[..end])?;
        bytes = &bytes[next..];
    }
    let end = bytes.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    visit(&bytes[..end])
}

fn annex_b_delimiter(bytes: &[u8]) -> Option<(usize, usize)> {
    let mut zeros = 0;
    for (i, &b) in bytes.iter().enumerate() {
        if b == 1 && zeros >= 2 {
            return Some((i - zeros, i + 1));
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    None
}

/// Local adapter authority, not a decoded record. Use the nonzero session ID
/// and control generation from the authenticated B2 session and the video
/// generation from trusted authorization. Snapshot this scope when binding a
/// stream, capture producer or codec, and carry it with queued work and
/// callbacks. Never derive it from a record or look up the latest scope when
/// dispatching a result from an earlier binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoScope {
    pub session_id: SessionId,
    pub control_generation: u64,
    pub video_generation: u64,
}

impl VideoScope {
    fn validate(self) -> Result<(), VideoError> {
        if self.session_id == [0; 16] {
            return Err(VideoError::WrongSession);
        }
        if self.control_generation == 0 {
            return Err(VideoError::WrongControl);
        }
        if self.video_generation == 0 {
            return Err(VideoError::WrongGeneration);
        }
        Ok(())
    }

    fn check_session(self, source: Self) -> Result<(), VideoError> {
        if source.session_id != self.session_id {
            return Err(VideoError::WrongSession);
        }
        Ok(())
    }

    fn check(self, source: Self) -> Result<(), VideoError> {
        self.check_session(source)?;
        if source.control_generation != self.control_generation {
            return Err(VideoError::WrongControl);
        }
        self.check_generation(source.video_generation)
    }

    fn check_generation(self, generation: u64) -> Result<(), VideoError> {
        if generation != self.video_generation {
            return Err(VideoError::WrongGeneration);
        }
        Ok(())
    }

    fn check_advance(self, next: Self) -> Result<(), VideoError> {
        self.check_session(next)?;
        if next.control_generation < self.control_generation {
            return Err(VideoError::WrongControl);
        }
        let generation = self
            .video_generation
            .checked_add(1)
            .ok_or(VideoError::GenerationExhausted)?;
        if next.video_generation != generation {
            return Err(VideoError::WrongGeneration);
        }
        Ok(())
    }
}

/// Ordered admission for one authenticated session. It does not own the
/// decoder or accept media from a different transport/session instance.
#[derive(Debug)]
pub struct VideoReceiver {
    scope: VideoScope,
    config_id: Option<u64>,
    codec: Option<VideoCodec>,
    next: Option<u64>,
    last_capture: Option<u64>,
    retired: bool,
}

impl VideoReceiver {
    /// The first accepted config pins the codec even while a lane is retired.
    pub fn codec(&self) -> Option<VideoCodec> {
        self.codec
    }

    pub fn new(scope: VideoScope) -> Result<Self, VideoError> {
        scope.validate()?;
        Ok(Self {
            scope,
            config_id: None,
            codec: None,
            next: Some(0),
            last_capture: None,
            retired: false,
        })
    }

    /// Install exactly one structurally valid config per generation. Pass the
    /// source scope captured at stream binding, independently of the record.
    /// Call after adapter semantic/device checks, not just after parsing.
    pub fn install_config(
        &mut self,
        source: VideoScope,
        config: CodecConfig<'_>,
    ) -> Result<(), VideoError> {
        self.scope.check(source)?;
        self.scope.check_generation(config.meta.generation)?;
        if self.retired {
            return Err(VideoError::Retired);
        }
        if self.config_id.is_some() || self.codec.is_some_and(|codec| codec != config.codec()) {
            return Err(VideoError::WrongConfig);
        }
        self.config_id = Some(config.meta.config_id);
        self.codec = Some(config.codec());
        Ok(())
    }

    /// Reserve the next decoder submission using the bound stream's source
    /// scope. The adapter owns the decoder's in-flight limit. Serialize
    /// admission and submission; retire with the source scope on a malformed
    /// current record or a failed hardware submission.
    /// Rejected data does not advance or reset authority. Sequence zero must
    /// be IDR; a later ordered IDR is an ordinary sample, not a scope change.
    pub fn accept(&mut self, source: VideoScope, au: AccessUnit<'_>) -> Result<(), VideoError> {
        let meta = au.meta;
        self.scope.check(source)?;
        self.scope.check_generation(meta.generation)?;
        if self.retired {
            return Err(VideoError::Retired);
        }
        if self.config_id != Some(meta.config_id) || self.codec != Some(au.codec()) {
            return Err(VideoError::WrongConfig);
        }
        let next = self.next.ok_or(VideoError::SequenceExhausted)?;
        if meta.sequence != next {
            return Err(VideoError::WrongSequence);
        }
        if next == 0 && !meta.keyframe {
            return Err(VideoError::NeedIdr);
        }
        if self.last_capture.is_some_and(|last| meta.capture_us < last) {
            return Err(VideoError::Timestamp);
        }
        self.next = next.checked_add(1);
        self.last_capture = Some(meta.capture_us);
        Ok(())
    }

    /// Retire only the binding that reported a decoder setup, decode or stream
    /// failure. A delayed failure on an earlier binding is a no-op error.
    pub fn retire(&mut self, source: VideoScope) -> Result<(), VideoError> {
        self.scope.check(source)?;
        self.retired = true;
        Ok(())
    }

    /// Only call from trusted authority after retiring the previous generation.
    /// Quiesce the old decoder and bind the authorized new stream. The host
    /// timestamp watermark survives; a new session requires a fresh receiver.
    pub fn advance(&mut self, next: VideoScope) -> Result<(), VideoError> {
        if !self.retired {
            return Err(VideoError::NotRetired);
        }
        self.scope.check_advance(next)?;
        self.scope = next;
        self.config_id = None;
        self.next = Some(0);
        self.retired = false;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendState {
    Running,
    /// Stop new submissions while downstream is congested; finish in order.
    Draining,
    /// Stop this reference chain. Reset its stream/decoder before continuing.
    Retired,
}

/// Sender-issued identifier for a reserved submission. Sequence zero requires
/// the adapter to send the new configuration and request/verify an IDR output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Submission {
    scope: VideoScope,
    sequence: u64,
    capture_us: u64,
}

impl Submission {
    pub fn scope(self) -> VideoScope {
        self.scope
    }

    pub fn sequence(self) -> u64 {
        self.sequence
    }

    pub fn capture_us(self) -> u64 {
        self.capture_us
    }
}

/// One latest unsubmitted capture, two submitted references, no I/O. Do not
/// recreate a sender for an already-used scope. Take each `now_us` from the
/// same host-monotonic clock as capture times inside the serialized adapter
/// path. The adapter owns the submitted captures and codec/stream work.
#[derive(Debug)]
pub struct VideoSender<T> {
    scope: VideoScope,
    config_id: Option<u64>,
    codec: Option<VideoCodec>,
    pending: Option<(u64, T)>,
    outstanding: [Option<Submission>; 2],
    head_checked: bool,
    next: Option<u64>,
    last_capture: Option<u64>,
    last_now: Option<u64>,
    state: SendState,
}

impl<T> VideoSender<T> {
    pub fn new(scope: VideoScope) -> Result<Self, VideoError> {
        scope.validate()?;
        Ok(Self {
            scope,
            config_id: None,
            codec: None,
            pending: None,
            outstanding: [None; 2],
            head_checked: false,
            next: Some(0),
            last_capture: None,
            last_now: None,
            state: SendState::Running,
        })
    }

    /// Register the current binding's trusted encoder configuration once, after
    /// semantic/device checks. Never infer it from AU metadata. The adapter
    /// must send this exact config on the bound lane before its first AU.
    pub fn install_config(
        &mut self,
        source: VideoScope,
        config: CodecConfig<'_>,
    ) -> Result<(), VideoError> {
        self.scope.check(source)?;
        self.scope.check_generation(config.meta.generation)?;
        self.check_active()?;
        if self.config_id.is_some() || self.codec.is_some_and(|codec| codec != config.codec()) {
            return Err(VideoError::WrongConfig);
        }
        self.config_id = Some(config.meta.config_id);
        self.codec = Some(config.codec());
        Ok(())
    }

    /// Keep a newer capture from the bound producer (latest wins on equal time).
    pub fn offer(
        &mut self,
        source: VideoScope,
        capture_us: u64,
        frame: T,
    ) -> Result<(), VideoError> {
        self.scope.check(source)?;
        self.check_active()?;
        if self.last_capture.is_some_and(|last| capture_us < last) {
            return Err(VideoError::Timestamp);
        }
        self.last_capture = Some(capture_us);
        self.pending = Some((capture_us, frame));
        Ok(())
    }

    /// Observe the bound writer's congestion and check age, including while
    /// stalled. This does not authorize any AU bytes; use `check_output`.
    pub fn poll(
        &mut self,
        source: VideoScope,
        now_us: u64,
        congested: bool,
    ) -> Result<SendState, VideoError> {
        self.scope.check(source)?;
        self.check_time(now_us)?;
        if self.state != SendState::Retired {
            self.state = if congested {
                SendState::Draining
            } else {
                SendState::Running
            };
        }
        Ok(self.state)
    }

    /// Reserve before handing off to the bound encoder. On failure, retire
    /// using the ticket's scope; do not recycle or skip a reserved sequence.
    pub fn submit(
        &mut self,
        source: VideoScope,
        now_us: u64,
    ) -> Result<Option<(Submission, T)>, VideoError> {
        self.scope.check(source)?;
        self.check_time(now_us)?;
        if self.state != SendState::Running || self.outstanding[1].is_some() {
            return Ok(None);
        }
        let Some((capture_us, frame)) = self.pending.take() else {
            return Ok(None);
        };
        let Some(sequence) = self.next else {
            self.retire_current();
            return Err(VideoError::SequenceExhausted);
        };
        self.next = sequence.checked_add(1);
        let ticket = Submission {
            scope: self.scope,
            sequence,
            capture_us,
        };
        let slot = usize::from(self.outstanding[0].is_some());
        self.outstanding[slot] = Some(ticket);
        Ok(Some((ticket, frame)))
    }

    /// With one serialized writer, check before writing any AU bytes and
    /// before resuming the same stalled write. A successful check covers only
    /// that record and attempt, and holds the head slot even while draining.
    /// Keep the same record and byte offset across stalls; cancel/reset a
    /// failed or retired partial write, never replay it from byte zero. Call
    /// `finish_delivered` only after the entire checked record is written.
    /// Serialize lifecycle changes with I/O so obsolete checks cannot authorize
    /// writes to a successor lane.
    ///
    /// Scope, ticket and metadata rejections do not observe the clock or change
    /// queue state. A clock failure or age over 250 ms retires the chain.
    pub fn check_output(
        &mut self,
        ticket: Submission,
        au: AccessUnit<'_>,
        now_us: u64,
    ) -> Result<(), VideoError> {
        self.check_head(ticket)?;
        self.check_active()?;
        let meta = au.meta;
        self.scope.check_generation(meta.generation)?;
        if meta.sequence != ticket.sequence {
            return Err(VideoError::WrongSequence);
        }
        if meta.capture_us != ticket.capture_us {
            return Err(VideoError::WrongCaptureTime);
        }
        if self.config_id != Some(meta.config_id) || self.codec != Some(au.codec()) {
            return Err(VideoError::WrongConfig);
        }
        if ticket.sequence == 0 && !meta.keyframe {
            return Err(VideoError::NeedIdr);
        }
        self.check_time(now_us)?;
        self.check_active()?;
        self.head_checked = true;
        Ok(())
    }

    /// Release a checked FIFO head only after successful full writer delivery,
    /// not merely encoder output. If the time check retires the chain, the
    /// ticket stays accounted for until quiesced cleanup.
    pub fn finish_delivered(
        &mut self,
        ticket: Submission,
        now_us: u64,
    ) -> Result<SendState, VideoError> {
        self.check_head(ticket)?;
        self.check_active()?;
        if !self.head_checked {
            return Err(VideoError::OutputUnchecked);
        }
        self.check_time(now_us)?;
        self.check_active()?;
        self.pop_head();
        Ok(self.state)
    }

    /// Release a retired FIFO head after the adapter has canceled/reset the
    /// writer and quiesced the abandoned native work. No clock or delivery
    /// proof is needed; the adapter must establish quiescence before calling.
    pub fn release_retired(&mut self, ticket: Submission) -> Result<(), VideoError> {
        self.check_head(ticket)?;
        if self.state != SendState::Retired {
            return Err(VideoError::NotRetired);
        }
        self.pop_head();
        Ok(())
    }

    fn check_head(&self, ticket: Submission) -> Result<(), VideoError> {
        self.scope.check(ticket.scope)?;
        if self.outstanding[0] != Some(ticket) {
            return Err(VideoError::WrongSequence);
        }
        Ok(())
    }

    fn pop_head(&mut self) {
        self.outstanding[0] = self.outstanding[1].take();
        self.head_checked = false;
    }

    fn check_active(&self) -> Result<(), VideoError> {
        if self.state == SendState::Retired {
            return Err(VideoError::Retired);
        }
        Ok(())
    }

    /// Invalidate only the binding that reported an encode/setup/stream failure.
    /// Only the unsubmitted capture is dropped; outstanding work stays
    /// accounted for until `release_retired` in submission order.
    pub fn retire(&mut self, source: VideoScope) -> Result<(), VideoError> {
        self.scope.check(source)?;
        self.retire_current();
        Ok(())
    }

    fn retire_current(&mut self) {
        self.state = SendState::Retired;
        self.pending = None;
        self.head_checked = false;
    }

    /// Reset only from trusted authority, after retirement and cleanup. Keep
    /// the host time watermark. A new authenticated session needs a new sender.
    pub fn advance(&mut self, next: VideoScope) -> Result<(), VideoError> {
        if self.state != SendState::Retired {
            return Err(VideoError::NotRetired);
        }
        if self.outstanding[0].is_some() {
            return Err(VideoError::Outstanding);
        }
        self.scope.check_advance(next)?;
        self.scope = next;
        self.config_id = None;
        self.next = Some(0);
        self.state = SendState::Running;
        Ok(())
    }

    fn check_time(&mut self, now_us: u64) -> Result<(), VideoError> {
        let pending = self.pending.as_ref().map(|(capture_us, _)| *capture_us);
        if self.last_now.is_some_and(|last| now_us < last) || pending.is_some_and(|at| now_us < at)
        {
            self.retire_current();
            return Err(VideoError::Timestamp);
        }
        self.last_now = Some(now_us);
        // Capture timestamps are ordered: the head, or the pending capture
        // if there is no head, has the largest age.
        let oldest = self.outstanding[0]
            .map(|ticket| ticket.capture_us)
            .or(pending);
        let Some(age) = now_us.checked_sub(oldest.unwrap_or(now_us)) else {
            self.retire_current();
            return Err(VideoError::Timestamp);
        };
        if age > FRAME_AGE_LIMIT_US {
            self.retire_current();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn final_sequence_is_used_once_then_never_wraps() {
        let scope = VideoScope {
            session_id: [1; 16],
            control_generation: 1,
            video_generation: 1,
        };
        let mut sender = VideoSender::new(scope).unwrap();
        // Seed the private counter near exhaustion rather than reserve 2^64 slots.
        sender.next = Some(u64::MAX);
        sender.offer(scope, 0, ()).unwrap();
        let (last, _) = sender.submit(scope, 0).unwrap().unwrap();
        assert_eq!(last.sequence(), u64::MAX);
        sender.offer(scope, 1, ()).unwrap();
        assert_eq!(sender.submit(scope, 1), Err(VideoError::SequenceExhausted));
        sender.release_retired(last).unwrap();

        let mut receiver = VideoReceiver::new(scope).unwrap();
        receiver.config_id = Some(1);
        receiver.codec = Some(VideoCodec::H264);
        receiver.next = Some(u64::MAX);
        let meta = AuMeta {
            generation: 1,
            sequence: u64::MAX,
            config_id: 1,
            capture_us: 0,
            duration_us: 1,
            keyframe: false,
        };
        let avcc = &[0, 0, 0, 2, 0x41, 0x80];
        receiver
            .accept(scope, AccessUnit::new(meta, avcc).unwrap())
            .unwrap();
        let zero = AccessUnit::new(
            AuMeta {
                sequence: 0,
                ..meta
            },
            avcc,
        )
        .unwrap();
        assert_eq!(
            receiver.accept(scope, zero),
            Err(VideoError::SequenceExhausted)
        );
    }
}
