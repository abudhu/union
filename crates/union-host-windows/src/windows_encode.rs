//! One NV12 probe frame -> registered hardware async MFT. Capture output is
//! always discarded. Only the built-in synthetic card may retain one sample.
use super::{Activations, evidence, unexpected};
use crate::codec::{self, BgraLayout, CodecConfig, EncodeState, EncoderShutdownStatus};
use crate::report::Report;
use crate::{fixture, fixture_card};
use std::mem::ManuallyDrop;
use std::ptr::{self, NonNull};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::E_NOTIMPL;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING;
use windows::Win32::Media::MediaFoundation::*;
use windows::core::{Error, GUID, Interface, Result};

fn api<T>(name: &str, result: Result<T>) -> Result<T> {
    result.map_err(|error| Error::new(error.code(), evidence(name, error)))
}

/// The selected activation is from the exact HARDWARE-only enumeration. No
/// CoCreateInstance/inbox encoder or software fallback is attempted.
struct ActiveEncoder {
    activation: IMFActivate,
    transform: IMFTransform,
    clsid: GUID,
    streaming: bool,
    closed: bool,
}
impl ActiveEncoder {
    fn close(&mut self, errors: &mut Vec<String>) {
        if self.closed {
            return;
        }
        self.closed = true;
        if self.streaming {
            for (name, message) in [
                ("COMMAND_FLUSH", MFT_MESSAGE_COMMAND_FLUSH),
                ("NOTIFY_END_STREAMING", MFT_MESSAGE_NOTIFY_END_STREAMING),
            ] {
                if let Err(error) = unsafe { self.transform.ProcessMessage(message, 0) } {
                    errors.push(evidence(name, error));
                }
            }
        }
        // Retain the activated object's IMFShutdown before ShutdownObject can
        // detach it. Still attempt shutdown if QueryInterface fails.
        let shutdown = match self.transform.cast::<IMFShutdown>() {
            Ok(shutdown) => Some(shutdown),
            Err(error) => {
                errors.push(evidence("QueryInterface(IMFShutdown)", error));
                None
            }
        };
        if let Err(error) = unsafe { self.activation.ShutdownObject() } {
            errors.push(evidence("IMFActivate.ShutdownObject", error));
            return;
        }
        if let Some(shutdown) = shutdown {
            // The deadline bounds polling, not a blocking COM call. The parent
            // process watchdog remains the last resort for a wedged driver.
            let started = Instant::now();
            if let Err(error) = codec::wait_for_encoder_shutdown(
                || {
                    unsafe { shutdown.GetShutdownStatus() }
                        .map(|status| match status {
                            MFSHUTDOWN_INITIATED => EncoderShutdownStatus::Initiated,
                            MFSHUTDOWN_COMPLETED => EncoderShutdownStatus::Completed,
                            other => EncoderShutdownStatus::Unexpected(other.0),
                        })
                        .map_err(|error| evidence("IMFShutdown.GetShutdownStatus", error))
                },
                || started.elapsed(),
                std::thread::sleep,
            ) {
                errors.push(error);
            }
        }
    }
}
impl Drop for ActiveEncoder {
    fn drop(&mut self) {
        if !self.closed {
            self.close(&mut Vec::new());
        }
    }
}

pub(super) fn encode_captured(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
    activations: &Activations,
    report: &mut Report,
    deadline: Instant,
) -> Result<()> {
    report.conversion_path =
        Some("PROBE_ONLY_CPU_STAGING_BGRA8_TO_NV12_BT709_LIMITED (not zero-copy)".into());
    report.encode_input_source = Some("captured_monitor".into());
    let (nv12, width, height) = readback_nv12(device, context, texture, deadline)?;
    report.converted_frames += 1;
    encode_nv12(
        (&nv12, width, height),
        activations,
        report,
        deadline,
        &mut EncodedOutput::Discard,
    )
}

enum EncodedOutput {
    Discard,
    Synthetic(Option<Vec<u8>>),
}

