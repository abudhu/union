//! Owner-thread async hardware MFT producer. No callback, detached worker,
//! capture, file payload or network. COM calls can block: the CLI watchdog
//! remains the outer bound on the driver, not a graceful-cleanup substitute.
#[cfg(target_arch = "aarch64")]
#[path = "windows_benchmark.rs"]
mod benchmark;
#[cfg(target_arch = "aarch64")]
pub(in crate::windows_probe) use benchmark::run as benchmark;
#[path = "windows_loopback.rs"]
mod loopback;

use super::{
    Activations, ActiveEncoder, InputPixels, MappedBgraRows, api, codec, copy_output_sample,
    evidence, fixture, fixture_card,
    gpu::{GpuInput, exact},
    header_from_type, input_info, input_sample, negotiate, output_event, output_format,
    preflight_output_sample, prepare_transform, raw_header, set_camera_record, unexpected,
    verify_camera_record,
};
use crate::report::{
    Report, STREAM_FRAMES, STREAM_GENERATIONS, STREAM_SOURCE, Stage, StreamProbe,
    live_boundary::{
        Admission, EncodeFailure, EncoderAdmission, Recovery, RetiredRecovery,
        live_input::{Credit, InputWindow, Preparation},
        wait_for_submitted_output,
    },
};
use crate::stream::{self, Deadline, Event, Flow, GenerationConfig, Produced, Stamp};
use std::time::{Duration, Instant};
use union_core::{
    session::{INITIAL_GENERATION, LAST_VIEW_GENERATION, ViewRate},
    video::{FRAME_AGE_LIMIT_US, VideoCodec},
};
use windows::Win32::Foundation::E_NOTIMPL;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Media::MediaFoundation::*;
use windows::core::{Error, GUID, Interface, Result};

const PHASE_BUDGET: Duration = Duration::from_secs(2);
const MAX_EVENTS_PER_PHASE: u16 = 256;

fn unsupported(detail: &str) -> Error {
    Error::new(E_NOTIMPL, detail)
}

#[derive(Default)]
pub(in crate::windows_probe) struct EncoderEvidence {
    pub(in crate::windows_probe) clsid: Option<String>,
    pub(in crate::windows_probe) async_runtime: Option<bool>,
    pub(in crate::windows_probe) camera_record_verified: bool,
    pub(in crate::windows_probe) verified_rate: Option<ViewRate>,
    pub(in crate::windows_probe) verified_bitrate_bps: Option<u32>,
    pub(in crate::windows_probe) submitted: u64,
    pub(in crate::windows_probe) last_input: Option<(Instant, Instant)>,
    pub(in crate::windows_probe) need_input: u64,
    pub(in crate::windows_probe) have_output: u64,
    pub cleanup_errors: Vec<String>,
}

pub(in crate::windows_probe) struct HardwareEncoder<'a, 'owner> {
    // Dropped before the activated transform is shut down, with no callbacks.
    events: Option<IMFMediaEventGenerator>,
    active: ActiveEncoder,
    // The exclusive borrow prevents simultaneous MFT activation/restart and
    // retains the COM/MF lifetime. Activations is !Send (owns the COM array).
    owner: &'a mut Activations<'owner>,
    input: u32,
    output: u32,
    width: u16,
    height: u16,
    size: u32,
    rate: ViewRate,
    bitrate: crate::cli::Bitrate,
    flow: Flow,
    config: GenerationConfig,
    state: EncodeState,
}

pub(in crate::windows_probe) enum EncoderInput<'a> {
    Pixels(&'a [u8], Stamp),
    Prepared {
        sample: IMFSample,
        stamp: Stamp,
        events_left: u16,
    },
}

#[derive(PartialEq, Eq)]
enum EncodeState {
    Running,
    Failed,
    SubmittedAge,
}

/// Verified close by discard or drain. Keep the owner borrowed and poisoned
/// until the retired writer ticket is released.
pub(in crate::windows_probe) struct ClosedEncoder<'a, 'owner>(&'a mut Activations<'owner>);

impl<'a, 'owner> ClosedEncoder<'a, 'owner> {
    pub(in crate::windows_probe) fn allow_restart(
        self,
        retired_lane: &RetiredRecovery,
        live: &Admission,
    ) -> std::result::Result<&'a mut Activations<'owner>, String> {
        let _permit = retired_lane.admit_restart(live, Instant::now)?;
        self.0.stream_poisoned = false;
        Ok(self.0)
    }
}

enum Activation<'a, 'owner> {
    Next(&'a mut Activations<'owner>),
    Unpublished(ClosedEncoder<'a, 'owner>),
}

impl<'a, 'owner> HardwareEncoder<'a, 'owner> {
    pub(in crate::windows_probe) fn start(
        owner: &'a mut Activations<'owner>,
        generation: u64,
        size: (u16, u16),
        overall: Instant,
        evidence: &mut EncoderEvidence,
    ) -> Result<Self> {
        Self::start_for(
            Activation::Next(owner),
            generation,
            size,
            overall,
            evidence,
            None,
            None,
        )
    }

