//! One NV12 probe frame -> registered hardware async MFT. Capture output is
//! always discarded. Only the built-in synthetic card may retain one sample.
#[path = "windows_gpu.rs"]
mod gpu;
#[path = "windows_stream.rs"]
pub(super) mod stream_encoder;

use super::{Activations, evidence, unexpected};
use crate::codec::{self, BgraLayout, CodecConfig, EncodeState, EncoderShutdownStatus};
use crate::report::Report;
use crate::{fixture, fixture_card};
use std::ffi::c_void;
use std::mem::{MaybeUninit, align_of, offset_of, size_of};
use std::ptr::{self, NonNull};
use std::time::{Duration, Instant};
use union_core::session::ViewRate;
use union_core::video::VideoCodec;
use windows::Win32::Foundation::{E_NOTIMPL, E_UNEXPECTED, S_OK};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Variant::{VARIANT, VARIANT_0_0, VT_UI4};
use windows::core::{Error, GUID, HRESULT, Interface, Result};

const _: () = assert!(codec::CAMERA_RECORD_VALUE == eAVScenarioInfo_CameraRecord.0 as u32);

// The generated wrapper erases non-S_OK positive statuses. Use the same
// OleAuto.h ABI with the generated VARIANT to check the original HRESULT.
#[link(name = "oleaut32")]
unsafe extern "system" {
    fn VariantClear(value: *mut VARIANT) -> HRESULT;
}

fn api<T>(name: &str, result: Result<T>) -> Result<T> {
    result.map_err(|error| Error::new(error.code(), evidence(name, error)))
}

/// The selected activation is from the exact HARDWARE-only enumeration. No
/// CoCreateInstance/inbox encoder or software fallback is attempted.
struct ActiveEncoder {
    activation: IMFActivate,
    transform: IMFTransform,
    gpu: Option<gpu::GpuInput>,
    clsid: GUID,
    streaming: bool,
    closed: bool,
}
impl ActiveEncoder {
    fn activate(
        activations: &Activations<'_>,
        selected_clsid: &mut Option<String>,
    ) -> Result<Self> {
        if activations.count == 0 {
            return Err(unexpected(
                "no registered hardware encoder for requested type; no software fallback",
            ));
        }
        // Try only the first hardware activation, not any other encoder.
        let activation = unsafe { &*activations.ptr }
            .as_ref()
            .ok_or_else(|| unexpected("null activation"))?;
        let clsid = api("activation.GetGUID(CLSID)", unsafe {
            activation.GetGUID(&MFT_TRANSFORM_CLSID_Attribute)
        })?;
        *selected_clsid = Some(format!("{clsid:?}"));
        let transform = api("ActivateObject<IMFTransform>", unsafe {
            activation.ActivateObject()
        })?;
        Ok(Self {
            activation: activation.clone(),
            transform,
            gpu: None,
            clsid,
            streaming: false,
            closed: false,
        })
    }

    fn start(&mut self) -> Result<()> {
        self.message(
            "NOTIFY_BEGIN_STREAMING",
            MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
            0,
        )?;
        self.streaming = true;
        self.message(
            "NOTIFY_START_OF_STREAM",
            MFT_MESSAGE_NOTIFY_START_OF_STREAM,
            0,
        )
    }

    fn message(&self, name: &str, message: MFT_MESSAGE_TYPE, arg: usize) -> Result<()> {
        api(name, unsafe { self.transform.ProcessMessage(message, arg) })
    }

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
        if self.gpu.is_some()
            && let Err(error) = gpu::set_manager(&self.transform, None)
        {
            errors.push(evidence("clear MFT DXGI device manager", error));
        }
        self.shutdown(errors);
        // Keep the allocator and device alive through flush, detach and
        // verified shutdown, including on partial startup and discard-close.
        if let Some(gpu) = self.gpu.take() {
            gpu.close(errors);
        }
    }

    fn shutdown(&self, errors: &mut Vec<String>) {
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
    context: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
    activations: &Activations,
    report: &mut Report,
    deadline: Instant,
) -> Result<()> {
    report.conversion_path =
        Some("PROBE_ONLY_CPU_STAGING_BGRA8_TO_NV12_BT709_LIMITED (not zero-copy)".into());
    report.encode_input_source = Some("captured_monitor".into());
    let rows = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(unexpected("CPU staging map deadline"));
        }
        if let Some(rows) = try_map_capture(context, texture)? {
            break rows;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(1)));
    };
    let (width, height) = rows.size;
    let nv12 =
        codec::bgra_rows_to_nv12(rows.layout, |index| rows.row(index)).map_err(unexpected)?;
    drop(rows);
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
    let mut active = ActiveEncoder::activate(activations, &mut report.selected_encoder_clsid)?;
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