pub(super) fn encode_synthetic(
    activations: &Activations,
    report: &mut Report,
    deadline: Instant,
) -> Result<Vec<u8>> {
    report.conversion_path = Some("SYNTHETIC_CPU_BGRA8_TO_NV12_BT709_LIMITED (RAM only)".into());
    let nv12 = fixture_card::nv12_card().map_err(unexpected)?;
    report.converted_frames += 1;
    let mut output = EncodedOutput::Synthetic(None);
    encode_nv12(
        (&nv12, fixture::WIDTH, fixture::HEIGHT),
        activations,
        report,
        deadline,
        &mut output,
    )?;
    match output {
        EncodedOutput::Synthetic(Some(bytes)) => Ok(bytes),
        _ => Err(unexpected(
            "no single validated Annex B fixture sample retained",
        )),
    }
}

fn encode_nv12(
    frame: (&[u8], u32, u32),
    activations: &Activations,
    report: &mut Report,
    deadline: Instant,
    output: &mut EncodedOutput,
) -> Result<()> {
    if activations.count == 0 {
        return Err(unexpected(
            "no registered hardware NV12/H264 encoder; no software fallback",
        ));
    }
    // Deliberately minimal: try the first enumerated hardware encoder only. A
    // failure is not a claim that every other installed encoder is unsupported.
    let activation = unsafe { &*activations.ptr }
        .as_ref()
        .ok_or_else(|| unexpected("null activation"))?;
    let clsid = api("activation.GetGUID(CLSID)", unsafe {
        activation.GetGUID(&MFT_TRANSFORM_CLSID_Attribute)
    })?;
    report.selected_encoder_clsid = Some(format!("{clsid:?}"));
    let transform: IMFTransform = api("ActivateObject<IMFTransform>", unsafe {
        activation.ActivateObject()
    })?;
    let mut active = ActiveEncoder {
        activation: activation.clone(),
        transform,
        clsid,
        streaming: false,
        closed: false,
    };
    let outcome = encode_one(&mut active, frame, report, deadline, output);
    active.close(&mut report.cleanup_errors);
    outcome
}

struct UnmapOnDrop<'a> {
    context: &'a ID3D11DeviceContext,
    staging: &'a ID3D11Texture2D,
}

impl Drop for UnmapOnDrop<'_> {
    fn drop(&mut self) {
        // The guard is armed only after Map succeeds for this subresource.
        unsafe { self.context.Unmap(self.staging, 0) };
    }
}

struct MappedBgraRows<'a> {
    data: NonNull<u8>,
    layout: BgraLayout,
    _unmap: UnmapOnDrop<'a>,
}

impl MappedBgraRows<'_> {
    fn row(&self, index: usize) -> Option<&[u8]> {
        let range = self.layout.active_row(index)?;
        // SAFETY: Map(READ) succeeded on the staging texture after the full
        // resource copy. Only Width*4 initialized bytes of this row are exposed;
        // RowPitch is used for offsets, never to read or reference padding.
        // The checked layout bounds the range, and the slice borrows the map
        // owner so it cannot outlive Unmap. No GPU/CPU writes occur while mapped.
        Some(unsafe {
            std::slice::from_raw_parts(self.data.as_ptr().add(range.start), range.len())
        })
    }
}

fn readback_nv12(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
    deadline: Instant,
) -> Result<(Vec<u8>, u32, u32)> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe {
        texture.GetDesc(&mut desc);
    }
    if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
        || desc.ArraySize != 1
        || desc.MipLevels != 1
        || desc.SampleDesc.Count != 1
    {
        return Err(unexpected(
            "unsupported captured texture format/layout for bounded CPU probe conversion",
        ));
    }
    let packed = BgraLayout::packed(desc.Width, desc.Height).map_err(unexpected)?;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    desc.MiscFlags = 0;
    let mut staging = None;
    api("CreateTexture2D(STAGING READ)", unsafe {
        device.CreateTexture2D(&desc, None, Some(&mut staging))
    })?;
    let staging = staging.ok_or_else(|| unexpected("null staging texture"))?;
    unsafe {
        context.CopyResource(&staging, texture);
        context.Flush();
    }
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    loop {
        if Instant::now() >= deadline {
            return Err(unexpected("CPU staging map deadline"));
        }
        match unsafe {
            context.Map(
                &staging,
                0,
                D3D11_MAP_READ,
                D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                Some(&mut mapped),
            )
        } {
            Ok(()) => break,
            Err(error) if error.code() == DXGI_ERROR_WAS_STILL_DRAWING => {
                std::thread::sleep(Duration::from_millis(1))
            }
            Err(error) => {
                return Err(Error::new(
                    error.code(),
                    evidence("Map(STAGING READ DO_NOT_WAIT)", error),
                ));
            }
        }
    }
    let unmap = UnmapOnDrop {
        context,
        staging: &staging,
    };
    let rows = MappedBgraRows {
        data: NonNull::new(mapped.pData.cast()).ok_or_else(|| unexpected("null staging map"))?,
        layout: packed
            .with_pitch(mapped.RowPitch as usize)
            .map_err(unexpected)?,
        _unmap: unmap,
    };
    codec::bgra_rows_to_nv12(rows.layout, |index| rows.row(index))
        .map(|nv12| (nv12, desc.Width, desc.Height))
        .map_err(unexpected)
}

