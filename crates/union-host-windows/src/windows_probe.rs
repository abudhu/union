//! Native APIs only. This module is type-checked for aarch64-pc-windows-msvc.
//! No native execution evidence can be obtained from a macOS cargo check.
#[path = "windows_encode.rs"]
mod encoder;

use crate::cli::{CaptureArgs, Invocation};
use crate::report::{MftInfo, MonitorInfo, Report, Stage, after_capture_close};
use std::mem::size_of;
use std::ptr;
use std::time::{Duration, Instant};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HMODULE, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::SystemInformation::{
    GetNativeSystemInfo, PROCESSOR_ARCHITECTURE_ARM64, SYSTEM_INFO,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::core::{BOOL, Error, GUID, Interface, PWSTR, Result};

fn evidence(api: &str, error: impl std::fmt::Display) -> String {
    format!("{api}: {error}")
}
fn unexpected(message: &str) -> Error {
    Error::new(windows::Win32::Foundation::E_UNEXPECTED, message)
}

struct ComMta;
impl ComMta {
    fn new() -> Result<Self> {
        // SAFETY: this is the dedicated CLI thread; every successful init is balanced.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        }
        Ok(Self)
    }
}
impl Drop for ComMta {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

struct WinRtMta;
impl WinRtMta {
    fn new() -> Result<Self> {
        unsafe {
            RoInitialize(RO_INIT_MULTITHREADED)?;
        }
        Ok(Self)
    }
}
impl Drop for WinRtMta {
    fn drop(&mut self) {
        unsafe {
            RoUninitialize();
        }
    }
}

struct MediaFoundation(bool);
impl MediaFoundation {
    fn new() -> Result<Self> {
        // LITE deliberately avoids the socket startup performed by FULL.
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
        }
        Ok(Self(true))
    }
    fn close(mut self) -> Result<()> {
        self.0 = false;
        unsafe { MFShutdown() }
    }
}
impl Drop for MediaFoundation {
    fn drop(&mut self) {
        if self.0 {
            let _ = unsafe { MFShutdown() };
        }
    }
}

/// IMFActivate references and the array have different ownership obligations.
struct Activations {
    ptr: *mut Option<IMFActivate>,
    count: u32,
}
impl Drop for Activations {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                for index in 0..self.count as usize {
                    drop((*self.ptr.add(index)).take());
                }
                CoTaskMemFree(Some(self.ptr.cast()));
            }
        }
    }
}

struct AllocatedString(PWSTR);
impl Drop for AllocatedString {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CoTaskMemFree(Some(self.0.0.cast()));
            }
        }
    }
}

fn attribute_string(activation: &IMFActivate, key: &GUID) -> Result<String> {
    let mut allocation = AllocatedString(PWSTR::null());
    let mut length = 0;
    unsafe {
        activation.GetAllocatedString(key, &mut allocation.0, &mut length)?;
        if allocation.0.is_null() {
            return Err(unexpected("null allocated string"));
        }
        // Use the returned length, not an unbounded NUL scan. The RAII guard
        // frees even if UTF-16 decoding or the API call fails.
        if length > 16_384 {
            return Err(unexpected("attribute string exceeds probe limit"));
        }
        String::from_utf16(std::slice::from_raw_parts(allocation.0.0, length as usize))
            .map_err(|_| unexpected("invalid UTF-16 attribute"))
    }
}

fn attribute<T>(name: &str, result: Result<T>, errors: &mut Vec<String>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            errors.push(evidence(name, error));
            None
        }
    }
}

