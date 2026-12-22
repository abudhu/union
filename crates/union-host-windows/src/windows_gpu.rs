//! GPU-only input. The owned BGRA texture and encoder pool share a device.
//! Live input uses NV12; the offline Main10 benchmark requires P010.
use super::{api, sample_from_buffer, unexpected};
use std::mem::ManuallyDrop;
use std::ptr;
use windows::Win32::Foundation::{RECT, S_OK};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::core::{BOOL, GUID, HRESULT, Interface, Result};

const RGB: DXGI_COLOR_SPACE_TYPE = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
const YUV: DXGI_COLOR_SPACE_TYPE = DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709;
// One submission at a time, with room for deferred MF releases. An exhausted
// allocator is a hard failure, never permission to overwrite a previous slot.
const SURFACES: u32 = 3;
const ALLOCATOR_LEASE: GUID = GUID::from_u128(0xd5280edc_3513_4072_9469_22169c317783);

pub(super) struct GpuInput {
    device: ID3D11Device,
    immediate: ID3D11DeviceContext,
    video: ID3D11VideoDevice,
    context: ID3D11VideoContext1,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    input: Option<(ID3D11Texture2D, ID3D11VideoProcessorInputView)>,
    manager: IMFDXGIDeviceManager,
    allocator: Option<IMFVideoSampleAllocatorEx>,
    size: (u32, u32),
    format: DXGI_FORMAT,
}

// The projected methods erase positive statuses. In particular, never submit
// an old pool surface unless this picture's blit actually returned S_OK.
pub(super) fn exact(name: &str, status: HRESULT) -> Result<()> {
    api(name, status.ok())?;
    if status != S_OK {
        return Err(unexpected(&format!(
            "{name}: expected S_OK, got {status:?}"
        )));
    }
    Ok(())
}

pub(super) fn set_manager(
    transform: &IMFTransform,
    manager: Option<&IMFDXGIDeviceManager>,
) -> Result<()> {
    let arg = manager.map_or(0, |manager| manager.as_raw() as usize);
    // SAFETY: the device manager stays owned through MFT shutdown. A null
    // parameter explicitly releases the transform's reference before shutdown.
    exact("MFT_MESSAGE_SET_D3D_MANAGER", unsafe {
        (transform.vtable().ProcessMessage)(transform.as_raw(), MFT_MESSAGE_SET_D3D_MANAGER, arg)
    })
}

impl GpuInput {
    pub(super) fn attach(
        transform: &IMFTransform,
        device: &ID3D11Device,
        width: u32,
        height: u32,
        fps: super::ViewRate,
        format: DXGI_FORMAT,
    ) -> Result<Self> {
        let attributes = api("GPU MFT.GetAttributes", unsafe {
            transform.GetAttributes()
        })?;
        if api("MF_SA_D3D11_AWARE", unsafe {
            attributes.GetUINT32(&MF_SA_D3D11_AWARE)
        })? == 0
        {
            return Err(unexpected("selected hardware MFT is not D3D11-aware"));
        }
        let flags = unsafe { device.GetCreationFlags() };
        if flags & D3D11_CREATE_DEVICE_VIDEO_SUPPORT.0 == 0
            || flags & D3D11_CREATE_DEVICE_SINGLETHREADED.0 != 0
        {
            return Err(unexpected(
                "capture device cannot be shared with a video MFT",
            ));
        }
        let immediate = api("GetImmediateContext", unsafe {
            device.GetImmediateContext()
        })?;
        let protection: ID3D11Multithread = api("ID3D11Multithread", immediate.cast())?;
        // Set returns the previous state. Leave protection enabled for the
        // whole device lifetime, including capture between encoder generations.
        unsafe {
            let _ = protection.SetMultithreadProtected(true);
            if !protection.GetMultithreadProtected().as_bool() {
                return Err(unexpected("D3D11 multithread protection was not enabled"));
            }
        }
        let video: ID3D11VideoDevice = api("ID3D11VideoDevice", device.cast())?;
        let context: ID3D11VideoContext1 = api("ID3D11VideoContext1", immediate.cast())?;
        let rate = DXGI_RATIONAL {
            Numerator: u32::from(fps),
            Denominator: 1,
        };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: width,
            InputHeight: height,
            OutputFrameRate: rate,
            OutputWidth: width,
            OutputHeight: height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let enumerator = api("CreateVideoProcessorEnumerator", unsafe {
            video.CreateVideoProcessorEnumerator(&desc)
        })?;
        let processor = configure(&video, &context, &enumerator, width, height, format)?;
        let (mut token, mut manager) = (0, None);
        api("MFCreateDXGIDeviceManager", unsafe {
            MFCreateDXGIDeviceManager(&mut token, &mut manager)
        })?;
        let manager = manager.ok_or_else(|| unexpected("missing MF DXGI device manager"))?;
        api("IMFDXGIDeviceManager.ResetDevice", unsafe {
            manager.ResetDevice(device, token)
        })?;
        // Attach before setting either media type. From here the active
        // encoder owns teardown, even if negotiation or allocation fails.
        set_manager(transform, Some(&manager))?;
        Ok(Self {
            device: device.clone(),
            immediate,
            video,
            context,
            enumerator,
            processor,
            input: None,
            manager,
            allocator: None,
            size: (width, height),
            format,
        })
    }