    pub(in crate::windows_probe) fn start_live(
        owner: &'a mut Activations<'owner>,
        generation: u64,
        size: (u16, u16),
        overall: Instant,
        evidence: &mut EncoderEvidence,
        gpu_device: Option<&ID3D11Device>,
        settings: (ViewRate, crate::cli::Bitrate, VideoCodec),
    ) -> Result<Self> {
        Self::start_for(
            Activation::Next(owner),
            generation,
            size,
            overall,
            evidence,
            Some(settings),
            gpu_device,
        )
    }

    fn start_for(
        activation: Activation<'a, 'owner>,
        generation: u64,
        size: (u16, u16),
        overall: Instant,
        evidence: &mut EncoderEvidence,
        live: Option<(ViewRate, crate::cli::Bitrate, VideoCodec)>,
        gpu_device: Option<&ID3D11Device>,
    ) -> Result<Self> {
        evidence.verified_rate = None;
        evidence.verified_bitrate_bps = None;
        evidence.camera_record_verified = false;
        let (rate, bitrate, codec) = live.unwrap_or_default();
        let deadline = Deadline::new(Instant::now(), overall, PHASE_BUDGET);
        deadline.remaining(Instant::now()).map_err(unexpected)?;
        let (width, height) = size;
        let config = match codec {
            VideoCodec::H264 => GenerationConfig::new(generation, width, height),
            VideoCodec::Hevc if gpu_device.is_some() => {
                GenerationConfig::new_hevc(generation, width, height)
            }
            VideoCodec::Hevc => return Err(unsupported("live HEVC requires DXGI NV12 input")),
        }
        .map_err(unsupported)?;
        let (w, h) = (u32::from(width), u32::from(height));
        let size = w
            .checked_mul(h)
            .and_then(|pixels| pixels.checked_add(pixels / 2))
            .filter(|&bytes| bytes as usize <= codec::MAX_FRAME_BYTES)
            .ok_or_else(|| unsupported("invalid or oversized tightly packed NV12 input"))?;
        let owner = match activation {
            Activation::Next(owner)
                if !owner.stream_poisoned && generation > owner.stream_generation =>
            {
                owner
            }
            Activation::Unpublished(ClosedEncoder(owner))
                if owner.stream_poisoned && generation == owner.stream_generation =>
            {
                owner
            }
            _ => return Err(unexpected("encoder activation without verified retirement")),
        };
        owner.stream_poisoned = true;
        owner.stream_generation = generation;
        let active = ActiveEncoder::activate(owner, &mut evidence.clsid)?;
        let clsid = active.clsid.to_u128();
        let mut this = Self {
            active,
            owner,
            events: None,
            width,
            height,
            size,
            rate,
            bitrate,
            input: 0,
            output: 0,
            flow: Flow::default(),
            config,
            state: EncodeState::Running,
        };
        let setup = (|| {
            prepare_transform(&this.active.transform, &mut evidence.async_runtime)?;
            let low_latency = if codec == VideoCodec::Hevc {
                let attributes = api("HEVC GetAttributes", unsafe {
                    this.active.transform.GetAttributes()
                })?;
                api("set HEVC MF_LOW_LATENCY", unsafe {
                    attributes.SetUINT32(&MF_LOW_LATENCY, 1)
                })?;
                Some(attributes)
            } else {
                None
            };
            if let Some(device) = gpu_device {
                this.active.gpu = Some(GpuInput::attach(
                    &this.active.transform,
                    device,
                    w,
                    h,
                    rate,
                    DXGI_FORMAT_NV12,
                )?);
                deadline.remaining(Instant::now()).map_err(unexpected)?;
            }
            let cleanup_errors = &mut evidence.cleanup_errors;
            let verified = &mut evidence.camera_record_verified;
            codec::start_stream_encoder(
                &mut this,
                match live {
                    Some((_, _, VideoCodec::H264)) => codec::Scenario::LiveH264,
                    Some((_, _, VideoCodec::Hevc)) => codec::Scenario::LiveHevc,
                    None => codec::Scenario::Default,
                },
                clsid,
                |this| set_camera_record(&this.active.transform),
                |this| {
                    this.negotiate_types(w, h)?;
                    if let Some(attributes) = low_latency
                        && api("read HEVC MF_LOW_LATENCY", unsafe {
                            attributes.GetUINT32(&MF_LOW_LATENCY)
                        })? != 1
                    {
                        return Err(unsupported("MFT did not retain HEVC MF_LOW_LATENCY"));
                    }
                    Ok(())
                },
                |_, camera| verify_camera_record(camera, cleanup_errors),
                |this, camera_record_verified| {
                    *verified = camera_record_verified;
                    deadline.remaining(Instant::now()).map_err(unexpected)?;
                    this.active.start()?;
                    deadline.remaining(Instant::now()).map_err(unexpected)?;
                    Ok(())
                },
            )
        })();
        if let Err(error) = setup {
            this.close(evidence);
            return Err(error);
        }
        if codec == VideoCodec::Hevc || rate == ViewRate::Hz60 {
            evidence.verified_rate = Some(rate);
        }
        if codec == VideoCodec::Hevc || bitrate != crate::cli::Bitrate::BASELINE {
            evidence.verified_bitrate_bps = Some(bitrate.bits_per_second());
        }
        Ok(this)
    }

