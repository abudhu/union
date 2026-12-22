//! One offline case, one hardware activation, one outstanding picture. No
//! capture source: both the BGRA upload and compressed bytes belong to us.
use super::super::{gpu::exact, raw_header, stream_ids, video_type};
use super::{
    Activations, ActiveEncoder, Deadline, EncoderEvidence, Event, Flow, GpuInput,
    MAX_EVENTS_PER_PHASE, PHASE_BUDGET, Pump, Stamp, VideoType, api, codec, copy_output_sample,
    input_info, output_event, preflight_output_sample, prepare_transform, set_camera_record,
    unexpected, unsupported, verify_camera_record, wait,
};
use crate::codec_benchmark::{Trial, expand_p010, sample_size};
use std::time::Instant;
use union_core::codec_bench::{
    Codec, Encoded, FPS, FRAMES, Frame, HEIGHT, MAX_CASE, MAX_FRAME, MAX_HEADER, WIDTH, render,
};
use union_core::session::ViewRate;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::core::{Error, GUID, Interface, Result};

const VIDEO: VideoType = VideoType {
    width: WIDTH as u32,
    height: HEIGHT as u32,
    rate: ViewRate::Hz60,
};
const _: () = assert!(VIDEO.rate as usize == FPS && codec::MAX_CONFIG_BYTES == MAX_HEADER);

pub(in crate::windows_probe) fn run(
    activations: &Activations<'_>,
    trial: Trial,
    output: GUID,
) -> std::result::Result<Encoded, String> {
    let codec = trial.case().codec;
    let mut evidence = EncoderEvidence::default();
    let mut active = ActiveEncoder::activate(activations, &mut evidence.clsid)
        .map_err(|error| format!("activate hardware MFT: {error}"))?;
    let format = Format {
        input: if codec == Codec::Main10 {
            MFVideoFormat_P010
        } else {
            MFVideoFormat_NV12
        },
        output,
        profile: match codec {
            Codec::H264 => eAVEncH264VProfile_Base.0,
            Codec::Hevc => eAVEncH265VProfile_Main_420_8.0,
            Codec::Main10 => eAVEncH265VProfile_Main_420_10.0,
        } as u32,
        bitrate: trial.case().mbps * 1_000_000,
    };
    // Drop the event reader and every sample before flushing and detaching.
    let result = encode(&mut active, format, trial, &mut evidence).map_err(|error| {
        format!(
            "hardware MFT {:?}, camera_record_verified={}: {error}",
            active.clsid, evidence.camera_record_verified
        )
    });
    active.close(&mut evidence.cleanup_errors);
    if evidence.cleanup_errors.is_empty() {
        result
    } else {
        let detail = evidence.cleanup_errors.join("; ");
        Err(match result {
            Ok(_) => format!("encoder cleanup: {detail}"),
            Err(error) => format!("{error}; encoder cleanup: {detail}"),
        })
    }
}

struct Format {
    input: GUID,
    output: GUID,
    profile: u32,
    bitrate: u32,
}

impl Format {
    fn stride(&self) -> u32 {
        VIDEO.width
            * if self.input == MFVideoFormat_P010 {
                2
            } else {
                1
            }
    }

    fn length(&self) -> u32 {
        self.stride() * VIDEO.height * 3 / 2
    }

    fn negotiate(&self, active: &mut ActiveEncoder, input: u32, output: u32) -> Result<()> {
        let transform = &active.transform;
        let source = video_type(&self.input, VIDEO.width, VIDEO.height, VIDEO.rate)?;
        let encoded = video_type(&self.output, VIDEO.width, VIDEO.height, VIDEO.rate)?;
        unsafe {
            source.SetUINT32(&MF_MT_DEFAULT_STRIDE, self.stride())?;
            source.SetUINT32(&MF_MT_SAMPLE_SIZE, self.length())?;
            source.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;
            source.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
            encoded.SetUINT32(&MF_MT_AVG_BITRATE, self.bitrate)?;
            encoded.SetUINT32(&MF_MT_MPEG2_PROFILE, self.profile)?;
        }
        // Commit, not TEST_ONLY. The projected calls would accept S_FALSE.
        let table = transform.vtable();
        let raw = transform.as_raw();
        exact("SetOutputType", unsafe {
            (table.SetOutputType)(raw, output, encoded.as_raw(), 0)
        })?;
        exact("SetInputType", unsafe {
            (table.SetInputType)(raw, input, source.as_raw(), 0)
        })?;
        let current = api("GetInputCurrentType", unsafe {
            transform.GetInputCurrentType(input)
        })?;
        VIDEO.check(&current, &self.input)?;
        // As in the live GPU path, linear stride and size are not the pitch
        // of a DXGI surface. Validate each allocator texture in GpuInput.
        if let Some(gpu) = &mut active.gpu {
            gpu.initialize(&current)?;
        } else {
            let stride = api("system memory MF_MT_DEFAULT_STRIDE", unsafe {
                current.GetUINT32(&MF_MT_DEFAULT_STRIDE)
            })?;
            let size = match unsafe { current.GetUINT32(&MF_MT_SAMPLE_SIZE) } {
                Ok(size) => Some(size),
                Err(e) if e.code() == MF_E_ATTRIBUTENOTFOUND => None,
                Err(e) => return api("system memory MF_MT_SAMPLE_SIZE", Err(e)),
            };
            crate::codec_benchmark::check_packed_layout(stride, size, self.stride(), self.length())
                .map_err(|message| unsupported(&message))?;
        }
        Ok(())
    }