    pub(super) fn initialize(&mut self, media: &IMFMediaType) -> Result<()> {
        let mut raw = ptr::null_mut();
        api("MFCreateVideoSampleAllocatorEx", unsafe {
            MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw)
        })?;
        if raw.is_null() {
            return Err(unexpected("missing MF video sample allocator"));
        }
        // SAFETY: the factory transferred one reference to the requested IID.
        let allocator = unsafe { IMFVideoSampleAllocatorEx::from_raw(raw) };
        api("allocator.SetDirectXManager", unsafe {
            allocator.SetDirectXManager(&self.manager)
        })?;
        let mut attrs = None;
        api("MFCreateAttributes(allocator)", unsafe {
            MFCreateAttributes(&mut attrs, 3)
        })?;
        let attrs = attrs.ok_or_else(|| unexpected("missing MF allocator attributes"))?;
        unsafe {
            attrs.SetUINT32(&MF_SA_BUFFERS_PER_SAMPLE, 1)?;
            attrs.SetUINT32(&MF_SA_D3D11_USAGE, D3D11_USAGE_DEFAULT.0 as u32)?;
            attrs.SetUINT32(&MF_SA_D3D11_BINDFLAGS, D3D11_BIND_RENDER_TARGET.0 as u32)?;
        }
        api("InitializeSampleAllocatorEx(DXGI)", unsafe {
            allocator.InitializeSampleAllocatorEx(SURFACES, SURFACES, &attrs, media)
        })?;
        self.allocator = Some(allocator);
        Ok(())
    }

    pub(super) fn close(self, errors: &mut Vec<String>) {
        if let Some(allocator) = self.allocator {
            // SAFETY: initialized once after negotiation, consumed once after
            // the active encoder's shutdown attempt. Never reuse this pool.
            let status = unsafe {
                (allocator.vtable().base__.UninitializeSampleAllocator)(allocator.as_raw())
            };
            if let Err(error) = exact("UninitializeSampleAllocator", status) {
                errors.push(error.to_string());
            }
        }
    }

    fn check_texture(&self, texture: &ID3D11Texture2D, format: DXGI_FORMAT) -> Result<u32> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        if (desc.Width, desc.Height) != self.size
            || desc.Format != format
            || desc.Usage != D3D11_USAGE_DEFAULT
            || desc.BindFlags & D3D11_BIND_RENDER_TARGET.0 as u32 == 0
            || desc.CPUAccessFlags != 0
            || desc.MipLevels != 1
            || desc.SampleDesc.Count != 1
            || api("texture.GetDevice", unsafe { texture.GetDevice() })? != self.device
        {
            return Err(unexpected(
                "wrong GPU texture device, size, format or usage",
            ));
        }
        Ok(desc.ArraySize)
    }

    fn input_view(&mut self, capture: &ID3D11Texture2D) -> Result<ID3D11VideoProcessorInputView> {
        // Cache only the view of the owned copy target, never a WGC lease or
        // a converted frame. Each admitted picture still requires a new blit.
        if let Some((texture, view)) = &self.input
            && texture == capture
        {
            return Ok(view.clone());
        }
        if self.check_texture(capture, DXGI_FORMAT_B8G8R8A8_UNORM)? != 1 {
            return Err(unexpected("expected one owned BGRA capture texture"));
        }
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        let mut input = None;
        api("CreateVideoProcessorInputView(BGRA8)", unsafe {
            self.video.CreateVideoProcessorInputView(
                capture,
                &self.enumerator,
                &desc,
                Some(&mut input),
            )
        })?;
        let view = input.ok_or_else(|| unexpected("missing BGRA input view"))?;
        self.input = Some((capture.clone(), view.clone()));
        Ok(view)
    }

    pub(super) fn sample(
        &mut self,
        capture: &ID3D11Texture2D,
        length: u32,
        timing: (i64, i64),
    ) -> Result<IMFSample> {
        let input = self.input_view(capture)?;
        let allocator = self.allocator.as_ref().expect("negotiated GPU input");
        let lease = api("AllocateSample(bounded DXGI pool)", unsafe {
            allocator.AllocateSample()
        })?;
        if unsafe { lease.GetBufferCount()? } != 1 {
            return Err(unexpected("expected one allocator DXGI buffer"));
        }
        let buffer = unsafe { lease.GetBufferByIndex(0)? };
        let dxgi: IMFDXGIBuffer = api("allocator IMFDXGIBuffer", buffer.cast())?;
        let slice = unsafe { dxgi.GetSubresourceIndex()? };
        let mut raw = ptr::null_mut();
        api("IMFDXGIBuffer.GetResource(ID3D11Texture2D)", unsafe {
            dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw)
        })?;
        if raw.is_null() {
            return Err(unexpected("missing allocator DXGI texture"));
        }
        // SAFETY: GetResource transferred an owned ID3D11Texture2D reference.
        let texture = unsafe { ID3D11Texture2D::from_raw(raw) };
        let array_size = self.check_texture(&texture, self.format)?;
        // Exactly one mip, so the MF subresource index is the array slice.
        if slice >= array_size {
            return Err(unexpected("allocator returned an invalid DXGI subresource"));
        }
        let output_desc = if array_size == 1 {
            D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                ..Default::default()
            }
        } else {
            D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2DARRAY,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2DArray: D3D11_TEX2D_ARRAY_VPOV {
                        MipSlice: 0,
                        FirstArraySlice: slice,
                        ArraySize: 1,
                    },
                },
            }
        };
        self.blit(input, &texture, &output_desc)?;
        let surface = api("MFCreateDXGISurfaceBuffer", unsafe {
            MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &texture, slice, false)
        })?;
        // A texture AddRef alone would NOT keep the allocator from recycling
        // this slot. Retain the original tracked sample on the new buffer, not
        // just the submitted sample: even an MFT holding only the buffer keeps
        // its lease. The allocator sample owns a different buffer, so no cycle.
        let dxgi: IMFDXGIBuffer = api("input IMFDXGIBuffer", surface.cast())?;
        exact("IMFDXGIBuffer.SetUnknown(allocator lease)", unsafe {
            (dxgi.vtable().SetUnknown)(dxgi.as_raw(), &ALLOCATOR_LEASE, lease.as_raw())
        })?;
        sample_from_buffer(&surface, length, timing)
    }

    fn blit(
        &self,
        input: ID3D11VideoProcessorInputView,
        texture: &ID3D11Texture2D,
        output_desc: &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    ) -> Result<()> {
        let mut output = None;
        api("CreateVideoProcessorOutputView", unsafe {
            self.video.CreateVideoProcessorOutputView(
                texture,
                &self.enumerator,
                output_desc,
                Some(&mut output),
            )
        })?;
        let output = output.ok_or_else(|| unexpected("missing video processor output view"))?;
        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: BOOL(1),
            pInputSurface: ManuallyDrop::new(Some(input)),
            ..Default::default()
        };
        // SAFETY: one progressive stream, no temporal references. The native
        // call borrows both views. Reclaim the projected ManuallyDrop field
        // before propagating any HRESULT, including on driver failure.
        let status = unsafe {
            (self.context.vtable().base__.VideoProcessorBlt)(
                self.context.as_raw(),
                self.processor.as_raw(),
                output.as_raw(),
                0,
                1,
                &stream,
            )
        };
        drop(ManuallyDrop::into_inner(stream.pInputSurface));
        exact("VideoProcessorBlt(BGRA8 -> YUV)", status)?;
        // Submit before handing off to MF. This is not a CPU completion wait:
        // the protected immediate context orders access on the shared device.
        unsafe { self.immediate.Flush() };
        api("capture device after VideoProcessorBlt", unsafe {
            self.device.GetDeviceRemovedReason()
        })
    }
}