    fn negotiate_types(&mut self, w: u32, h: u32) -> Result<()> {
        let (events, input, output) = negotiate(
            &self.active.transform,
            (self.size, w, h),
            self.rate,
            self.bitrate,
            self.config.codec(),
        )?;
        self.events = Some(events);
        self.input = input;
        self.output = output;
        let input_type = api("GetInputCurrentType", unsafe {
            self.active.transform.GetInputCurrentType(input)
        })?;
        self.check_type(&input_type, &MFVideoFormat_NV12)?;
        if let Some(gpu) = &mut self.active.gpu {
            // MF_MT_DEFAULT_STRIDE describes a linear representation, not
            // the opaque pitch of a DXGI surface.
            gpu.initialize(&input_type)?;
        } else if api("NV12 MF_MT_DEFAULT_STRIDE", unsafe {
            input_type.GetUINT32(&MF_MT_DEFAULT_STRIDE)
        })? != w
        {
            return Err(unsupported(
                "hardware MFT did not retain tightly packed NV12 stride",
            ));
        }
        self.refresh_output_type()
    }

    fn check_type(&self, media: &IMFMediaType, subtype: &GUID) -> Result<()> {
        let video = VideoType {
            width: self.width.into(),
            height: self.height.into(),
            rate: self.rate,
        };
        if self.config.codec() == VideoCodec::Hevc {
            if self.rate == ViewRate::Hz30 {
                video.check_rate(media)?;
            }
            match unsafe { media.GetUINT64(&MF_MT_PIXEL_ASPECT_RATIO) } {
                Ok(ratio) if ratio != 0 && ratio >> 32 == ratio & 0xffff_ffff => (),
                Err(error) if error.code() == MF_E_ATTRIBUTENOTFOUND => (),
                Ok(_) => return Err(unsupported("MFT changed HEVC pixel aspect ratio")),
                Err(error) => return api("read HEVC pixel aspect ratio", Err(error)),
            }
        }
        video.check(media, subtype)
    }
}

struct VideoType {
    width: u32,
    height: u32,
    rate: ViewRate,
}

impl VideoType {
    fn check_rate(&self, media: &IMFMediaType) -> Result<()> {
        let packed = api("read negotiated MF_MT_FRAME_RATE", unsafe {
            media.GetUINT64(&MF_MT_FRAME_RATE)
        })?;
        stream::check_frame_rate(self.rate, packed).map_err(unsupported)
    }

    fn check(&self, media: &IMFMediaType, subtype: &GUID) -> Result<()> {
        // Legacy 30 Hz H.264 probes did not require this attribute to survive.
        if self.rate == ViewRate::Hz60 {
            self.check_rate(media)?;
        }
        let expected_size = (u64::from(self.width) << 32) | u64::from(self.height);
        if api("MF_MT_MAJOR_TYPE", unsafe {
            media.GetGUID(&MF_MT_MAJOR_TYPE)
        })? != MFMediaType_Video
            || api("MF_MT_SUBTYPE", unsafe { media.GetGUID(&MF_MT_SUBTYPE) })? != *subtype
            || api("MF_MT_FRAME_SIZE", unsafe {
                media.GetUINT64(&MF_MT_FRAME_SIZE)
            })? != expected_size
        {
            return Err(unsupported(
                "MFT changed negotiated video subtype or dimensions",
            ));
        }
        for (attr, expected) in [
            (&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0),
            (&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0),
            (&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0),
            (&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0),
            (&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0),
        ] {
            match unsafe { media.GetUINT32(attr) } {
                Ok(value) if value == expected as u32 => (),
                // Compressed media types can omit color attributes. Require
                // the full progressive BT.709 contract on the raw input.
                Err(error)
                    if error.code() == MF_E_ATTRIBUTENOTFOUND
                        && (*subtype == MFVideoFormat_H264 || *subtype == MFVideoFormat_HEVC) => {}
                Ok(_) => {
                    return Err(unsupported(
                        "MFT changed negotiated progressive BT.709 limited video attributes",
                    ));
                }
                Err(error) => {
                    return api(
                        "read negotiated video color/interlace attribute",
                        Err(error),
                    );
                }
            }
        }
        Ok(())
    }
}

impl HardwareEncoder<'_, '_> {
    fn refresh_output_type(&mut self) -> Result<()> {
        let output = api("GetOutputCurrentType", unsafe {
            self.active.transform.GetOutputCurrentType(self.output)
        })?;
        let codec = self.config.codec();
        let (subtype, profile) = output_format(codec);
        self.check_type(&output, &subtype)?;
        if codec == VideoCodec::Hevc
            && api("negotiated HEVC profile", unsafe {
                output.GetUINT32(&MF_MT_MPEG2_PROFILE)
            })? != profile
        {
            return Err(unsupported(
                "hardware encoder did not retain HEVC Main 8-bit",
            ));
        }
        if codec == VideoCodec::Hevc || self.bitrate != crate::cli::Bitrate::BASELINE {
            let actual = api("negotiated MF_MT_AVG_BITRATE", unsafe {
                output.GetUINT32(&MF_MT_AVG_BITRATE)
            })?;
            if actual != self.bitrate.bits_per_second() {
                return Err(unsupported("hardware encoder changed requested bitrate"));
            }
        }
        match codec {
            VideoCodec::H264 => {
                if let Some(header) = header_from_type(&output)? {
                    self.config.update_header(header).map_err(unsupported)?;
                }
            }
            VideoCodec::Hevc => {
                if let Some(header) = raw_header(&output)? {
                    self.config
                        .update_hevc_header(&header)
                        .map_err(unsupported)?;
                }
            }
        }
        Ok(())
    }