fn video_type(subtype: &GUID, width: u32, height: u32) -> Result<IMFMediaType> {
    let media = api("MFCreateMediaType", unsafe { MFCreateMediaType() })?;
    unsafe {
        media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        media.SetUINT64(
            &MF_MT_FRAME_SIZE,
            (u64::from(width) << 32) | u64::from(height),
        )?;
        media.SetUINT64(&MF_MT_FRAME_RATE, (30u64 << 32) | 1)?;
        media.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
        media.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        media.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        media.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        media.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        media.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
    }
    Ok(media)
}

fn aligned_buffer(size: u32, alignment: u32) -> Result<IMFMediaBuffer> {
    if size == 0
        || size as usize > codec::MAX_FRAME_BYTES
        || alignment > 512
        || (alignment != 0 && !alignment.is_power_of_two())
    {
        return Err(unexpected(
            "unsupported buffer size/alignment (probe maximum 128 MiB / 512-byte alignment)",
        ));
    }
    // Stream-info cbAlignment is a byte alignment; this allocator takes a mask.
    api("MFCreateAlignedMemoryBuffer", unsafe {
        MFCreateAlignedMemoryBuffer(size, alignment.max(16) - 1)
    })
}

fn input_sample(
    transform: &IMFTransform,
    id: u32,
    pixels: &[u8],
    errors: &mut Vec<String>,
) -> Result<IMFSample> {
    let mut info = MFT_INPUT_STREAM_INFO::default();
    api("GetInputStreamInfo", unsafe {
        transform.GetInputStreamInfo(id, &mut info)
    })?;
    if info.cbSize as usize > pixels.len() {
        return Err(unexpected(
            "MFT requires larger input layout than tightly packed NV12; probe does not invent padding pixels",
        ));
    }
    let buffer = aligned_buffer(pixels.len() as u32, info.cbAlignment)?;
    let mut data = ptr::null_mut();
    let mut maximum = 0;
    api("input buffer.Lock", unsafe {
        buffer.Lock(&mut data, Some(&mut maximum), None)
    })?;
    let copied = if data.is_null() || (maximum as usize) < pixels.len() {
        Err(unexpected("input Lock returned null/short buffer"))
    } else {
        unsafe {
            ptr::copy_nonoverlapping(pixels.as_ptr(), data, pixels.len());
        }
        Ok(())
    };
    let unlocked = unsafe { buffer.Unlock() };
    if let Err(error) = &unlocked {
        errors.push(evidence("input buffer.Unlock", error));
    }
    unlocked?;
    copied?;
    let sample = unsafe {
        buffer.SetCurrentLength(pixels.len() as u32)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(0)?;
        sample.SetSampleDuration(10_000_000 / 30)?;
        sample
    };
    Ok(sample)
}

fn sequence_header(transform: &IMFTransform, id: u32) -> Result<Option<CodecConfig>> {
    let media = api("GetOutputCurrentType", unsafe {
        transform.GetOutputCurrentType(id)
    })?;
    let len = match unsafe { media.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) } {
        Ok(len) if len > 0 && len as usize <= codec::MAX_CONFIG_BYTES => len,
        Ok(_) => return Err(unexpected("empty/oversized MF_MT_MPEG_SEQUENCE_HEADER")),
        Err(error) if error.code() == MF_E_ATTRIBUTENOTFOUND => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = vec![0; len as usize];
    let mut actual = 0;
    api("GetBlob(MPEG_SEQUENCE_HEADER)", unsafe {
        media.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut bytes, Some(&mut actual))
    })?;
    if actual != len {
        return Err(unexpected("sequence header size changed"));
    }
    codec::parse_config(&bytes).map(Some).map_err(unexpected)
}