pub(super) struct MappedBgraRows<'a> {
    size: (u32, u32),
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

pub(super) fn try_map_capture<'a>(
    context: &'a ID3D11DeviceContext,
    staging: &'a ID3D11Texture2D,
) -> Result<Option<MappedBgraRows<'a>>> {
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    match unsafe {
        context.Map(
            staging,
            0,
            D3D11_MAP_READ,
            D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
            Some(&mut mapped),
        )
    } {
        Ok(()) => (),
        Err(error) if error.code() == DXGI_ERROR_WAS_STILL_DRAWING => return Ok(None),
        Err(error) => {
            return Err(Error::new(
                error.code(),
                evidence("Map(STAGING READ DO_NOT_WAIT)", error),
            ));
        }
    }
    let unmap = UnmapOnDrop { context, staging };
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe {
        staging.GetDesc(&mut desc);
    }
    if desc.Usage != D3D11_USAGE_STAGING
        || desc.CPUAccessFlags != D3D11_CPU_ACCESS_READ.0 as u32
        || desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
        || desc.ArraySize != 1
        || desc.MipLevels != 1
        || desc.SampleDesc.Count != 1
    {
        return Err(unexpected(
            "unsupported captured texture format/layout for bounded CPU probe conversion",
        ));
    }
    let packed = BgraLayout::packed(desc.Width, desc.Height).map_err(unexpected)?;
    Ok(Some(MappedBgraRows {
        size: (desc.Width, desc.Height),
        data: NonNull::new(mapped.pData.cast()).ok_or_else(|| unexpected("null staging map"))?,
        layout: packed
            .with_pitch(mapped.RowPitch as usize)
            .map_err(unexpected)?,
        _unmap: unmap,
    }))
}

fn video_type(subtype: &GUID, width: u32, height: u32, rate: ViewRate) -> Result<IMFMediaType> {
    let media = api("MFCreateMediaType", unsafe { MFCreateMediaType() })?;
    unsafe {
        media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        media.SetUINT64(
            &MF_MT_FRAME_SIZE,
            (u64::from(width) << 32) | u64::from(height),
        )?;
        media.SetUINT64(&MF_MT_FRAME_RATE, ((rate as u64) << 32) | 1)?;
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

enum InputPixels<'a> {
    Packed(&'a [u8]),
    Capture(&'a MappedBgraRows<'a>),
}

fn input_info(transform: &IMFTransform, id: u32, length: usize) -> Result<MFT_INPUT_STREAM_INFO> {
    let mut info = MFT_INPUT_STREAM_INFO::default();
    api("GetInputStreamInfo", unsafe {
        transform.GetInputStreamInfo(id, &mut info)
    })?;
    if info.cbSize as usize > length {
        return Err(unexpected(
            "MFT requires larger input layout than the packed input; probe does not invent padding pixels",
        ));
    }
    Ok(info)
}

fn input_sample(
    transform: &IMFTransform,
    id: u32,
    pixels: InputPixels<'_>,
    timing: (i64, i64),
    stream: bool,
    errors: &mut Vec<String>,
) -> Result<IMFSample> {
    let length = match &pixels {
        InputPixels::Packed(bytes) => bytes.len(),
        InputPixels::Capture(rows) => rows.layout.nv12_len(),
    };
    let info = input_info(transform, id, length)?;
    if stream && info.dwFlags & MFT_INPUT_STREAM_HOLDS_BUFFERS.0 as u32 != 0 {
        return Err(Error::new(
            E_NOTIMPL,
            "MFT may hold input buffers past output; one-slot stream unsupported",
        ));
    }
    let buffer = aligned_buffer(length as u32, info.cbAlignment)?;
    let mut data = ptr::null_mut();
    let mut maximum = 0;
    api("input buffer.Lock", unsafe {
        buffer.Lock(&mut data, Some(&mut maximum), None)
    })?;
    let copied = if data.is_null() || (maximum as usize) < length {
        Err(unexpected("input Lock returned null/short buffer"))
    } else {
        // SAFETY: this freshly allocated, exclusively locked MF buffer has
        // at least `length` writable bytes. No read of uninitialized bytes;
        // expose a current length only after full initialization and Unlock.
        match pixels {
            InputPixels::Packed(bytes) => {
                unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), data, length) };
                Ok(())
            }
            InputPixels::Capture(rows) => {
                let destination = unsafe {
                    std::slice::from_raw_parts_mut(data.cast::<MaybeUninit<u8>>(), length)
                };
                codec::write_nv12(rows.layout, |index| rows.row(index), destination)
                    .map_err(unexpected)
            }
        }
    };
    let unlocked = unsafe { buffer.Unlock() };
    if let Err(error) = &unlocked {
        errors.push(evidence("input buffer.Unlock", error));
    }
    unlocked?;
    copied?;
    sample_from_buffer(&buffer, length as u32, timing)
}