    /// Validate and prepare an owned MF input before reserving a reference.
    /// The staging map never crosses into ProcessInput or network I/O.
    pub(in crate::windows_probe) fn prepare_live(
        &mut self,
        rows: &MappedBgraRows<'_>,
        stamp: Stamp,
        window: InputWindow<'_, impl Fn() -> Instant>,
        evidence: &mut EncoderEvidence,
    ) -> std::result::Result<Preparation<EncoderInput<'static>>, String> {
        if rows.size != (u32::from(self.width), u32::from(self.height))
            || rows.layout.nv12_len() != self.size as usize
        {
            return Err("capture size does not match negotiated NV12 input".into());
        }
        self.prepare_input(stamp, window, evidence, |encoder, evidence| {
            encoder.make_input(InputPixels::Capture(rows), stamp, evidence)
        })
    }

    pub(in crate::windows_probe) fn prepare_gpu(
        &mut self,
        texture: &ID3D11Texture2D,
        stamp: Stamp,
        window: InputWindow<'_, impl Fn() -> Instant>,
        evidence: &mut EncoderEvidence,
    ) -> std::result::Result<Preparation<EncoderInput<'static>>, String> {
        self.prepare_input(stamp, window, evidence, |encoder, _| {
            let gpu = encoder
                .active
                .gpu
                .as_mut()
                .ok_or_else(|| unexpected("DXGI input requires a GPU encoder generation"))?;
            input_info(
                &encoder.active.transform,
                encoder.input,
                encoder.size as usize,
            )?;
            gpu.sample(texture, encoder.size, stamp.native().map_err(unsupported)?)
        })
    }

    fn prepare_input(
        &mut self,
        stamp: Stamp,
        window: InputWindow<'_, impl Fn() -> Instant>,
        evidence: &mut EncoderEvidence,
        make_sample: impl FnOnce(&mut Self, &mut EncoderEvidence) -> Result<IMFSample>,
    ) -> std::result::Result<Preparation<EncoderInput<'static>>, String> {
        if self.state != EncodeState::Running {
            return Err("failed encoder generation cannot prepare live input".into());
        }
        // Once GetEvent has consumed an event, do not throw away NeedInput
        // merely because this frame expired. The window guards every start;
        // a hard deadline or any invalid event still terminates the lane.
        let now = Instant::now();
        let deadline = Deadline::new(
            now,
            window.recovery_end.unwrap_or(now + PHASE_BUDGET),
            PHASE_BUDGET,
        );
        window.prepare(
            &mut (self, evidence, MAX_EVENTS_PER_PHASE),
            |(encoder, evidence, budget)| match encoder
                .pump()
                .poll_admitted(deadline, budget, evidence)
                .map_err(|e| e.to_string())?
            {
                Some(_) => Ok(Credit::Event),
                None if encoder.flow.has_credit() => Ok(Credit::Ready),
                None => Ok(Credit::Waiting),
            },
            |(encoder, evidence, budget)| {
                let sample = make_sample(encoder, evidence).map_err(|e| e.to_string())?;
                Ok(EncoderInput::Prepared {
                    sample,
                    stamp,
                    events_left: *budget,
                })
            },
            std::thread::sleep,
        )
    }

    fn make_input(
        &self,
        pixels: InputPixels<'_>,
        stamp: Stamp,
        evidence: &mut EncoderEvidence,
    ) -> Result<IMFSample> {
        if self.active.gpu.is_some() {
            return Err(unexpected(
                "GPU encoder generation rejects system-memory input",
            ));
        }
        input_sample(
            &self.active.transform,
            self.input,
            pixels,
            stamp.native().map_err(unsupported)?,
            true,
            &mut evidence.cleanup_errors,
        )
    }

    pub(in crate::windows_probe) fn encode<P>(
        &mut self,
        nv12: &[u8],
        stamp: Stamp,
        overall: Instant,
        evidence: &mut EncoderEvidence,
        admit_submission: impl Fn() -> Result<P>,
    ) -> Result<Produced> {
        self.encode_admitted(
            EncoderInput::Pixels(nv12, stamp),
            overall,
            evidence,
            || admit_submission().map_err(EncoderAdmission::Native),
            || Ok(false),
        )
        .map_err(|error| error.into_native(|error| unexpected(&error.to_string())))
    }

    pub(in crate::windows_probe) fn encode_admitted<P>(
        &mut self,
        input: EncoderInput<'_>,
        overall: Instant,
        evidence: &mut EncoderEvidence,
        admit_submission: impl Fn() -> std::result::Result<P, EncoderAdmission<Error>>,
        on_idle: impl FnMut() -> Result<bool>,
    ) -> std::result::Result<Produced, EncodeFailure<Error>> {
        if self.state != EncodeState::Running {
            return Err(unexpected("failed encoder generation cannot accept more input").into());
        }
        let result = self.encode_next(input, overall, evidence, admit_submission, on_idle);
        self.state = match &result {
            Ok(_) => EncodeState::Running,
            Err(EncodeFailure::SubmittedAge) => EncodeState::SubmittedAge,
            Err(_) => EncodeState::Failed,
        };
        result
    }

    fn encode_next<P>(
        &mut self,
        input: EncoderInput<'_>,
        overall: Instant,
        evidence: &mut EncoderEvidence,
        admit_submission: impl Fn() -> std::result::Result<P, EncoderAdmission<Error>>,
        mut on_idle: impl FnMut() -> Result<bool>,
    ) -> std::result::Result<Produced, EncodeFailure<Error>> {
        let deadline = Deadline::new(
            Instant::now(),
            overall,
            Duration::from_micros(FRAME_AGE_LIMIT_US),
        );
        let (input, stamp, sequence, mut event_budget) = match input {
            EncoderInput::Prepared {
                sample,
                stamp,
                events_left,
            } => {
                deadline.remaining(Instant::now()).map_err(unexpected)?;
                let sequence = self.flow.submit(stamp).map_err(unsupported)?;
                (sample, stamp, sequence, events_left)
            }
            EncoderInput::Pixels(nv12, stamp) => {
                if nv12.len() != self.size as usize {
                    return Err(unsupported("wrong byte length for negotiated NV12 input").into());
                }
                let mut budget = MAX_EVENTS_PER_PHASE;
                // Drain queued events even with banked credit.
                loop {
                    let event = {
                        let _permit = admit_submission()?;
                        self.pump().poll(deadline, &mut budget, evidence)?
                    };
                    match event {
                        Some(_) => (),
                        None if self.flow.has_credit() => break,
                        None => wait(deadline)?,
                    }
                }
                let sequence = self.flow.submit(stamp).map_err(unsupported)?;
                let input = {
                    let _permit = admit_submission()?;
                    self.make_input(InputPixels::Packed(nv12), stamp, evidence)?
                };
                deadline.remaining(Instant::now()).map_err(unexpected)?;
                (input, stamp, sequence, budget)
            }
        };
        {
            let _permit = admit_submission()?;
            let start = Instant::now();
            let transform = &self.active.transform;
            // SAFETY: the owned NV12 sample remains live through ProcessInput.
            exact("ProcessInput(NeedInput NV12)", unsafe {
                (transform.vtable().ProcessInput)(transform.as_raw(), self.input, input.as_raw(), 0)
            })?;
            evidence.last_input = Some((start, Instant::now()));
        }
        evidence.submitted += 1;
        drop(input);
        wait_for_submitted_output(
            &admit_submission,
            || self.pump().poll(deadline, &mut event_budget, evidence),
            || {
                // The MFT owns its NV12 sample. Only an empty event queue
                // yields to the capture owner; after work, immediately run
                // the same ticket/age/authority guard before polling again.
                if !on_idle()? {
                    wait(deadline)?;
                }
                Ok(())
            },
        )?;
        let output = {
            let _permit = admit_submission()?;
            output_event(
                &self.active.transform,
                self.output,
                stream::max_source_bytes(self.config.codec()),
                true,
            )?
        };
        deadline.remaining(Instant::now()).map_err(unexpected)?;
        let _permit = admit_submission()?;
        let sample = output.sample()?;
        let time = api("output sample.GetSampleTime", unsafe {
            sample.GetSampleTime()
        })?;
        let duration = api("output sample.GetSampleDuration", unsafe {
            sample.GetSampleDuration()
        })?;
        self.flow
            .check_output((time, duration))
            .map_err(unsupported)?;
        if self.config.codec() == VideoCodec::Hevc {
            match unsafe { sample.GetUINT64(&MFSampleExtension_DecodeTimestamp) } {
                Ok(dts) if dts == time as u64 => (),
                Ok(_) => return Err(unsupported("HEVC output DTS differs from input PTS").into()),
                Err(error) if error.code() == MF_E_ATTRIBUTENOTFOUND => (),
                Err(error) => api("read HEVC output DTS", Err(error))?,
            }
        }
        let clean = match unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) } {
            Ok(value) => Some(value != 0),
            Err(error) if error.code() == MF_E_ATTRIBUTENOTFOUND => None,
            Err(error) => api("MFSampleExtension_CleanPoint", Err(error))?,
        };
        match unsafe { sample.GetUINT32(&MFSampleExtension_Discontinuity) } {
            Ok(value) if value != 0 && sequence != 0 => {
                return Err(unsupported("encoder output discontinuity within generation").into());
            }
            Ok(_) => (),
            Err(error) if error.code() == MF_E_ATTRIBUTENOTFOUND => (),
            Err(error) => api("MFSampleExtension_Discontinuity", Err(error))?,
        }
        self.refresh_output_type()?;
        let len = preflight_output_sample(sample, |bytes| {
            stream::validate_source_size(self.config.codec(), bytes)
                .map_err(|error| unsupported(&format!("IMFSample.GetTotalLength: {error}")))
        })?;
        let bytes = copy_output_sample(sample, len, &mut evidence.cleanup_errors)?;
        drop(output);
        let produced = self
            .config
            .sample(sequence, stamp, &bytes, clean)
            .map_err(unsupported)?;
        deadline.remaining(Instant::now()).map_err(unexpected)?;
        self.flow.complete_output();
        Ok(produced)
    }

    fn pump(&mut self) -> Pump<'_> {
        Pump {
            active: &self.active,
            events: self.events.as_ref(),
            input: self.input,
            flow: &mut self.flow,
            benchmark: false,
        }
    }
}