struct Output(MFT_OUTPUT_DATA_BUFFER);
impl Drop for Output {
    fn drop(&mut self) {
        // Generated bindings use ManuallyDrop for these COM-owned members.
        // Release both even when ProcessOutput fails or has only in-band events.
        unsafe {
            ManuallyDrop::drop(&mut self.0.pSample);
            ManuallyDrop::drop(&mut self.0.pEvents);
        }
    }
}

fn preflight_output_sample(sample: &IMFSample) -> Result<usize> {
    let count = api("output sample.GetBufferCount", unsafe {
        sample.GetBufferCount()
    })?;
    // Bound even the native GetTotalLength walk and our indexed enumeration.
    codec::EncodedSamplePreflight::validate_buffer_count(count as usize).map_err(unexpected)?;
    let total = api("output sample.GetTotalLength", unsafe {
        sample.GetTotalLength()
    })?;
    let mut preflight =
        codec::EncodedSamplePreflight::new(total as usize, count as usize).map_err(unexpected)?;
    for index in 0..count {
        let buffer = api("output sample.GetBufferByIndex", unsafe {
            sample.GetBufferByIndex(index)
        })?;
        let length = api("output buffer.GetCurrentLength", unsafe {
            buffer.GetCurrentLength()
        })?;
        preflight.add_buffer(length as usize).map_err(unexpected)?;
        // The owned IMFMediaBuffer reference is released each iteration/error;
        // no locks or payload copies are taken during preflight.
    }
    preflight.finish().map_err(unexpected)
}

fn process_output(
    transform: &IMFTransform,
    id: u32,
    report: &mut Report,
    config: &mut CodecConfig,
    disposition: &mut EncodedOutput,
) -> Result<()> {
    if matches!(disposition, EncodedOutput::Synthetic(Some(_))) {
        return Err(unexpected(
            "synthetic export requires exactly one output sample",
        ));
    }
    let info = api("GetOutputStreamInfo", unsafe {
        transform.GetOutputStreamInfo(id)
    })?;
    let provides = info.dwFlags
        & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32
        != 0;
    let sample = if provides {
        None
    } else {
        if info.cbSize == 0 || info.cbSize as usize > codec::MAX_ENCODED_BYTES {
            return Err(unexpected(
                "invalid/oversized caller-allocated output cbSize",
            ));
        }
        let sample = unsafe { MFCreateSample() }?;
        unsafe {
            sample.AddBuffer(&aligned_buffer(info.cbSize, info.cbAlignment)?)?;
        }
        Some(sample)
    };
    let mut output = Output(MFT_OUTPUT_DATA_BUFFER {
        dwStreamID: id,
        pSample: ManuallyDrop::new(sample),
        ..Default::default()
    });
    let mut status = 0;
    // Exactly one ProcessOutput per HaveOutput event: never poll ProcessOutput.
    api("ProcessOutput(HaveOutput)", unsafe {
        transform.ProcessOutput(0, std::slice::from_mut(&mut output.0), &mut status)
    })?;
    if status != 0 || output.0.dwStatus & 0x300 != 0 || output.0.pEvents.is_some() {
        return Err(unexpected(
            "output stream change/no-sample/in-band event unsupported by this one-frame probe",
        ));
    }
    let sample = output
        .0
        .pSample
        .as_ref()
        .ok_or_else(|| unexpected("HaveOutput returned no sample"))?;
    let expected_length = preflight_output_sample(sample)?;
    if matches!(disposition, EncodedOutput::Synthetic(_)) {
        // Check before even making the contiguous output buffer or copying it.
        fixture::validate_size(expected_length).map_err(unexpected)?;
    }
    let buffer = api("ConvertToContiguousBuffer(output)", unsafe {
        sample.ConvertToContiguousBuffer()
    })?;
    let mut data = ptr::null_mut();
    let (mut maximum, mut len) = (0, 0);
    api("output buffer.Lock", unsafe {
        buffer.Lock(&mut data, Some(&mut maximum), Some(&mut len))
    })?;
    let bytes = if data.is_null()
        || len == 0
        || len > maximum
        || len as usize > codec::MAX_ENCODED_BYTES
        || len as usize != expected_length
    {
        Err(unexpected("empty/null/oversized output buffer"))
    } else {
        Ok(unsafe { std::slice::from_raw_parts(data, len as usize) }.to_vec())
    };
    let unlocked = unsafe { buffer.Unlock() };
    if let Err(error) = &unlocked {
        report
            .cleanup_errors
            .push(evidence("output buffer.Unlock", error));
    }
    unlocked?;
    let bytes = bytes?;
    report.encoded_samples += 1;
    report.encoded_bytes += u64::from(len);
    if let Some(updated) = sequence_header(transform, id)? {
        *config = updated;
    }
    let parsed = codec::parse_h264(&bytes, config.length_size).map_err(unexpected)?;
    if matches!(disposition, EncodedOutput::Synthetic(_)) {
        fixture::validate_parsed(&parsed).map_err(unexpected)?;
    }
    config
        .update_parameter_sets(parsed.sps, parsed.pps)
        .map_err(unexpected)?;
    report.h264_sps_bytes = config.sps.iter().map(Vec::len).collect();
    report.h264_pps_bytes = config.pps.iter().map(Vec::len).collect();
    report.h264_sample_layout = Some(parsed.layout.into());
    report.h264_nal_types.extend_from_slice(&parsed.nal_types);
    // Header-only samples are valid framing, but never sufficient to pass the
    // final proof: DrainComplete also requires VCL and complete SPS/PPS.
    report.validated_h264_samples += 1;
    if let EncodedOutput::Synthetic(retained) = disposition {
        *retained = Some(bytes);
    }
    Ok(())
}