fn inventory(report: &mut Report) -> Result<Activations> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let mut array = Activations {
        ptr: ptr::null_mut(),
        count: 0,
    };
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE,
            Some(&input),
            Some(&output),
            &mut array.ptr,
            &mut array.count,
        )?;
    }
    if array.count > 0 && array.ptr.is_null() {
        return Err(unexpected("MFTEnumEx returned count with null array"));
    }
    for index in 0..array.count as usize {
        let activation = unsafe { &*array.ptr.add(index) }
            .as_ref()
            .ok_or_else(|| unexpected("null IMFActivate entry"))?;
        let mut errors = Vec::new();
        let clsid = attribute(
            "MFT_TRANSFORM_CLSID_Attribute",
            unsafe { activation.GetGUID(&MFT_TRANSFORM_CLSID_Attribute) }
                .map(|guid| format!("{guid:?}")),
            &mut errors,
        );
        let friendly_name = attribute(
            "MFT_FRIENDLY_NAME_Attribute",
            attribute_string(activation, &MFT_FRIENDLY_NAME_Attribute),
            &mut errors,
        );
        let hardware_url = attribute(
            "MFT_ENUM_HARDWARE_URL_Attribute",
            attribute_string(activation, &MFT_ENUM_HARDWARE_URL_Attribute),
            &mut errors,
        );
        let async_transform = attribute(
            "MF_TRANSFORM_ASYNC",
            unsafe { activation.GetUINT32(&MF_TRANSFORM_ASYNC) }.map(|value| value != 0),
            &mut errors,
        );
        report.hardware_mfts.push(MftInfo {
            clsid,
            friendly_name,
            hardware_url,
            async_transform,
            attribute_errors: errors,
        });
    }
    Ok(array)
}

pub fn run(invocation: &Invocation, report: &mut Report) -> Option<Vec<u8>> {
    let mut system = SYSTEM_INFO::default();
    unsafe {
        GetNativeSystemInfo(&mut system);
    }
    let native = unsafe { system.Anonymous.Anonymous.wProcessorArchitecture };
    report.native_arch = Some(format!("PROCESSOR_ARCHITECTURE({})", native.0));
    if native != PROCESSOR_ARCHITECTURE_ARM64 || !cfg!(target_arch = "aarch64") {
        report.architecture = Stage::unsupported(
            "both native Windows ARM64 and an ARM64 process are required; no probing under x64/ARM emulation",
        );
        return None;
    }
    report.architecture =
        Stage::succeeded("GetNativeSystemInfo reports ARM64; executable target_arch=aarch64");
    let com = match ComMta::new() {
        Ok(value) => value,
        Err(error) => {
            report.runtime = Stage::failed(evidence("CoInitializeEx(MTA)", error));
            return None;
        }
    };
    let mf = match MediaFoundation::new() {
        Ok(value) => value,
        Err(error) => {
            report.runtime = Stage::failed(evidence("MFStartup(LITE)", error));
            drop(com);
            report.shutdown =
                Stage::succeeded("CoUninitialize balanced COM; MFStartup did not succeed");
            return None;
        }
    };
    report.runtime =
        Stage::succeeded("COM MTA and MFStartup(LITE); no networking subsystem requested");
    let fixture = match inventory(report) {
        Ok(activations) => {
            // Activation-store attributes are diagnostic only. In particular,
            // runtime ASYNC must be queried from the activated IMFTransform;
            // its absence on IMFActivate is not an inventory failure.
            report.inventory = Stage::succeeded(format!(
                "MFTEnumEx hardware VIDEO_ENCODER NV12 -> H264: {} entries; optional activation attributes may be unavailable; enumeration alone is not encoding proof",
                report.hardware_mfts.len()
            ));
            match invocation {
                Invocation::Probe(capture) => {
                    run_capture(capture, &activations, report);
                    None
                }
                Invocation::SyntheticFixture(_) => encode_synthetic(&activations, report),
                Invocation::InventoryOnly => None,
            }
        }
        Err(error) => {
            report.inventory = Stage::failed(evidence("MFTEnumEx", error));
            None
        }
    };
    // All activation and transform references have left scope, even when
    // object shutdown could not be verified. Balance MFStartup on this thread.
    let mf_result = mf.close();
    drop(com);
    if let Err(error) = mf_result {
        report.cleanup_errors.push(evidence("MFShutdown", error));
    }
    report.finish_shutdown();
    fixture.filter(|_| report.synthetic_ready())
}

