//! Native APIs only. This module is type-checked for aarch64-pc-windows-msvc.
//! No native execution evidence can be obtained from a macOS cargo check.
#[path = "windows_encode.rs"]
mod encoder;
#[path = "windows_live.rs"]
mod live;

use crate::cli::{CaptureArgs, Invocation, Mode};
use crate::report::{
    LiveCandidate, MftInfo, MonitorInfo, Report, Stage, after_capture_close,
    capture_queue::CapturePool, live_boundary::Permit,
};
use std::mem::size_of;
use std::ptr;
use std::time::{Duration, Instant};
use union_core::video::VideoCodec;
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
struct Activations<'owner> {
    ptr: *mut Option<IMFActivate>,
    count: u32,
    _runtime: std::marker::PhantomData<(&'owner ComMta, &'owner MediaFoundation)>,
    stream_generation: u64,
    stream_poisoned: bool,
}
impl Drop for Activations<'_> {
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

fn enumerate_hardware_encoders<'owner>(
    input_subtype: Option<GUID>,
    output_subtype: GUID,
    _: &'owner ComMta,
    _: &'owner MediaFoundation,
) -> Result<Activations<'owner>> {
    let input = input_subtype.map(|subtype| MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    });
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: output_subtype,
    };
    let mut array = Activations {
        ptr: ptr::null_mut(),
        count: 0,
        _runtime: std::marker::PhantomData,
        stream_generation: 0,
        stream_poisoned: false,
    };
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE,
            input.as_ref().map(ptr::from_ref),
            Some(&output),
            &mut array.ptr,
            &mut array.count,
        )?;
    }
    if array.count > 0 && array.ptr.is_null() {
        return Err(unexpected("MFTEnumEx returned count with null array"));
    }
    Ok(array)
}

#[cfg(target_arch = "aarch64")]
pub(crate) fn benchmark(
    trial: crate::codec_benchmark::Trial,
) -> std::result::Result<union_core::codec_bench::Encoded, String> {
    use union_core::codec_bench::{Codec, RATES};
    let union_core::codec_bench::Case { codec, mbps } = trial.case();

    if !RATES.contains(&mbps) {
        return Err("unsupported benchmark bitrate".into());
    }
    let output = match codec {
        Codec::H264 => MFVideoFormat_H264,
        Codec::Hevc | Codec::Main10 => MFVideoFormat_HEVC,
    };
    let com = ComMta::new().map_err(|error| evidence("CoInitializeEx", error))?;
    let mf = MediaFoundation::new().map_err(|error| evidence("MFStartup", error))?;
    // A hardware registration can omit P010 even when the encoder accepts it.
    // Filter only on compressed output, then require the exact input at runtime.
    let result = enumerate_hardware_encoders(None, output, &com, &mf)
        .map_err(|error| evidence("MFTEnumEx(HARDWARE)", error))
        .and_then(|list| {
            if list.count == 0 {
                return Err(format!("no hardware {} encoder registered", codec.name()));
            }
            encoder::stream_encoder::benchmark(&list, trial, output)
        });
    match (result, mf.close()) {
        (result, Ok(())) => result,
        (Ok(_), Err(error)) => Err(evidence("MFShutdown", error)),
        (Err(detail), Err(error)) => Err(format!("{detail}; MFShutdown: {error}")),
    }
}

fn inventory<'owner>(
    report: &mut Report,
    codec: VideoCodec,
    com: &'owner ComMta,
    mf: &'owner MediaFoundation,
) -> Result<Activations<'owner>> {
    // The separate registration-only diagnostic runs only in H.264 ServeView.
    // ServeControl retains just the exact NV12 -> requested codec activations.
    report.hardware_nv12_hevc_inventory =
        crate::report::hevc_inventory::inventory(report.mode, || {
            enumerate_hardware_encoders(Some(MFVideoFormat_NV12), MFVideoFormat_HEVC, com, mf)
                .map(|array| array.count)
                .map_err(|error| error.code().0)
        });
    let array = enumerate_hardware_encoders(
        Some(MFVideoFormat_NV12),
        encoder::output_format(codec).0,
        com,
        mf,
    )?;
    let stream = matches!(
        report.mode,
        Mode::SyntheticStream | Mode::SyntheticVideoLoopback | Mode::ServeView | Mode::ServeControl
    );
    if stream && array.count > 16 {
        return Err(unexpected(
            "excessive hardware activation count for stream probe",
        ));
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
        let hardware_url = if stream {
            None
        } else {
            attribute(
                "MFT_ENUM_HARDWARE_URL_Attribute",
                attribute_string(activation, &MFT_ENUM_HARDWARE_URL_Attribute),
                &mut errors,
            )
        };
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
    if let Invocation::ServeView(view) = invocation {
        live::run(view, report);
        return None;
    }
    with_media(
        report,
        VideoCodec::H264,
        None,
        |activations, report| match invocation {
            Invocation::Probe(capture) => {
                run_capture(capture, activations, report);
                None
            }
            Invocation::SyntheticFixture(_) => encode_synthetic(activations, report),
            Invocation::SyntheticStream | Invocation::SyntheticVideoLoopback => {
                encoder::stream_encoder::probe(activations, report);
                None
            }
            Invocation::InventoryOnly => None,
            Invocation::ServeView(_) => unreachable!("live mode owns admission before media setup"),
        },
    )
    .flatten()
    .filter(|_| report.synthetic_ready())
}