fn configure(
    video: &ID3D11VideoDevice,
    context: &ID3D11VideoContext1,
    enumerator: &ID3D11VideoProcessorEnumerator,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<ID3D11VideoProcessor> {
    let conversion: ID3D11VideoProcessorEnumerator1 =
        api("ID3D11VideoProcessorEnumerator1", enumerator.cast())?;
    let mut caps = D3D11_VIDEO_PROCESSOR_CAPS::default();
    api("GetVideoProcessorCaps", unsafe {
        enumerator.GetVideoProcessorCaps(&mut caps)
    })?;
    let input = api("CheckVideoProcessorFormat(BGRA8)", unsafe {
        enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM)
    })?;
    let output = api("CheckVideoProcessorFormat(output)", unsafe {
        enumerator.CheckVideoProcessorFormat(format)
    })?;
    if caps.MaxInputStreams == 0
        || caps.MaxStreamStates == 0
        || input & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32 == 0
        || output & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32 == 0
        || !api("CheckVideoProcessorFormatConversion", unsafe {
            conversion.CheckVideoProcessorFormatConversion(
                DXGI_FORMAT_B8G8R8A8_UNORM,
                RGB,
                format,
                YUV,
            )
        })?
        .as_bool()
    {
        return Err(unexpected(
            "unsupported BGRA8 -> BT.709 limited YUV conversion",
        ));
    }
    let mut rate = None;
    for index in 0..caps.RateConversionCapsCount {
        let mut mode = D3D11_VIDEO_PROCESSOR_RATE_CONVERSION_CAPS::default();
        api("GetVideoProcessorRateConversionCaps", unsafe {
            enumerator.GetVideoProcessorRateConversionCaps(index, &mut mode)
        })?;
        if mode.PastFrames == 0 && mode.FutureFrames == 0 {
            rate = Some(index);
            break;
        }
    }
    let rate = rate.ok_or_else(|| unexpected("no video processor without temporal references"))?;
    let processor = api("CreateVideoProcessor", unsafe {
        video.CreateVideoProcessor(enumerator, rate)
    })?;
    let rect = RECT {
        left: 0,
        top: 0,
        right: width as i32,
        bottom: height as i32,
    };
    unsafe {
        context.VideoProcessorSetStreamFrameFormat(
            &processor,
            0,
            D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        );
        context.VideoProcessorSetStreamOutputRate(
            &processor,
            0,
            D3D11_VIDEO_PROCESSOR_OUTPUT_RATE_NORMAL,
            false,
            None,
        );
        context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&rect));
        context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&rect));
        context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&rect));
        context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
        context.VideoProcessorSetStreamColorSpace1(&processor, 0, RGB);
        context.VideoProcessorSetOutputColorSpace1(&processor, YUV);
        if context
            .VideoProcessorGetStreamAutoProcessingMode(&processor, 0)
            .as_bool()
            || context.VideoProcessorGetStreamColorSpace1(&processor, 0) != RGB
            || context.VideoProcessorGetOutputColorSpace1(&processor) != YUV
            || context.VideoProcessorGetStreamFrameFormat(&processor, 0)
                != D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE
        {
            return Err(unexpected(
                "video processor did not retain progressive BT.709 settings",
            ));
        }
    }
    // D3D11_VIDEO_PROCESSOR_FILTER_CAPS uses bit (1 << filter ordinal).
    for filter in [
        D3D11_VIDEO_PROCESSOR_FILTER_BRIGHTNESS,
        D3D11_VIDEO_PROCESSOR_FILTER_CONTRAST,
        D3D11_VIDEO_PROCESSOR_FILTER_HUE,
        D3D11_VIDEO_PROCESSOR_FILTER_SATURATION,
        D3D11_VIDEO_PROCESSOR_FILTER_NOISE_REDUCTION,
        D3D11_VIDEO_PROCESSOR_FILTER_EDGE_ENHANCEMENT,
        D3D11_VIDEO_PROCESSOR_FILTER_ANAMORPHIC_SCALING,
        D3D11_VIDEO_PROCESSOR_FILTER_STEREO_ADJUSTMENT,
    ] {
        if caps.FilterCaps & (1 << filter.0) == 0 {
            continue;
        }
        let range = api("GetVideoProcessorFilterRange", unsafe {
            enumerator.GetVideoProcessorFilterRange(filter)
        })?;
        let (mut enabled, mut level) = (BOOL(1), 0);
        unsafe {
            context.VideoProcessorSetStreamFilter(&processor, 0, filter, false, range.Default);
            context.VideoProcessorGetStreamFilter(&processor, 0, filter, &mut enabled, &mut level);
        }
        if enabled.as_bool() {
            return Err(unexpected(
                "video processor did not disable a supported filter",
            ));
        }
    }
    Ok(processor)
}