// Borrow the sole event reader and credit ledger together. Both the stream
// and the offline benchmark permit only one pending sample.
struct Pump<'a> {
    active: &'a ActiveEncoder,
    events: Option<&'a IMFMediaEventGenerator>,
    input: u32,
    flow: &'a mut Flow,
    benchmark: bool,
}

impl Pump<'_> {
    fn poll(
        &mut self,
        deadline: Deadline,
        budget: &mut u16,
        evidence: &mut EncoderEvidence,
    ) -> Result<Option<Event>> {
        deadline.remaining(Instant::now()).map_err(unexpected)?;
        self.poll_admitted(deadline, budget, evidence)
    }

    fn poll_admitted(
        &mut self,
        deadline: Deadline,
        budget: &mut u16,
        evidence: &mut EncoderEvidence,
    ) -> Result<Option<Event>> {
        let events = self
            .events
            .ok_or_else(|| unexpected("MFT event source already closed"))?;
        let event = unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) };
        deadline.remaining(Instant::now()).map_err(unexpected)?;
        let event = match event {
            Ok(event) => event,
            Err(error) if error.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(None),
            Err(error) => return api("GetEvent(NO_WAIT)", Err(error)),
        };
        *budget = budget
            .checked_sub(1)
            .ok_or_else(|| unsupported("excessive MFT events in one phase"))?;
        let status = api("IMFMediaEvent.GetStatus", unsafe { event.GetStatus() })?;
        api("IMFMediaEvent status", status.ok())?;
        let kind = api("IMFMediaEvent.GetType", unsafe { event.GetType() })?;
        let event = if kind == METransformNeedInput.0 as u32 {
            evidence.need_input += 1;
            let requested = match unsafe { event.GetUINT32(&MF_EVENT_MFT_INPUT_STREAM_ID) } {
                Ok(id) => Some(id),
                Err(error) if error.code() == MF_E_ATTRIBUTENOTFOUND => None,
                Err(error) => return api("NeedInput.MF_EVENT_MFT_INPUT_STREAM_ID", Err(error)),
            };
            // Only offline: prepare_transform verified exactly one input, so
            // an omitted stream ID is unambiguous even for a new HEVC MFT.
            // An explicit mismatch always fails. Live keeps its CLSID rule.
            if !self.benchmark || requested.is_some() {
                codec::validate_need_input_stream(
                    self.active.clsid.to_u128(),
                    1,
                    self.input,
                    requested,
                )
                .map_err(unsupported)?;
            }
            Event::NeedInput
        } else if kind == METransformHaveOutput.0 as u32 {
            evidence.have_output += 1;
            Event::HaveOutput
        } else if kind == METransformDrainComplete.0 as u32 {
            Event::DrainComplete
        } else {
            return Err(unsupported(&format!("unexpected MFT event type {kind}")));
        };
        deadline.remaining(Instant::now()).map_err(unexpected)?;
        self.flow.event(event).map_err(unsupported)?;
        Ok(Some(event))
    }

    fn drain(&mut self, deadline: Deadline, evidence: &mut EncoderEvidence) -> Result<()> {
        deadline.remaining(Instant::now()).map_err(unexpected)?;
        // No outstanding sample. Drivers requiring >1 input for one output,
        // header-only samples or final samples produced only at drain fail.
        let mut event_budget = MAX_EVENTS_PER_PHASE;
        while self.poll(deadline, &mut event_budget, evidence)?.is_some() {}
        self.flow.request_drain().map_err(unexpected)?;
        self.active.message(
            "NOTIFY_END_OF_STREAM",
            MFT_MESSAGE_NOTIFY_END_OF_STREAM,
            self.input as usize,
        )?;
        deadline.remaining(Instant::now()).map_err(unexpected)?;
        self.active
            .message("COMMAND_DRAIN", MFT_MESSAGE_COMMAND_DRAIN, 0)?;
        // No event is polled after entering Draining until both messages have succeeded.
        loop {
            match self.poll(deadline, &mut event_budget, evidence)? {
                Some(Event::DrainComplete) => {
                    // Fail on any extra event already queued after completion.
                    // Poll is nonblocking and Flow rejects all events when drained.
                    self.poll(deadline, &mut event_budget, evidence)?;
                    return Ok(());
                }
                Some(_) => (),
                None => wait(deadline)?,
            }
        }
    }
}