fn sample_from_buffer(
    buffer: &IMFMediaBuffer,
    length: u32,
    (time, duration): (i64, i64),
) -> Result<IMFSample> {
    let sample = unsafe {
        buffer.SetCurrentLength(length)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(buffer)?;
        sample.SetSampleTime(time)?;
        sample.SetSampleDuration(duration)?;
        sample
    };
    Ok(sample)
}

fn sequence_header(transform: &IMFTransform, id: u32) -> Result<Option<CodecConfig>> {
    let media = api("GetOutputCurrentType", unsafe {
        transform.GetOutputCurrentType(id)
    })?;
    header_from_type(&media)
}

fn header_from_type(media: &IMFMediaType) -> Result<Option<CodecConfig>> {
    raw_header(media)?
        .map(|bytes| codec::parse_config(&bytes).map_err(unexpected))
        .transpose()
}

fn raw_header(media: &IMFMediaType) -> Result<Option<Vec<u8>>> {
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
    Ok(Some(bytes))
}

// Match the SDK's MFT_OUTPUT_DATA_BUFFER, but keep the interface slots raw:
// they are not Rust owners, and on failure the SDK leaves the outputs undefined.
#[repr(C)]
struct ProcessOutputIo {
    stream_id: u32,
    sample: *mut c_void,
    status: u32,
    events: *mut c_void,
}

const _: () = {
    assert!(size_of::<ProcessOutputIo>() == size_of::<MFT_OUTPUT_DATA_BUFFER>());
    assert!(align_of::<ProcessOutputIo>() == align_of::<MFT_OUTPUT_DATA_BUFFER>());
    assert!(
        offset_of!(ProcessOutputIo, stream_id) == offset_of!(MFT_OUTPUT_DATA_BUFFER, dwStreamID)
    );
    assert!(offset_of!(ProcessOutputIo, sample) == offset_of!(MFT_OUTPUT_DATA_BUFFER, pSample));
    assert!(offset_of!(ProcessOutputIo, status) == offset_of!(MFT_OUTPUT_DATA_BUFFER, dwStatus));
    assert!(offset_of!(ProcessOutputIo, events) == offset_of!(MFT_OUTPUT_DATA_BUFFER, pEvents));
};

struct Output(Option<IMFSample>);