    fn verify_output(&self, transform: &IMFTransform, id: u32) -> Result<IMFMediaType> {
        let current = api("GetOutputCurrentType", unsafe {
            transform.GetOutputCurrentType(id)
        })?;
        VIDEO.check(&current, &self.output)?;
        let profile = api("read MF_MT_MPEG2_PROFILE", unsafe {
            current.GetUINT32(&MF_MT_MPEG2_PROFILE)
        })?;
        let bitrate = api("read MF_MT_AVG_BITRATE", unsafe {
            current.GetUINT32(&MF_MT_AVG_BITRATE)
        })?;
        if (profile, bitrate) != (self.profile, self.bitrate) {
            return Err(unsupported(&format!(
                "MFT changed requested profile/bitrate to {profile}/{bitrate}"
            )));
        }
        Ok(current)
    }
}

struct Upload {
    context: ID3D11DeviceContext,
    texture: ID3D11Texture2D,
}

struct Pipeline {
    upload: Option<Upload>,
    events: IMFMediaEventGenerator,
    input: u32,
    output: u32,
    format: Format,
    flow: Flow,
}

impl Upload {
    fn new(active: &mut ActiveEncoder, format: &Format) -> Result<Self> {
        let mut device = None;
        let mut context = None;
        api("D3D11CreateDevice(HARDWARE)", unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        })?;
        let device = device.ok_or_else(|| unexpected("missing D3D11 device"))?;
        let context = context.ok_or_else(|| unexpected("missing immediate context"))?;
        let mut texture = None;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: VIDEO.width,
            Height: VIDEO.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        api("CreateTexture2D(BGRA8)", unsafe {
            device.CreateTexture2D(&desc, None, Some(&mut texture))
        })?;
        let texture = texture.ok_or_else(|| unexpected("missing BGRA upload texture"))?;
        let dxgi = if format.input == MFVideoFormat_P010 {
            DXGI_FORMAT_P010
        } else {
            DXGI_FORMAT_NV12
        };
        active.gpu = Some(GpuInput::attach(
            &active.transform,
            &device,
            VIDEO.width,
            VIDEO.height,
            VIDEO.rate,
            dxgi,
        )?);
        Ok(Self { context, texture })
    }
}

impl Pipeline {
    fn new(active: &mut ActiveEncoder, format: Format, trial: Trial) -> Result<Self> {
        let upload = match trial {
            Trial::Dxgi(_) | Trial::Gop(_) => Some(Upload::new(active, &format)?),
            Trial::MemoryCheck(_) => None,
        };
        let (events, input, output) = stream_ids(&active.transform)?;
        Ok(Self {
            upload,
            events,
            input,
            output,
            format,
            flow: Flow::default(),
        })
    }

    fn pump<'a>(&'a mut self, active: &'a ActiveEncoder) -> Pump<'a> {
        Pump {
            active,
            events: Some(&self.events),
            input: self.input,
            flow: &mut self.flow,
            benchmark: true,
        }
    }