fn run_capture(args: &CaptureArgs, activations: &Activations, report: &mut Report) {
    let deadline = Instant::now() + Duration::from_secs(args.seconds);
    match capture_owned(args, report, deadline) {
        Ok(captured) => {
            report.capture = Stage::succeeded(
                "one real WGC frame copied to an owned BGRA D3D11 texture; GPU completion observed and frame explicitly closed",
            );
            if let Some(captured) = captured {
                // capture_owned has already dropped the WinRT capture
                // resources; only the owned texture and D3D remain.
                encode_owned(&captured, activations, report);
            } else {
                report.encoding = Stage::not_run(
                    "capture session/pool close unverified; readback and encoding skipped",
                );
                report.stop_reason = Some("capture_cleanup_unverified".into());
            }
        }
        Err(error) if error.code() == windows::Win32::Foundation::E_NOTIMPL => {
            report.capture = Stage::unsupported(evidence("WGC/D3D11 capture", error));
        }
        Err(error) => report.capture_failed(evidence("WGC/D3D11 capture", error)),
    }
}

fn encode_synthetic(activations: &Activations, report: &mut Report) -> Option<Vec<u8>> {
    let deadline = Instant::now() + Duration::from_secs(5);
    match encoder::encode_synthetic(activations, report, deadline) {
        Ok(bytes) => {
            report.encoding = Stage::succeeded(
                "one generated 1920x1080 SDR text card -> CPU BT.709 limited NV12 -> HARDWARE-enumerated async H.264 MFT; original Annex B SPS/PPS/IDR framing validated and drain completed",
            );
            report.stop_reason = Some("synthetic_frame_encoded_and_drained".into());
            Some(bytes)
        }
        Err(error) => {
            report.encoding = Stage::failed(evidence("synthetic hardware H264 encode", error));
            report.stop_reason = Some("encoding_error".into());
            None
        }
    }
}

#[derive(Default)]
struct MonitorEnumeration {
    handles: Vec<HMONITOR>,
    information: Vec<MonitorInfo>,
    error: Option<String>,
}
unsafe extern "system" fn monitor_callback(
    monitor: HMONITOR,
    _: HDC,
    _: *mut RECT,
    context: LPARAM,
) -> BOOL {
    // SAFETY: EnumDisplayMonitors synchronously invokes this with our exclusive
    // stack context. No references or handles escape beyond this probe.
    let state = unsafe { &mut *(context.0 as *mut MonitorEnumeration) };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        state.error = Some(evidence("GetMonitorInfoW", Error::from_win32()));
        return BOOL(0);
    }
    state.information.push(MonitorInfo {
        index: state.handles.len(),
        primary: info.dwFlags & 1 != 0,
        left: info.rcMonitor.left,
        top: info.rcMonitor.top,
        right: info.rcMonitor.right,
        bottom: info.rcMonitor.bottom,
    });
    state.handles.push(monitor);
    BOOL(1)
}

struct CaptureResources {
    session: Option<GraphicsCaptureSession>,
    pool: Direct3D11CaptureFramePool,
    close_attempted: bool,
}
impl CaptureResources {
    fn finish<T>(&mut self, capture: Result<T>, errors: &mut Vec<String>) -> Result<Option<T>> {
        self.close_attempted = true;
        let copied = capture.is_ok();
        after_capture_close(
            capture,
            errors,
            || match self.session.take() {
                Some(session) => session
                    .Close()
                    .map_err(|error| evidence("GraphicsCaptureSession.Close", error)),
                // No session needs closing if creation failed. Never grant
                // readback if a successful capture lacks an actual close call.
                None if copied => {
                    Err("GraphicsCaptureSession.Close: missing capture session".into())
                }
                None => Ok(()),
            },
            || {
                self.pool
                    .Close()
                    .map_err(|error| evidence("FramePool.Close", error))
            },
        )
    }
}
impl Drop for CaptureResources {
    fn drop(&mut self) {
        if !self.close_attempted {
            let _ = self.finish::<()>(Err(unexpected("capture abandoned")), &mut Vec::new());
        }
    }
}