fn with_media<T>(
    report: &mut Report,
    codec: VideoCodec,
    startup: Option<Permit<'_>>,
    work: impl FnOnce(&mut Activations<'_>, &mut Report) -> T,
) -> Option<T> {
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
            drop(startup);
            drop(com);
            report.shutdown =
                Stage::succeeded("CoUninitialize balanced COM; MFStartup did not succeed");
            return None;
        }
    };
    report.runtime = Stage::succeeded(
        if report.mode == Mode::SyntheticVideoLoopback || report.mode.live() {
            "COM MTA and MFStartup(LITE); QUIC driver is separate from Media Foundation"
        } else {
            "COM MTA and MFStartup(LITE); no networking subsystem requested"
        },
    );
    let result = match inventory(report, codec, &com, &mf) {
        Ok(mut activations) => {
            // Reserve synchronous startup only; streaming takes its own permits.
            drop(startup);
            // Activation-store attributes are diagnostic only. In particular,
            // runtime ASYNC must be queried from the activated IMFTransform;
            // its absence on IMFActivate is not an inventory failure.
            report.inventory = Stage::succeeded(format!(
                "MFTEnumEx hardware VIDEO_ENCODER NV12 -> {}: {} entries; optional activation attributes may be unavailable; enumeration alone is not encoding proof",
                match codec {
                    VideoCodec::H264 => "H264",
                    VideoCodec::Hevc => "HEVC",
                },
                report.hardware_mfts.len()
            ));
            Some(work(&mut activations, report))
        }
        Err(error) => {
            drop(startup);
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
    result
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
    fn new(device: &IDirect3DDevice, size: windows::Graphics::SizeInt32) -> Result<Self> {
        Ok(Self {
            session: None,
            pool: Direct3D11CaptureFramePool::CreateFreeThreaded(
                device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                CAPTURE_POOL_SIZE,
                size,
            )?,
            close_attempted: false,
        })
    }

    fn start<P>(
        &mut self,
        item: &GraphicsCaptureItem,
        local_cursor: bool,
        admit: impl Fn() -> Result<P>,
    ) -> Result<()> {
        self.session = Some({
            let _permit = admit()?;
            self.pool.CreateCaptureSession(item)?
        });
        let session = self.session.as_ref().expect("session just created");
        if local_cursor {
            let _permit = admit()?;
            session.SetIsCursorCaptureEnabled(false)?;
            if session.IsCursorCaptureEnabled()? {
                return Err(unexpected("capture did not disable the composited cursor"));
            }
        }
        let _permit = admit()?;
        session.StartCapture()
    }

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
    context: ID3D11DeviceContext,
}

fn capture_owned(
    args: &CaptureArgs,
    report: &mut Report,
    deadline: Instant,
) -> Result<Option<OwnedCapture>> {
    let (mut source, ()) = CaptureSource::prepare(args.monitor_index, report, false, |_| Ok(()))?;
    let result = (|| {
        source.start(|| Ok(()))?;
        while Instant::now() < deadline {
            if source
                .with_candidate(
                    report,
                    false,
                    || Ok(Some(())),
                    |_, _| Ok(()),
                    |source, (frame, _), (), report| {
                        source.copy(
                            frame,
                            Instant::now() + Duration::from_millis(500),
                            &|| Ok(()),
                            report,
                        )?;
                        Ok(Some(LiveCandidate::Copied(())))
                    },
                )?
                .is_some()
            {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(4));
        }
        report.stop_reason = Some("capture_deadline_without_frame".into());
        Err(unexpected("no real frames copied before capture deadline"))
    })();
    let closed = source
        .resources
        .finish(result, &mut report.cleanup_errors)?;
    if closed.is_none() {
        return Ok(None);
    }
    let texture = source
        .owned
        .take()
        .ok_or_else(|| unexpected("missing owned capture texture"))?;
    Ok(Some(OwnedCapture {
        texture,
        context: source.context.clone(),
    }))
}

const CAPTURE_POOL_SIZE: i32 = 2;

// Own the pool, session and serial immediate context on the native thread.
// WinRT is declared last so capture references drop before its apartment guard.
struct CaptureSource {
    resources: CaptureResources,
    monitor: HMONITOR,
    item: GraphicsCaptureItem,
    close_notice: Option<(i64, std::sync::mpsc::Receiver<()>)>,
    size: windows::Graphics::SizeInt32,
    owned: Option<ID3D11Texture2D>,
    /// Takes consent pictures from memory. Allocated for the first prompt.
    #[cfg(target_arch = "aarch64")]
    uploaded: Option<ID3D11Texture2D>,
    query: ID3D11Query,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    gpu_input: bool,
    local_cursor: bool,
    _winrt: WinRtMta,
}

impl CapturePool for CaptureSource {
    type Frame = (Direct3D11CaptureFrame, Instant);
    type Error = Error;

    fn dequeue(&mut self) -> Result<Option<Self::Frame>> {
        Ok(try_frame(&self.resources.pool)?.map(|frame| (frame, Instant::now())))
    }

    fn close((frame, _): Self::Frame) -> Result<()> {
        frame.Close()
    }
}

impl CaptureSource {
    fn prepare<T>(
        monitor_index: Option<usize>,
        report: &mut Report,
        gpu_input: bool,
        validate: impl FnOnce(windows::Graphics::SizeInt32) -> Result<T>,
    ) -> Result<(Self, T)> {
        let winrt = WinRtMta::new()?;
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
        let selected = match monitor_index {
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
        let validated_size = validate(size)?;
        let mut device = None;
        let mut context = None;
        let mut flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        if gpu_input {
            flags |= D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        }
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                flags,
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
        let resources = CaptureResources::new(&winrt_device, size)?;
        Ok((
            Self {
                resources,
                item,
                monitor: monitors.handles[selected],
                size,
                close_notice: None,
                owned: None,
                #[cfg(target_arch = "aarch64")]
                uploaded: None,
                query,
                device,
                context,
                winrt_device,
                gpu_input,
                local_cursor: report
                    .live_view
                    .as_ref()
                    .is_some_and(|live| live.local_cursor),
                _winrt: winrt,
            },
            validated_size,
        ))
    }

    fn watch_item(&mut self, closed: impl Fn() + Send + 'static) -> Result<()> {
        use windows::Foundation::TypedEventHandler;
        // The last COM reference to the delegate owns the only sender.
        // Disconnect, not just RemoveClosed, proves the delegate is gone.
        let (lifetime, released) = std::sync::mpsc::channel();
        let handler = TypedEventHandler::<GraphicsCaptureItem, windows::core::IInspectable>::new(
            move |_, _| {
                let _keep_alive = &lifetime;
                closed(); // Atomic store only. No locks, WinRT calls or unwind.
                Ok(())
            },
        );
        let token = self.item.Closed(&handler)?;
        self.close_notice = Some((token, released));
        Ok(())
    }

    fn unwatch_item(&mut self, errors: &mut Vec<String>) -> bool {
        let Some((token, released)) = self.close_notice.take() else {
            return true;
        };
        if let Err(error) = self.item.RemoveClosed(token) {
            errors.push(evidence("GraphicsCaptureItem.RemoveClosed", error));
            return false;
        }
        if !matches!(
            released.recv_timeout(Duration::from_millis(500)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        ) {
            errors.push("capture item callback did not quiesce".into());
            return false;
        }
        true
    }

    fn start<P>(&mut self, admit: impl Fn() -> Result<P>) -> Result<()> {
        self.resources.start(&self.item, self.local_cursor, admit)
    }

    /// Only between leases. Bind to the original capture item and device,
    /// never reselect a display by index or reset the QPC watermark.
    fn refresh<P>(
        &mut self,
        admit: impl Fn() -> Result<P>,
        errors: &mut Vec<String>,
    ) -> Result<()> {
        let mut next = {
            let _permit = admit()?;
            CaptureResources::new(&self.winrt_device, self.size)?
        };
        if let Err(error) = next.start(&self.item, self.local_cursor, admit) {
            let _ = next.finish::<()>(Err(unexpected("refresh abandoned")), errors);
            return Err(error);
        }
        let mut old = std::mem::replace(&mut self.resources, next);
        if old.close_attempted {
            // A verified desktop pause closed both resources before return.
            return Ok(());
        }
        old.finish(Ok(()), errors)?
            .ok_or_else(|| unexpected("previous WGC session did not close"))
    }

    fn with_frame<T, P>(
        &mut self,
        report: &mut Report,
        latest: bool,
        admit: impl Fn() -> Result<Option<P>>,
        handle: impl FnMut(
            &mut Self,
            &(Direct3D11CaptureFrame, Instant),
            i64,
            &mut Report,
        ) -> Result<Option<LiveCandidate<T>>>,
    ) -> Result<Option<LiveCandidate<T>>> {
        self.with_candidate(
            report,
            latest,
            admit,
            |source, (frame, _)| {
                live::check_source_size(source, frame.ContentSize()?)?;
                Ok(frame.SystemRelativeTime()?.Duration)
            },
            handle,
        )
    }

    /// A complete BGRA picture from the consent helper, into the texture that
    /// WGC copies normally fill. Synchronous for the caller's memory.
    #[cfg(target_arch = "aarch64")]
    fn upload(&mut self, pixels: &[u8], pitch: usize, report: &mut Report) -> Result<()> {
        let texture = self
            .owned
            .as_ref()
            .filter(|_| pixels.len() == pitch * self.size.Height as usize)
            .ok_or_else(|| unexpected("consent picture does not match the captured display"))?;
        // UpdateSubresource silently leaves the CPU path's mappable texture
        // unchanged, which would pass off the last desktop picture as the
        // prompt. Both paths therefore copy from non-mappable memory.
        if self.uploaded.is_none() {
            let mut description = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: a live texture, a complete description and one output.
            unsafe {
                texture.GetDesc(&mut description);
                description.Usage = D3D11_USAGE_DEFAULT;
                description.BindFlags = 0;
                description.CPUAccessFlags = 0;
                self.device
                    .CreateTexture2D(&description, None, Some(&mut self.uploaded))?;
            }
        }
        let uploaded = self
            .uploaded
            .as_ref()
            .ok_or_else(|| unexpected("CreateTexture2D returned no consent texture"))?;
        // SAFETY: the checked slice covers every row of these same-sized
        // BGRA8 textures. The serial immediate context orders both copies
        // after any conversion still reading the previous picture.
        unsafe {
            self.context.UpdateSubresource(
                uploaded,
                0,
                None,
                pixels.as_ptr().cast(),
                pitch as u32,
                0,
            );
            self.context.CopyResource(texture, uploaded);
            self.context.Flush();
        }
        // Same accounting as one leased, copied and released capture frame.
        report.capture_frames_received += 1;
        report.capture_frames_released += 1;
        report.capture_frames_copied += 1;
        report.copy_gpu_completions += 1;
        Ok(())
    }

    fn copy<P>(
        &mut self,
        frame: &Direct3D11CaptureFrame,
        gpu_deadline: Instant,
        admit: &impl Fn() -> Result<P>,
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
        if content.Width != self.size.Width
            || content.Height != self.size.Height
            || content.Width as u32 != description.Width
            || content.Height as u32 != description.Height
        {
            return Err(unexpected(
                "empty or resized frame; dynamic resize/recreation not implemented",
            ));
        }
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
        if description.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            || description.ArraySize != 1
            || description.MipLevels != 1
            || description.SampleDesc.Count != 1
        {
            return Err(unexpected(
                "unsupported capture texture layout; expected single-plane BGRA8",
            ));
        }
        if self.owned.is_none() {
            let _permit = admit()?;
            // The GPU path never maps WGC pixels. The protected immediate
            // context orders reuse of this BGRA target after the prior blit
            // to a separate NV12 allocator lease, even while MF encodes it.
            if self.gpu_input {
                description.Usage = D3D11_USAGE_DEFAULT;
                description.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
                description.CPUAccessFlags = 0;
            } else {
                description.Usage = D3D11_USAGE_STAGING;
                description.BindFlags = 0;
                description.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            }
            description.MiscFlags = 0;
            unsafe {
                self.device
                    .CreateTexture2D(&description, None, Some(&mut self.owned))?;
            }
        }
        let texture = self
            .owned
            .as_ref()
            .ok_or_else(|| unexpected("CreateTexture2D returned no owned texture"))?;
        {
            let _permit = admit()?;
            unsafe {
                self.context.CopyResource(texture, &source);
                self.context.End(&self.query);
                self.context.Flush();
            }
        }
        // Give an already-started copy its bounded wait even if authority is
        // lost mid-copy: the WGC lease must survive until the GPU stops using it.
        loop {
            let mut complete = BOOL(0);
            unsafe {
                self.context.GetData(
                    &self.query,
                    Some((&mut complete as *mut BOOL).cast()),
                    size_of::<BOOL>() as u32,
                    0,
                )?;
            }
            if complete.as_bool() {
                break;
            }
            let remaining = gpu_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(unexpected(
                    "GPU copy did not complete before bounded deadline",
                ));
            }
            std::thread::sleep(remaining.min(Duration::from_millis(1)));
        }
        report.copy_gpu_completions += 1;
        report.capture_frames_copied += 1;
        report.last_frame_width = Some(description.Width);
        report.last_frame_height = Some(description.Height);
        report
            .capture_pixel_format
            .get_or_insert_with(|| "BGRA8".into());
        Ok(())
    }
}

fn encode_owned(captured: &OwnedCapture, activations: &Activations, report: &mut Report) {
    let deadline = Instant::now() + Duration::from_secs(5);
    match encoder::encode_captured(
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