    fn frame(
        &mut self,
        active: &mut ActiveEncoder,
        evidence: &mut EncoderEvidence,
        index: usize,
        bgra: &[u8],
        remaining: usize,
    ) -> Result<(Frame, IMFMediaType)> {
        // Round absolute times, not the period: no cumulative 60 Hz drift.
        let us = |i: usize| (i * 1_000_000 / FPS) as u64;
        let stamp = Stamp {
            capture_us: us(index),
            duration_us: (us(index + 1) - us(index)) as u32,
        };
        let timing = stamp.native().map_err(unexpected)?;
        let length = self.format.length();
        let start = Instant::now();
        let deadline = phase(start);
        let (sample, operation) = if let Some(upload) = &self.upload {
            // SAFETY: render initialized all packed pixels. The protected
            // immediate context orders this upload before the GPU blit.
            unsafe {
                upload.context.UpdateSubresource(
                    &upload.texture,
                    0,
                    None,
                    bgra.as_ptr().cast(),
                    VIDEO.width * 4,
                    0,
                );
            }
            input_info(&active.transform, self.input, length as usize)?;
            let gpu = active.gpu.as_mut().expect("attached GPU");
            (
                gpu.sample(&upload.texture, length, timing)?,
                "ProcessInput(DXGI)",
            )
        } else {
            // A separate hardware activation without a DXGI manager or
            // allocator. Only this one-picture diagnostic uses CPU packing.
            let layout =
                codec::BgraLayout::packed(VIDEO.width, VIDEO.height).map_err(unexpected)?;
            let mut pixels = codec::bgra_rows_to_nv12(layout, |i| bgra.get(layout.active_row(i)?))
                .map_err(unexpected)?;
            if self.format.input == MFVideoFormat_P010 {
                expand_p010(&mut pixels);
            }
            if pixels.len() != length as usize {
                return Err(unexpected("invalid memory input extent"));
            }
            let sample = super::input_sample(
                &active.transform,
                self.input,
                super::InputPixels::Packed(&pixels),
                timing,
                false,
                &mut evidence.cleanup_errors,
            )?;
            (sample, "ProcessInput(system memory)")
        };
        let prepared = Instant::now();
        let mut budget = MAX_EVENTS_PER_PHASE;
        let output_id = self.output;
        let mut pump = self.pump(active);
        // Include all waiting for credit, even if the driver didn't request
        // the next picture while producing the preceding compressed sample.
        loop {
            match api(
                "waiting for NeedInput",
                pump.poll(deadline, &mut budget, evidence),
            )? {
                Some(_) => (),
                None if pump.flow.has_credit() => break,
                None => api("waiting for NeedInput", wait(deadline))?,
            }
        }
        pump.flow.submit(stamp).map_err(unsupported)?;
        let transform = &active.transform;
        exact(operation, unsafe {
            (transform.vtable().ProcessInput)(transform.as_raw(), pump.input, sample.as_raw(), 0)
        })?;
        drop(sample);
        loop {
            match api(
                "waiting for HaveOutput",
                pump.poll(deadline, &mut budget, evidence),
            )? {
                Some(Event::HaveOutput) => break,
                Some(_) => (),
                None => api("waiting for HaveOutput", wait(deadline))?,
            }
        }
        let output = output_event(transform, output_id, MAX_FRAME, true)?;
        let ready = Instant::now();
        api(
            "ProcessOutput completion",
            deadline.remaining(ready).map_err(unexpected),
        )?;
        let sample = output.sample()?;
        let pts = api("output GetSampleTime", unsafe { sample.GetSampleTime() })?;
        let duration = api("output GetSampleDuration", unsafe {
            sample.GetSampleDuration()
        })?;
        pump.flow.check_output((pts, duration)).map_err(|error| {
            unsupported(&format!(
                "{error}: expected {timing:?}, got ({pts}, {duration})"
            ))
        })?;
        match unsafe { sample.GetUINT64(&MFSampleExtension_DecodeTimestamp) } {
            Ok(dts) if dts == pts as u64 => (),
            Ok(_) => return Err(unsupported("output DTS differs from submitted PTS")),
            Err(error) if error.code() == MF_E_ATTRIBUTENOTFOUND => (),
            Err(error) => return api("read output DTS", Err(error)),
        }
        let len = preflight_output_sample(sample, |bytes| {
            sample_size(bytes, remaining).map_err(|message| unsupported(&message))
        })?;
        let data = copy_output_sample(sample, len, &mut evidence.cleanup_errors)?;
        pump.flow.complete_output();
        let current = self.format.verify_output(transform, output_id)?;
        let frame = Frame {
            prepare_us: prepared.duration_since(start).as_micros() as u64,
            encode_us: ready.duration_since(prepared).as_micros() as u64,
            data,
        };
        Ok((frame, current))
    }
}

fn phase(now: Instant) -> Deadline {
    Deadline::new(now, now + PHASE_BUDGET, PHASE_BUDGET)
}

// Only the experimental arm touches this property. Set after CameraRecord
// and before type commitment, then check it survived negotiation.
fn request_gop(transform: &IMFTransform, size: u32) -> Result<ICodecAPI> {
    use windows::Win32::System::Variant::VARIANT;

    let control: ICodecAPI = api("QueryInterface(ICodecAPI GOP)", transform.cast())?;
    let table = control.vtable();
    let raw = control.as_raw();
    let key = &CODECAPI_AVEncMPVGOPSize;
    // The SDK specifies VT_UI4. SetValue borrows it for this call only.
    let value = VARIANT::from(size);
    exact("GOP IsSupported", unsafe { (table.IsSupported)(raw, key) })?;
    exact("GOP IsModifiable", unsafe {
        (table.IsModifiable)(raw, key)
    })?;
    exact("GOP SetValue", unsafe {
        (table.SetValue)(raw, key, &value)
    })?;
    Ok(control)
}