impl<'a, 'owner> HardwareEncoder<'a, 'owner> {
    pub(in crate::windows_probe) fn close(&mut self, evidence: &mut EncoderEvidence) {
        self.state = EncodeState::Failed;
        self.events = None;
        self.active.close(&mut evidence.cleanup_errors);
    }

    pub(in crate::windows_probe) fn close_for_restart(
        self,
        discard: bool,
        deadline: Instant,
        evidence: &mut EncoderEvidence,
    ) -> Result<ClosedEncoder<'a, 'owner>> {
        if !discard {
            return self.drain_and_close(deadline, evidence);
        }
        let eligible =
            (INITIAL_GENERATION..LAST_VIEW_GENERATION).contains(&self.owner.stream_generation);
        self.discard(eligible, deadline, evidence)
    }

    pub(in crate::windows_probe) fn reprime(
        self,
        writer: &mut union_host_windows::writer::ProducerWriter,
        live: &Admission,
        recovery: Recovery,
        device: Option<&ID3D11Device>,
        evidence: &mut EncoderEvidence,
    ) -> Result<Self> {
        let generation = writer.scope().video_generation;
        let eligible = (INITIAL_GENERATION + 1..=LAST_VIEW_GENERATION).contains(&generation)
            && generation == self.owner.stream_generation;
        let size = (self.width, self.height);
        let settings = (self.rate, self.bitrate, self.config.codec());
        let closed = self.discard(
            eligible,
            recovery.deadline().min(Instant::now() + PHASE_BUDGET),
            evidence,
        )?;
        // Do not unpoison the owner, reset the stream or renegotiate the
        // generation. Only the private, pre-config writer slot may be cleared.
        writer
            .discard_expired_bootstrap()
            .map_err(|e| unexpected(&e.to_string()))?;
        let _permit = live
            .admit()
            .ok_or_else(|| unexpected("control ended during encoder replacement"))?;
        Self::start_for(
            Activation::Unpublished(closed),
            generation,
            size,
            recovery.deadline(),
            evidence,
            Some(settings),
            device,
        )
    }