fn encode_one(
    active: &mut ActiveEncoder,
    (pixels, width, height): (&[u8], u32, u32),
    report: &mut Report,
    deadline: Instant,
    disposition: &mut EncodedOutput,
) -> Result<()> {
    let transform = &active.transform;
    let attributes = api("IMFTransform.GetAttributes(runtime)", unsafe {
        transform.GetAttributes()
    })?;
    let asynchronous = api("runtime MF_TRANSFORM_ASYNC", unsafe {
        attributes.GetUINT32(&MF_TRANSFORM_ASYNC)
    })? != 0;
    report.encoder_async_runtime = Some(asynchronous);
    if !asynchronous {
        return Err(Error::new(
            E_NOTIMPL,
            "hardware MFT is synchronous; this bounded probe supports async hardware MFTs only",
        ));
    }
    api("MF_TRANSFORM_ASYNC_UNLOCK", unsafe {
        attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
    })?;
    let events: IMFMediaEventGenerator =
        api("QueryInterface(IMFMediaEventGenerator)", transform.cast())?;
    let (mut inputs, mut outputs) = (0, 0);
    api("GetStreamCount", unsafe {
        transform.GetStreamCount(&mut inputs, &mut outputs)
    })?;
    if inputs != 1 || outputs != 1 {
        return Err(unexpected("probe requires one input and one output stream"));
    }
    let (mut input_ids, mut output_ids) = ([0], [0]);
    match unsafe { transform.GetStreamIDs(&mut input_ids, &mut output_ids) } {
        Ok(()) => {}
        Err(error) if error.code() == E_NOTIMPL => {
            // Failed calls may have touched output arrays. The documented
            // E_NOTIMPL convention uses stream IDs 0..count, not partial values.
            input_ids = [0];
            output_ids = [0];
        }
        Err(error) => return Err(error),
    }
    let (input_id, output_id) = (input_ids[0], output_ids[0]);
    let output = video_type(&MFVideoFormat_H264, width, height)?;
    unsafe {
        output.SetUINT32(&MF_MT_AVG_BITRATE, 8_000_000)?;
        output.SetUINT32(&MF_MT_MPEG2_PROFILE, 66)?; // H.264 Baseline; no B frames.
    }
    api("SetOutputType(H264 Baseline)", unsafe {
        transform.SetOutputType(output_id, &output, 0)
    })?;
    let input = video_type(&MFVideoFormat_NV12, width, height)?;
    unsafe {
        input.SetUINT32(&MF_MT_DEFAULT_STRIDE, width)?;
        input.SetUINT32(&MF_MT_SAMPLE_SIZE, pixels.len() as u32)?;
        input.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;
        input.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
    }
    api("SetInputType(NV12)", unsafe {
        transform.SetInputType(input_id, &input, 0)
    })?;
    let mut config = sequence_header(transform, output_id)?.unwrap_or_default();
    let sample = input_sample(transform, input_id, pixels, &mut report.cleanup_errors)?;
    api("NOTIFY_BEGIN_STREAMING", unsafe {
        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
    })?;
    active.streaming = true;
    api("NOTIFY_START_OF_STREAM", unsafe {
        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
    })?;
    let mut state = EncodeState::default();
    let mut submitted = false;
    let mut event_count = 0;
    loop {
        if Instant::now() >= deadline {
            return Err(unexpected(
                "hardware encoder NeedInput/HaveOutput/DrainComplete deadline",
            ));
        }
        let event = match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
            Ok(event) => event,
            Err(error) if error.code() == MF_E_NO_EVENTS_AVAILABLE => {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            Err(error) => {
                return Err(Error::new(
                    error.code(),
                    evidence("GetEvent(NO_WAIT)", error),
                ));
            }
        };
        event_count += 1;
        if event_count > 256 {
            return Err(unexpected("excessive MFT events in one-frame probe"));
        }
        api("IMFMediaEvent.GetStatus", unsafe { event.GetStatus() })?.ok()?;
        let kind = unsafe { event.GetType() }?;
        if kind == METransformNeedInput.0 as u32 {
            report.need_input_events += 1;
            let requested_id = match unsafe { event.GetUINT32(&MF_EVENT_MFT_INPUT_STREAM_ID) } {
                Ok(id) => Some(id),
                Err(error) if error.code() == MF_E_ATTRIBUTENOTFOUND => None,
                Err(error) => return api("NeedInput.MF_EVENT_MFT_INPUT_STREAM_ID", Err(error)),
            };
            codec::validate_need_input_stream(
                active.clsid.to_u128(),
                inputs,
                input_id,
                requested_id,
            )
            .map_err(|detail| {
                if requested_id.is_none() {
                    Error::new(MF_E_ATTRIBUTENOTFOUND, detail)
                } else {
                    unexpected(detail)
                }
            })?;
            // NeedInput events already queued before END_OF_STREAM are harmless;
            // never submit a second frame while draining this one-frame proof.
            if !submitted {
                state.need_input().map_err(unexpected)?;
                api("ProcessInput(NeedInput NV12)", unsafe {
                    transform.ProcessInput(input_id, &sample, 0)
                })?;
                state.accept_input().map_err(unexpected)?;
                report.encoder_input_samples += 1;
                submitted = true;
                api("NOTIFY_END_OF_STREAM", unsafe {
                    transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, input_id as usize)
                })?;
                api("COMMAND_DRAIN", unsafe {
                    transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
                })?;
                state.begin_drain().map_err(unexpected)?;
            }
        } else if kind == METransformHaveOutput.0 as u32 {
            report.have_output_events += 1;
            if !submitted {
                return Err(unexpected("HaveOutput before input submission"));
            }
            process_output(transform, output_id, report, &mut config, disposition)?;
            state.have_output().map_err(unexpected)?;
        } else if kind == METransformDrainComplete.0 as u32 {
            state.drain_complete().map_err(unexpected)?;
            report.encoder_drained = true;
            if !state.complete()
                || report.h264_sps_bytes.is_empty()
                || report.h264_pps_bytes.is_empty()
                || !report
                    .h264_nal_types
                    .iter()
                    .any(|kind| (1..=5).contains(kind))
            {
                return Err(unexpected(
                    "DrainComplete without real validated VCL output and complete SPS/PPS",
                ));
            }
            return Ok(());
        } else {
            return Err(unexpected(&format!("unexpected MFT event type {kind}")));
        }
    }
}