/// The projected TryGetNextFrame maps a legitimate null frame to E_POINTER.
/// Preserve S_OK+null as None, using the same inspected 0.61 vtable signature.
fn try_frame(pool: &Direct3D11CaptureFramePool) -> Result<Option<Direct3D11CaptureFrame>> {
    let mut raw = ptr::null_mut();
    unsafe {
        (pool.vtable().TryGetNextFrame)(pool.as_raw(), &mut raw).ok()?;
        Ok(if raw.is_null() {
            None
        } else {
            Some(Direct3D11CaptureFrame::from_raw(raw))
        })
    }
}

struct OwnedCapture {
    texture: ID3D11Texture2D,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
}

fn capture_owned(
    args: &CaptureArgs,
    report: &mut Report,
    deadline: Instant,
) -> Result<Option<OwnedCapture>> {
    let _winrt = WinRtMta::new()?;
    if !GraphicsCaptureSession::IsSupported()? {
        return Err(Error::new(
            windows::Win32::Foundation::E_NOTIMPL,
            "WGC IsSupported=false (policy/OS/session may prohibit capture)",
        ));
    }
    let mut monitors = MonitorEnumeration::default();
    let enumerated = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(monitor_callback),
            LPARAM((&mut monitors as *mut MonitorEnumeration) as isize),
        )
    };
    report.monitors = monitors.information;
    if let Some(error) = monitors.error {
        return Err(unexpected(&error));
    }
    if !enumerated.as_bool() {
        return Err(Error::from_win32());
    }
    let selected = match args.monitor_index {
        Some(index) if index < monitors.handles.len() => index,
        Some(_) => return Err(unexpected("--monitor-index out of range; see monitors")),
        None => report
            .monitors
            .iter()
            .position(|monitor| monitor.primary)
            .ok_or_else(|| unexpected("no primary monitor"))?,
    };
    report.selected_monitor_index = Some(selected);
    let interop: IGraphicsCaptureItemInterop =
        windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let item: GraphicsCaptureItem =
        unsafe { interop.CreateForMonitor(monitors.handles[selected])? };
    let size = item.Size()?;
    if size.Width <= 0 || size.Height <= 0 {
        return Err(unexpected("capture item has empty dimensions"));
    }
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    let device = device.ok_or_else(|| unexpected("D3D11CreateDevice returned no device"))?;
    let context = context.ok_or_else(|| unexpected("D3D11CreateDevice returned no context"))?;
    let dxgi: IDXGIDevice = device.cast()?;
    let winrt_device: IDirect3DDevice =
        unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()?;
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &winrt_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        2,
        size,
    )?;
    let mut resources = CaptureResources {
        session: None,
        pool,
        close_attempted: false,
    };
    let outcome = (|| {
        resources.session = Some(resources.pool.CreateCaptureSession(&item)?);
        resources
            .session
            .as_ref()
            .expect("session just created")
            .StartCapture()?;
        let mut query = None;
        unsafe {
            device.CreateQuery(
                &D3D11_QUERY_DESC {
                    Query: D3D11_QUERY_EVENT,
                    MiscFlags: 0,
                },
                Some(&mut query),
            )?;
        }
        let query = query.ok_or_else(|| unexpected("CreateQuery returned no event query"))?;
        let mut owned: Option<ID3D11Texture2D> = None;
        while Instant::now() < deadline {
            let Some(frame) = try_frame(&resources.pool)? else {
                std::thread::sleep(Duration::from_millis(4));
                continue;
            };
            report.capture_frames_received += 1;
            let copied = copy_frame(&frame, &device, &context, &query, &mut owned, report);
            // Every source surface/texture borrow has ended inside copy_frame.
            // Release the WGC lease before CPU conversion or encoding can see
            // our owned texture. A failed Close prevents all downstream use.
            let closed = frame.Close();
            drop(frame);
            if let Err(error) = &closed {
                report
                    .cleanup_errors
                    .push(evidence("CaptureFrame.Close", error));
            } else {
                report.capture_frames_released += 1;
            }
            copied?;
            if closed.is_err() {
                return Err(unexpected("frame close failed"));
            }
            return owned.ok_or_else(|| unexpected("missing owned capture texture"));
        }
        report.stop_reason = Some("capture_deadline_without_frame".into());
        Err(unexpected("no real frames copied before capture deadline"))
    })();
    let texture = resources.finish(outcome, &mut report.cleanup_errors)?;
    // On return the pool, WinRT device wrapper, capture item and apartment
    // guard are dropped. The independent D3D copy and device/context may escape.
    Ok(texture.map(|texture| OwnedCapture {
        texture,
        device,
        context,
    }))
}