fn preflight_output_sample(
    sample: &IMFSample,
    validate_size: impl FnOnce(usize) -> Result<()>,
) -> Result<usize> {
    let count = api("output sample.GetBufferCount", unsafe {
        sample.GetBufferCount()
    })?;
    // Bound even the native GetTotalLength walk and our indexed enumeration.
    codec::EncodedSamplePreflight::validate_buffer_count(count as usize).map_err(unexpected)?;
    let total = api("output sample.GetTotalLength", unsafe {
        sample.GetTotalLength()
    })?;
    validate_size(total as usize)?;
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

fn output_event(
    transform: &IMFTransform,
    id: u32,
    max_bytes: usize,
    strict: bool,
) -> Result<Output> {
    let info = api("GetOutputStreamInfo", unsafe {
        transform.GetOutputStreamInfo(id)
    })?;
    let provides = info.dwFlags
        & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32
        != 0;
    let caller_sample = if provides {
        None
    } else {
        if info.cbSize == 0 || info.cbSize as usize > max_bytes {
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
    let borrowed_sample = caller_sample
        .as_ref()
        .map_or(ptr::null_mut(), Interface::as_raw);
    let mut output = MaybeUninit::new(ProcessOutputIo {
        stream_id: id,
        sample: borrowed_sample,
        status: 0,
        events: ptr::null_mut(),
    });
    let mut status = MaybeUninit::new(0u32);
    // Exactly one ProcessOutput per HaveOutput event: never poll ProcessOutput.
    // The projected method erases the HRESULT; only S_OK documents usable
    // output. SAFETY: the generated vtable signature takes one writable buffer
    // (layout checked above) and a writable DWORD. A non-null input is borrowed
    // from caller_sample, which stays alive independently of any slot writes.
    let hr = unsafe {
        (transform.vtable().ProcessOutput)(
            transform.as_raw(),
            0,
            1,
            output.as_mut_ptr().cast::<MFT_OUTPUT_DATA_BUFFER>(),
            status.as_mut_ptr(),
        )
    };
    if hr != S_OK {
        api("ProcessOutput(HaveOutput)", hr.ok())?;
        return Err(unexpected(&format!(
            "ProcessOutput(HaveOutput) returned undocumented success HRESULT {hr:?}"
        )));
    }

    // SAFETY: S_OK with initialized inputs defines the output fields. On any
    // other HRESULT (Mftransform.idl), never inspect or drop the FFI slots.
    let (output, status) = unsafe { (output.assume_init(), status.assume_init()) };
    // SAFETY: ProcessOutput transfers any non-null event collection to the
    // caller on S_OK, including when its flags/events make this result unusable.
    let events =
        NonNull::new(output.events).map(|p| unsafe { IMFCollection::from_raw(p.as_ptr()) });
    let sample = if caller_sample.is_some() {
        if output.sample != borrowed_sample {
            // No transfer in this mode. Do not adopt an unexpected pointer.
            return Err(unexpected(
                "ProcessOutput changed the caller-provided sample pointer",
            ));
        }
        caller_sample
    } else {
        // SAFETY: with a null input pSample, a non-null result on S_OK is the
        // MFT's transferred IMFSample reference. Own it before rejecting flags.
        NonNull::new(output.sample).map(|p| unsafe { IMFSample::from_raw(p.as_ptr()) })
    };
    let invalid_status = if strict {
        output.status != 0
    } else {
        output.status & 0x300 != 0
    };
    if output.stream_id != id || status != 0 || invalid_status || events.is_some() {
        return Err(unexpected(
            "unsupported stream change, incomplete/missing sample or in-band event",
        ));
    }
    Ok(Output(sample))
}

impl Output {
    fn sample(&self) -> Result<&IMFSample> {
        self.0
            .as_ref()
            .ok_or_else(|| unexpected("HaveOutput returned no sample"))
    }
}

fn copy_output_sample(
    sample: &IMFSample,
    expected_length: usize,
    errors: &mut Vec<String>,
) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(expected_length)
        .map_err(|_| unexpected("could not allocate bounded native output buffer"))?;
    let buffer = api("ConvertToContiguousBuffer(output)", unsafe {
        sample.ConvertToContiguousBuffer()
    })?;
    let mut data = ptr::null_mut();
    let (mut maximum, mut len) = (0, 0);
    api("output buffer.Lock", unsafe {
        buffer.Lock(&mut data, Some(&mut maximum), Some(&mut len))
    })?;
    let copied = if data.is_null()
        || len == 0
        || len > maximum
        || len as usize > codec::MAX_ENCODED_BYTES
        || len as usize != expected_length
    {
        Err(unexpected("empty/null/oversized output buffer"))
    } else {
        bytes.extend_from_slice(unsafe { std::slice::from_raw_parts(data, len as usize) });
        Ok(())
    };
    let unlocked = unsafe { buffer.Unlock() };
    if let Err(error) = &unlocked {
        errors.push(evidence("output buffer.Unlock", error));
    }
    unlocked?;
    copied?;
    Ok(bytes)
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
    let output = output_event(transform, id, codec::MAX_ENCODED_BYTES, false)?;
    let sample = output.sample()?;
    let expected_length = preflight_output_sample(sample, |bytes| {
        if matches!(disposition, EncodedOutput::Synthetic(_)) {
            fixture::validate_size(bytes).map_err(unexpected)?;
        }
        Ok(())
    })?;
    let bytes = copy_output_sample(sample, expected_length, &mut report.cleanup_errors)?;
    report.encoded_samples += 1;
    report.encoded_bytes += bytes.len() as u64;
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

fn prepare_transform(transform: &IMFTransform, async_runtime: &mut Option<bool>) -> Result<()> {
    let attributes = api("IMFTransform.GetAttributes(runtime)", unsafe {
        transform.GetAttributes()
    })?;
    let asynchronous = api("runtime MF_TRANSFORM_ASYNC", unsafe {
        attributes.GetUINT32(&MF_TRANSFORM_ASYNC)
    })? != 0;
    *async_runtime = Some(asynchronous);
    if !asynchronous {
        return Err(Error::new(
            E_NOTIMPL,
            "hardware MFT is synchronous; this bounded probe supports async hardware MFTs only",
        ));
    }
    api("MF_TRANSFORM_ASYNC_UNLOCK", unsafe {
        attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
    })?;
    // MFT_MESSAGE_SET_D3D_MANAGER is not allowed on multi-output MFTs.
    // Establish the topology before any optional device attachment.
    let (mut inputs, mut outputs) = (0, 0);
    api("GetStreamCount", unsafe {
        transform.GetStreamCount(&mut inputs, &mut outputs)
    })?;
    if inputs != 1 || outputs != 1 {
        return Err(unexpected("probe requires one input and one output stream"));
    }
    Ok(())
}

fn exact_camera_status(operation: &str, status: HRESULT) -> Result<()> {
    codec::require_camera_s_ok(operation, status.0).map_err(|detail| {
        let code = if status.is_err() {
            status
        } else {
            E_UNEXPECTED
        };
        Error::new(code, detail)
    })
}

fn set_camera_record(transform: &IMFTransform) -> Result<ICodecAPI> {
    let mut raw = ptr::null_mut();
    // SAFETY: this live transform is on its owning COM thread. Only exact
    // S_OK authorizes adopting the returned COM reference.
    exact_camera_status("QueryInterface(ICodecAPI)", unsafe {
        transform.query(&ICodecAPI::IID, &mut raw)
    })?;
    if raw.is_null() {
        return Err(unexpected(
            "QueryInterface(ICodecAPI): S_OK with null interface",
        ));
    }
    let camera = unsafe { ICodecAPI::from_raw(raw) };
    let vtable = camera.vtable();
    let raw = camera.as_raw();
    let property = &CODECAPI_AVScenarioInfo;
    // The projected calls use HRESULT::ok(), which would accept S_FALSE.
    exact_camera_status("ICodecAPI::IsSupported", unsafe {
        (vtable.IsSupported)(raw, property)
    })?;
    exact_camera_status("ICodecAPI::IsModifiable", unsafe {
        (vtable.IsModifiable)(raw, property)
    })?;
    let mut desired = VARIANT::default(); // Zero-initialized VT_EMPTY.
    // SAFETY: the initialized generated VARIANT has the standard tag and
    // scalar layout. SetValue borrows this VT_UI4; it owns no resources.
    unsafe {
        let fields = &mut *desired.Anonymous.Anonymous;
        fields.vt = VT_UI4;
        fields.Anonymous.ulVal = eAVScenarioInfo_CameraRecord.0 as u32;
    }
    exact_camera_status("ICodecAPI::SetValue", unsafe {
        (vtable.SetValue)(raw, property, &desired)
    })?;
    Ok(camera)
}

fn verify_camera_record(camera: ICodecAPI, cleanup_errors: &mut Vec<String>) -> Result<()> {
    let mut observed = VARIANT::default(); // Start with no owned resources.
    // SAFETY: GetValue receives writable VARIANT storage. The documented S_OK
    // is the only result that gives us a valid owned value; on other statuses
    // we neither inspect nor clear the output.
    exact_camera_status("ICodecAPI::GetValue", unsafe {
        (camera.vtable().GetValue)(camera.as_raw(), &CODECAPI_AVScenarioInfo, &mut observed)
    })?;
    // SAFETY: read just the tag and only the active u32 arm for exact VT_UI4.
    // ManuallyDrop is transparent; avoid reading inactive union members.
    let value = unsafe {
        let fields = (&raw const observed.Anonymous.Anonymous).cast::<VARIANT_0_0>();
        let tag = (*fields).vt;
        if tag == VT_UI4 {
            codec::CameraRecordReadback::Ui4((*fields).Anonymous.ulVal)
        } else {
            codec::CameraRecordReadback::OtherType(tag.0)
        }
    };
    // SAFETY: S_OK transferred this initialized VARIANT. Clear even if the
    // returned type is unexpected and could carry a resource. Do not retry or
    // read the storage after a failed clear.
    let cleared = exact_camera_status("VariantClear(ICodecAPI::GetValue)", unsafe {
        VariantClear(&mut observed)
    });
    if let Err(error) = cleared {
        cleanup_errors.push(error.to_string());
        return Err(error);
    }
    codec::validate_camera_record_readback(value).map_err(|detail| unexpected(&detail))
}

fn stream_ids(transform: &IMFTransform) -> Result<(IMFMediaEventGenerator, u32, u32)> {
    let events: IMFMediaEventGenerator =
        api("QueryInterface(IMFMediaEventGenerator)", transform.cast())?;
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
    Ok((events, input_ids[0], output_ids[0]))
}

pub(super) fn output_format(codec: VideoCodec) -> (GUID, u32) {
    match codec {
        VideoCodec::H264 => (MFVideoFormat_H264, eAVEncH264VProfile_Base.0 as u32),
        VideoCodec::Hevc => (MFVideoFormat_HEVC, eAVEncH265VProfile_Main_420_8.0 as u32),
    }
}

fn negotiate(
    transform: &IMFTransform,
    (size, width, height): (u32, u32, u32),
    rate: ViewRate,
    bitrate: crate::cli::Bitrate,
    codec: VideoCodec,
) -> Result<(IMFMediaEventGenerator, u32, u32)> {
    let (events, input_id, output_id) = stream_ids(transform)?;
    let (subtype, profile) = output_format(codec);
    let output = video_type(&subtype, width, height, rate)?;
    unsafe {
        output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate.bits_per_second())?;
        output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
    }
    // Commit the output first. The projected setters would also accept S_FALSE.
    // SAFETY: the transform and both media types outlive the vtable calls.
    let table = transform.vtable();
    let raw = transform.as_raw();
    gpu::exact("SetOutputType", unsafe {
        (table.SetOutputType)(raw, output_id, output.as_raw(), 0)
    })?;
    let input = video_type(&MFVideoFormat_NV12, width, height, rate)?;
    unsafe {
        input.SetUINT32(&MF_MT_DEFAULT_STRIDE, width)?;
        input.SetUINT32(&MF_MT_SAMPLE_SIZE, size)?;
        input.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;
        input.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
    }
    gpu::exact("SetInputType(NV12)", unsafe {
        (table.SetInputType)(raw, input_id, input.as_raw(), 0)
    })?;
    Ok((events, input_id, output_id))
}

fn encode_one(
    active: &mut ActiveEncoder,
    (pixels, width, height): (&[u8], u32, u32),
    report: &mut Report,
    deadline: Instant,
    disposition: &mut EncodedOutput,
) -> Result<()> {
    prepare_transform(&active.transform, &mut report.encoder_async_runtime)?;
    let (events, input_id, output_id) = negotiate(
        &active.transform,
        (pixels.len() as u32, width, height),
        ViewRate::Hz30,
        crate::cli::Bitrate::BASELINE,
        VideoCodec::H264,
    )?;
    let transform = &active.transform;
    let mut config = sequence_header(transform, output_id)?.unwrap_or_default();
    let sample = input_sample(
        transform,
        input_id,
        InputPixels::Packed(pixels),
        (0, 10_000_000 / 30),
        false,
        &mut report.cleanup_errors,
    )?;
    active.start()?;
    let transform = &active.transform;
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
                1, // negotiate requires exactly one input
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