fn verify_gop(control: ICodecAPI, size: u32) -> Result<()> {
    use std::mem::ManuallyDrop;
    use windows::Win32::System::Variant::{VARIANT, VT_UI4};

    // Only S_OK transfers an initialized value. Clear exactly once even
    // on a type mismatch, without coercing any other VARIANT into a u32.
    let mut value = ManuallyDrop::new(VARIANT::default());
    exact("GOP GetValue", unsafe {
        (control.vtable().GetValue)(control.as_raw(), &CODECAPI_AVEncMPVGOPSize, &mut *value)
    })?;
    let observed =
        (value.vt() == VT_UI4).then(|| unsafe { value.Anonymous.Anonymous.Anonymous.ulVal });
    exact("GOP VariantClear", unsafe {
        super::super::VariantClear(&mut *value)
    })?;
    if observed != Some(size) {
        return Err(unsupported(&format!(
            "GOP readback: requested {size}, got {observed:?}"
        )));
    }
    Ok(())
}

fn encode(
    active: &mut ActiveEncoder,
    format: Format,
    trial: Trial,
    evidence: &mut EncoderEvidence,
) -> Result<Encoded> {
    prepare_transform(&active.transform, &mut evidence.async_runtime)?;
    let attributes = unsafe { active.transform.GetAttributes()? };
    api("set MF_LOW_LATENCY", unsafe {
        attributes.SetUINT32(&MF_LOW_LATENCY, 1)
    })?;
    let mut pipeline = Pipeline::new(active, format, trial)?;
    let mut header = None;
    let clsid = active.clsid.to_u128();
    // Use the same verified scenario for the two known Qualcomm MFTs.
    // Memory controls differ in input delivery, never in scenario policy.
    codec::start_stream_encoder(
        active,
        codec::Scenario::Benchmark(trial.case().codec),
        clsid,
        |active| set_camera_record(&active.transform),
        |active| {
            let gop = match trial {
                Trial::Gop(Some(size)) => Some((request_gop(&active.transform, size)?, size)),
                _ => None,
            };
            pipeline
                .format
                .negotiate(active, pipeline.input, pipeline.output)?;
            if let Some((control, size)) = gop {
                verify_gop(control, size)?;
            }
            let output = pipeline
                .format
                .verify_output(&active.transform, pipeline.output)?;
            header = raw_header(&output)?;
            if api("read MF_LOW_LATENCY", unsafe {
                attributes.GetUINT32(&MF_LOW_LATENCY)
            })? != 1
            {
                return Err(unsupported("MFT did not retain MF_LOW_LATENCY"));
            }
            Ok(())
        },
        |_, camera| verify_camera_record(camera, &mut evidence.cleanup_errors),
        |active, verified| {
            evidence.camera_record_verified = verified;
            active.start()
        },
    )?;
    let mut bgra = vec![0; WIDTH * HEIGHT * 4];
    let count = match trial {
        Trial::Dxgi(_) => FRAMES,
        Trial::Gop(_) => 2 * FRAMES,
        Trial::MemoryCheck(_) => 1,
    };
    let mut frames = Vec::with_capacity(count);
    let mut remaining = MAX_CASE - header.as_ref().map_or(0, Vec::len);
    for index in 0..count {
        // Repeat pixels, not timestamps, across the two GOP trial passes.
        render(index % FRAMES, &mut bgra);
        let (frame, current) = pipeline
            .frame(active, evidence, index, &bgra, remaining)
            .map_err(|error| Error::new(error.code(), format!("frame {index}: {error}")))?;
        remaining -= frame.data.len();
        // Some MFTs publish the sequence header only after the first output.
        // Strict ProcessOutput rejects stream changes or fragmented samples.
        if (index == 0 || index + 1 == count)
            && let Some(observed) = raw_header(&current)?
        {
            match &header {
                Some(expected) if expected != &observed => {
                    return Err(unsupported("MFT changed its sequence header"));
                }
                Some(_) => (),
                None => {
                    remaining = remaining
                        .checked_sub(observed.len())
                        .ok_or_else(|| unsupported("sequence header exceeds case limit"))?;
                    header = Some(observed);
                }
            }
        }
        frames.push(frame);
    }
    api(
        "drain after final output",
        pipeline.pump(active).drain(phase(Instant::now()), evidence),
    )?;
    Ok(Encoded {
        encoder: evidence.clsid.take().expect("activated hardware MFT"),
        header: header.unwrap_or_default(),
        frames,
    })
}