fn encode_owned(captured: &OwnedCapture, activations: &Activations, report: &mut Report) {
    let deadline = Instant::now() + Duration::from_secs(5);
    match encoder::encode_captured(
        &captured.device,
        &captured.context,
        &captured.texture,
        activations,
        report,
        deadline,
    ) {
        Ok(()) => {
            report.encoding = Stage::succeeded(
                "real captured BGRA frame -> PROBE-ONLY CPU staging BT.709 limited NV12 -> HARDWARE-enumerated async H.264 MFT; nonempty VCL sample with SPS/PPS framing validated and drain completed; no zero-copy, shipping-performance, low-latency or decode claim",
            );
            report.stop_reason = Some("one_captured_frame_encoded_and_drained".into());
        }
        Err(error) => {
            report.encoding = Stage::failed(evidence("one-frame hardware H264 encode", error));
            report.stop_reason = Some("encoding_error".into());
        }
    }
}

fn copy_frame(
    frame: &Direct3D11CaptureFrame,
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    query: &ID3D11Query,
    owned: &mut Option<ID3D11Texture2D>,
    report: &mut Report,
) -> Result<()> {
    let content = frame.ContentSize()?;
    let surface = frame.Surface()?;
    let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
    let source: ID3D11Texture2D = unsafe { access.GetInterface()? };
    let mut description = D3D11_TEXTURE2D_DESC::default();
    unsafe {
        source.GetDesc(&mut description);
    }
    if content.Width <= 0
        || content.Height <= 0
        || content.Width as u32 != description.Width
        || content.Height as u32 != description.Height
    {
        return Err(unexpected(
            "empty or resized frame; dynamic resize/recreation not implemented",
        ));
    }
    if let Some(texture) = owned.as_ref() {
        let mut prior = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            texture.GetDesc(&mut prior);
        }
        if prior.Width != description.Width
            || prior.Height != description.Height
            || prior.Format != description.Format
        {
            return Err(unexpected(
                "texture layout changed; recreation not implemented",
            ));
        }
    } else {
        description.Usage = D3D11_USAGE_DEFAULT;
        description.BindFlags = 0;
        description.CPUAccessFlags = 0;
        description.MiscFlags = 0;
        unsafe {
            device.CreateTexture2D(&description, None, Some(owned))?;
        }
    }
    let texture = owned
        .as_ref()
        .ok_or_else(|| unexpected("CreateTexture2D returned no owned texture"))?;
    unsafe {
        context.CopyResource(texture, &source);
        context.End(query);
        context.Flush();
    }
    // GetData's projection discards S_FALSE; use the EVENT's BOOL payload so
    // S_FALSE cannot be mistaken for GPU completion. No CPU pixel readback.
    // Finish an already accepted frame within a bounded grace period, rather
    // than randomly failing a good copy that began at the capture cutoff.
    let gpu_deadline = Instant::now() + Duration::from_millis(500);
    loop {
        let mut complete = BOOL(0);
        unsafe {
            context.GetData(
                query,
                Some((&mut complete as *mut BOOL).cast()),
                size_of::<BOOL>() as u32,
                0,
            )?;
        }
        if complete.as_bool() {
            break;
        }
        if Instant::now() >= gpu_deadline {
            return Err(unexpected(
                "GPU copy did not complete before bounded deadline",
            ));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    report.copy_gpu_completions += 1;
    report.capture_frames_copied += 1;
    report.last_frame_width = Some(description.Width);
    report.last_frame_height = Some(description.Height);
    report.capture_pixel_format = Some("BGRA8".into());
    Ok(())
}