    fn discard(
        mut self,
        eligible: bool,
        deadline: Instant,
        evidence: &mut EncoderEvidence,
    ) -> Result<ClosedEncoder<'a, 'owner>> {
        let eligible = eligible
            && self.state == EncodeState::SubmittedAge
            && self.events.is_some()
            && self.active.streaming
            && !self.active.closed;
        // Drop the event source first. COMMAND_FLUSH discards MFT-owned samples;
        // END_STREAMING and verified ShutdownObject retire the instance. This
        // path must not touch Flow's pending stamp or call COMMAND_DRAIN.
        self.close(evidence);
        if !eligible || !evidence.cleanup_errors.is_empty() {
            return Err(unexpected(
                "expired input discard-close not verified; refusing restart",
            ));
        }
        if Instant::now() >= deadline {
            return Err(unexpected(
                "expired input discard-close exceeded recovery deadline",
            ));
        }
        Ok(ClosedEncoder(self.owner))
    }

    pub(in crate::windows_probe) fn retire(
        self,
        overall: Instant,
        evidence: &mut EncoderEvidence,
    ) -> Result<()> {
        self.drain_and_close(overall, evidence)?.0.stream_poisoned = false;
        Ok(())
    }

    fn drain_and_close(
        mut self,
        overall: Instant,
        evidence: &mut EncoderEvidence,
    ) -> Result<ClosedEncoder<'a, 'owner>> {
        let deadline = Deadline::new(Instant::now(), overall, PHASE_BUDGET);
        let drained = if self.state == EncodeState::Running {
            self.pump().drain(deadline, evidence)
        } else {
            Err(unexpected(
                "failed encoder generation cannot drain normally",
            ))
        };
        self.close(evidence);
        drained?;
        if !evidence.cleanup_errors.is_empty() {
            return Err(unexpected(
                "encoder teardown not verified; refusing restart",
            ));
        }
        deadline.remaining(Instant::now()).map_err(unexpected)?;
        Ok(ClosedEncoder(self.owner))
    }
}

fn wait(deadline: Deadline) -> Result<()> {
    std::thread::sleep(
        deadline
            .remaining(Instant::now())
            .map_err(unexpected)?
            .min(Duration::from_millis(1)),
    );
    Ok(())
}

pub(in crate::windows_probe) fn probe(owner: &mut Activations<'_>, report: &mut Report) {
    report.encode_input_source = Some(STREAM_SOURCE.into());
    report.conversion_path = Some("SYNTHETIC_CPU_BT709_LIMITED_NV12 (RAM only)".into());
    let overall = Instant::now() + Duration::from_secs(10);
    let mut measurements = EncoderEvidence::default();
    let typed = report.mode == crate::cli::Mode::SyntheticVideoLoopback;
    let result = if typed {
        loopback::run(owner, report, overall, &mut measurements)
    } else {
        run_probe(owner, report, overall, &mut measurements)
    };
    report.selected_encoder_clsid = measurements.clsid;
    report.encoder_async_runtime = measurements.async_runtime;
    report.encoder_input_samples = measurements.submitted;
    report.need_input_events = measurements.need_input;
    report.have_output_events = measurements.have_output;
    report.cleanup_errors.extend(measurements.cleanup_errors);
    match result {
        Ok(()) if typed => {
            report.encoding = Stage::succeeded(
                "one retired hardware MFT generation; three ordered AUs admitted by the authenticated localhost B3 receiver, clean video EOF and joined shutdown; no decoder or presentation",
            );
            report.stop_reason = Some("synthetic_video_loopback_complete".into());
        }
        Ok(()) => {
            report.encoding = Stage::succeeded(
                "two retired hardware MFT generations, each producing three ordered AVCC AUs and initial SPS/PPS + IDR",
            );
            report.stop_reason = Some("synthetic_stream_complete".into());
        }
        Err(error) => {
            let detail = evidence("synthetic stream hardware H.264", &error);
            report.encoding =
                if error.code() == E_NOTIMPL || error.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                    Stage::unsupported(detail)
                } else {
                    Stage::failed(detail)
                };
            report.stop_reason = Some(
                if typed {
                    "synthetic_video_loopback_error"
                } else {
                    "synthetic_stream_error"
                }
                .into(),
            );
        }
    }
}

pub(in crate::windows_probe) const DURATION_US: u32 = ViewRate::Hz30.duration_us();
const SIZE: (u16, u16) = (fixture::WIDTH as u16, fixture::HEIGHT as u16);

fn prepare_card(report: &mut Report) -> Result<Vec<u8>> {
    let card = fixture_card::nv12_card().map_err(unexpected)?;
    report.converted_frames = 1; // One text-card conversion; later variants edit only luma.
    report.synthetic_stream = Some(StreamProbe {
        width: SIZE.0,
        height: SIZE.1,
        ..StreamProbe::default()
    });
    Ok(card)
}

fn paint_frame(nv12: &mut [u8], report: &mut Report, generation: u64, sequence: u64) {
    // Distinct frames without allocating another NV12 image: change
    // a small square of luma in limited range; leave chroma untouched.
    let w = usize::from(SIZE.0);
    let luma = 32 + ((generation - 1) * STREAM_FRAMES + sequence) as u8 * 32;
    for row in 0..32 {
        nv12[row * w..row * w + 32].fill(luma);
    }
    report
        .synthetic_stream
        .as_mut()
        .expect("stream report")
        .generated_frames += 1;
}

pub(in crate::windows_probe) fn measure_output(
    report: &mut Report,
    generation: u64,
    sequence: u64,
    stamp: Stamp,
    produced: &Produced,
) -> Result<(bool, usize)> {
    let codec = report
        .live_view
        .as_ref()
        .map_or(VideoCodec::H264, |live| live.codec);
    let owned = match produced {
        Produced::Bootstrap { config, first } if sequence == 0 => {
            let config = config.record().map_err(unexpected)?;
            if config.meta().generation != generation || config.codec() != codec {
                return Err(unexpected("bootstrap config generation or codec mismatch"));
            }
            if let Some(vps) = config.vps() {
                report.hevc_parameter_set_bytes =
                    Some([vps.len(), config.sps().len(), config.pps().len()]);
            } else {
                report.h264_sps_bytes = vec![config.sps().len()];
                report.h264_pps_bytes = vec![config.pps().len()];
            }
            if let Some(stream) = &mut report.synthetic_stream {
                stream.bootstraps += 1;
            }
            first
        }
        Produced::Frame(frame) if sequence > 0 => frame,
        _ => return Err(unexpected("unexpected bootstrap or access unit order")),
    };
    let au = owned.record().map_err(unexpected)?;
    let meta = au.meta();
    if au.codec() != codec
        || meta.generation != generation
        || meta.sequence != sequence
        || meta.capture_us != stamp.capture_us
        || meta.duration_us != stamp.duration_us
        || (sequence == 0 && !meta.keyframe)
    {
        return Err(unexpected(
            "encoded record does not match the submitted frame",
        ));
    }
    report.encoded_samples += 1;
    match codec {
        VideoCodec::H264 => report.validated_h264_samples += 1,
        VideoCodec::Hevc => report.validated_hevc_samples += 1,
    }
    report.encoded_bytes += au.avcc().len() as u64;
    Ok((meta.keyframe, au.avcc().len()))
}

fn run_probe(
    owner: &mut Activations<'_>,
    report: &mut Report,
    overall: Instant,
    evidence: &mut EncoderEvidence,
) -> Result<()> {
    let mut nv12 = prepare_card(report)?;
    let mut capture_us = 0;
    for generation in 1..=STREAM_GENERATIONS {
        let mut encoder = HardwareEncoder::start(owner, generation, SIZE, overall, evidence)?;
        let result = (|| {
            for sequence in 0..STREAM_FRAMES {
                paint_frame(&mut nv12, report, generation, sequence);
                let stamp = Stamp {
                    capture_us,
                    duration_us: DURATION_US,
                };
                let produced = encoder.encode(&nv12, stamp, overall, evidence, || Ok(()))?;
                measure_output(report, generation, sequence, stamp, &produced)?;
                capture_us += u64::from(DURATION_US);
            }
            Ok(())
        })();
        if let Err(error) = result {
            encoder.close(evidence);
            return Err(error);
        }
        encoder.retire(overall, evidence)?;
        report
            .synthetic_stream
            .as_mut()
            .expect("stream report")
            .retired_generations += 1;
    }
    report.h264_sample_layout = Some("avcc".into());
    report.encoder_drained = true;
    Ok(())
}
