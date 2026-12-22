//! Standalone, local capability queries. Never start a stream or submit a frame.
use std::{io::Write, process::ExitCode};

pub(super) fn run() -> ExitCode {
    #[cfg(windows)]
    let (record, code) = native::collect();
    #[cfg(not(windows))]
    let (record, code) = (
        serde_json::json!({"error": "Windows required; no encoder queries performed"}),
        ExitCode::from(2),
    );
    let mut stdout = std::io::stdout().lock();
    match serde_json::to_writer(&mut stdout, &record)
        .map_err(std::io::Error::from)
        .and_then(|()| stdout.write_all(b"\n"))
        .and_then(|()| stdout.flush())
    {
        Ok(()) => code,
        Err(_) => ExitCode::FAILURE,
    }
}

#[cfg(any(windows, test))]
#[derive(serde::Serialize)]
struct SetTypes {
    set_output_hresult: i32,
    set_input_hresult: Option<i32>,
    both_s_ok: bool,
}

#[cfg(any(windows, test))]
fn set_types(output: i32, set_input: impl FnOnce() -> i32) -> SetTypes {
    let input = (output == 0).then(set_input);
    SetTypes {
        set_output_hresult: output,
        set_input_hresult: input,
        both_s_ok: input == Some(0),
    }
}

#[cfg(windows)]
mod native {
    use super::{ExitCode, SetTypes, set_types};
    use serde::Serialize;
    use serde_json::{Value, json};
    use std::ptr;
    use windows::Win32::Foundation::{E_NOTIMPL, E_UNEXPECTED, HMODULE, S_OK};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::{
        COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    };
    use windows::core::{GUID, Interface};

    const WIDTH: u32 = 1920;
    const HEIGHT: u32 = 1080;
    const FPS: u32 = 60;
    const BITRATE: u32 = 16_000_000;
    const MAX_ENCODERS: u32 = 16;

    struct Input {
        name: &'static str,
        subtype: GUID,
        dxgi: DXGI_FORMAT,
        stride: u32,
        rows: u32,
        h264: eAVEncH264VProfile,
        hevc: eAVEncH265VProfile,
    }

    const INPUTS: [Input; 4] = [
        Input {
            name: "NV12",
            subtype: MFVideoFormat_NV12,
            dxgi: DXGI_FORMAT_NV12,
            stride: WIDTH,
            rows: HEIGHT * 3 / 2,
            h264: eAVEncH264VProfile_Base,
            hevc: eAVEncH265VProfile_Main_420_8,
        },
        Input {
            name: "P010",
            subtype: MFVideoFormat_P010,
            dxgi: DXGI_FORMAT_P010,
            stride: WIDTH * 2,
            rows: HEIGHT * 3 / 2,
            h264: eAVEncH264VProfile_High10,
            hevc: eAVEncH265VProfile_Main_420_10,
        },
        Input {
            name: "AYUV",
            subtype: MFVideoFormat_AYUV,
            dxgi: DXGI_FORMAT_AYUV,
            stride: WIDTH * 4,
            rows: HEIGHT,
            h264: eAVEncH264VProfile_444,
            hevc: eAVEncH265VProfile_Main_444_8,
        },
        Input {
            name: "Y410",
            subtype: MFVideoFormat_Y410,
            dxgi: DXGI_FORMAT_Y410,
            stride: WIDTH * 4,
            rows: HEIGHT,
            h264: eAVEncH264VProfile_444,
            hevc: eAVEncH265VProfile_Main_444_10,
        },
    ];

    // Leave an API failure distinct from zero matches, an absent attribute or a
    // negative capability bit. Never include driver URLs, paths or device IDs.
    #[derive(Serialize)]
    struct Failure {
        failed: &'static str,
        hresult: i32,
    }
    type Probe<T> = Result<T, Failure>;

    fn query<T>(failed: &'static str, result: windows::core::Result<T>) -> Probe<T> {
        result.map_err(|error| Failure {
            failed,
            hresult: error.code().0,
        })
    }

    fn unexpected(failed: &'static str) -> Failure {
        Failure {
            failed,
            hresult: E_UNEXPECTED.0,
        }
    }

    fn evidence<T: Serialize>(result: Probe<T>) -> Value {
        match result {
            Ok(value) => json!(value),
            Err(error) => json!(error),
        }
    }

    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    struct MediaFoundation(bool);
    impl Drop for MediaFoundation {
        fn drop(&mut self) {
            if self.0 {
                let _ = unsafe { MFShutdown() };
            }
        }
    }

    pub(super) fn collect() -> (Value, ExitCode) {
        match inventory() {
            Ok(report) => report,
            Err(error) => (json!(error), ExitCode::FAILURE),
        }
    }

    fn inventory() -> Probe<(Value, ExitCode)> {
        query("CoInitializeEx", unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()
        })?;
        let _apartment = Apartment;
        // MFSTARTUP_LITE (NOSOCKET) avoids the socket startup performed by FULL.
        query("MFStartup", unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_LITE)
        })?;
        let mut mf = MediaFoundation(true);
        let mut complete = true;
        let codecs =
            [("H264", MFVideoFormat_H264), ("HEVC", MFVideoFormat_HEVC)].map(|(codec, output)| {
                let registered = INPUTS.each_ref().map(|input| {
                    let matches = enumerate(Some(input.subtype), output).map(|list| list.count);
                    complete &= matches.is_ok();
                    json!({"input": input.name, "hardware_mft_count": evidence(matches)})
                });
                // Registration may omit an input subtype. Probe each output-only
                // candidate, not just the subset returned by a paired filter.
                let candidates = encoders(output, &mut complete);
                complete &= candidates.is_ok();
                json!({"codec": codec, "registration_only": registered,
                "output_only_candidates": candidates.unwrap_or_else(|error| json!(error))})
            });
        let gpu = video_processor(&mut complete);
        complete &= gpu.is_ok();
        mf.0 = false;
        let shutdown = query("MFShutdown", unsafe { MFShutdown() });
        complete &= shutdown.is_ok();
        let record = json!({
            "process_arch": std::env::consts::ARCH,
            "scope": "Hardware MFT type negotiation only, no DXGI manager or samples. SetType does not prove emitted profile, bit depth, chroma, throughput or GPU interoperability. D3D11 is queried independently on the default hardware adapter; no blit.",
            "requested": {"width": WIDTH, "height": HEIGHT, "fps": FPS, "bitrate_bps": BITRATE,
                "scan": "progressive", "color": "BT.709 limited"},
            "hardware_encoders": codecs,
            "d3d11_bgra8_full_709_to_limited_709": gpu.unwrap_or_else(|error| json!(error)),
            "mf_shutdown": evidence(shutdown.map(|()| true)),
        });
        Ok((
            record,
            if complete {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            },
        ))
    }

    struct Activations {
        ptr: *mut Option<IMFActivate>,
        count: u32,
    }
    impl Drop for Activations {
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                // MFTEnumEx transfers one reference per entry and a separate
                // CoTaskMem allocation, including entries we didn't activate.
                unsafe {
                    ptr::drop_in_place(ptr::slice_from_raw_parts_mut(
                        self.ptr,
                        self.count as usize,
                    ));
                    CoTaskMemFree(Some(self.ptr.cast()));
                }
            }
        }
    }

    fn enumerate(input: Option<GUID>, output: GUID) -> Probe<Activations> {
        let video = |guid| MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: guid,
        };
        let input = input.map(video);
        let output = video(output);
        let mut list = Activations {
            ptr: ptr::null_mut(),
            count: 0,
        };
        query("MFTEnumEx", unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE,
                input.as_ref().map(ptr::from_ref),
                Some(&output),
                &mut list.ptr,
                &mut list.count,
            )
        })?;
        if list.count > 0 && list.ptr.is_null() {
            return Err(unexpected("MFTEnumEx null array"));
        }
        Ok(list)
    }

    fn encoders(output: GUID, complete: &mut bool) -> Probe<Value> {
        let list = enumerate(None, output)?;
        let mut candidates = Vec::new();
        for index in 0..list.count.min(MAX_ENCODERS) {
            // The activation reference is borrowed only while list owns it.
            let activation = unsafe { &*list.ptr.add(index as usize) }
                .as_ref()
                .ok_or_else(|| unexpected("null IMFActivate"))?;
            let clsid = query("MFT_TRANSFORM_CLSID_Attribute", unsafe {
                activation.GetGUID(&MFT_TRANSFORM_CLSID_Attribute)
            })
            .map(|guid| format!("{guid:?}"));
            let mut attempts = Vec::new();
            for input in &INPUTS {
                let profile = if output == MFVideoFormat_H264 {
                    input.h264.0
                } else {
                    input.hevc.0
                } as u32;
                // ShutdownObject releases the cached instance so the next
                // requested profile always starts with a fresh transform.
                let transform = query("ActivateObject", unsafe {
                    activation.ActivateObject::<IMFTransform>()
                });
                let transform = match transform {
                    Ok(transform) => transform,
                    Err(error) => {
                        *complete = false;
                        attempts.push(json!({"input": input.name, "activation": error}));
                        break;
                    }
                };
                let detail = inspect(&transform, input, output, profile, complete);
                *complete &= detail.is_ok();
                let shutdown = unsafe { (activation.vtable().ShutdownObject)(activation.as_raw()) };
                attempts.push(
                    json!({"input": input.name, "requested_mf_mt_mpeg2_profile": profile,
                    "activation": true, "runtime": detail.unwrap_or_else(|error| json!(error)),
                    "shutdown_object_hresult": shutdown.0}),
                );
                if shutdown != S_OK {
                    *complete = false;
                    break;
                }
            }
            candidates.push(json!({"clsid": evidence(clsid), "attempts": attempts}));
        }
        *complete &= list.count <= MAX_ENCODERS;
        Ok(
            json!({"count": list.count, "truncated": list.count > MAX_ENCODERS, "encoders": candidates}),
        )
    }

    fn inspect(
        transform: &IMFTransform,
        input: &Input,
        output: GUID,
        profile: u32,
        complete: &mut bool,
    ) -> Probe<Value> {
        let attrs = query("GetAttributes", unsafe { transform.GetAttributes() })?;
        let flag = |key: &GUID| {
            query("GetUINT32", unsafe { attrs.GetUINT32(key) }).map(|value| value != 0)
        };
        let asynchronous = flag(&MF_TRANSFORM_ASYNC);
        let aware = flag(&MF_SA_D3D11_AWARE);
        let setup = if matches!(asynchronous, Ok(true)) {
            query("MF_TRANSFORM_ASYNC_UNLOCK", unsafe {
                attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
            })
        } else {
            Ok(())
        };
        let types = setup.and_then(|()| negotiate(transform, input, output, profile));
        *complete &= types.is_ok();
        Ok(
            json!({"asynchronous": evidence(asynchronous), "d3d11_aware": evidence(aware), "types": evidence(types)}),
        )
    }

    fn negotiate(
        transform: &IMFTransform,
        input: &Input,
        output: GUID,
        profile: u32,
    ) -> Probe<SetTypes> {
        let (mut inputs, mut outputs) = (0, 0);
        query("GetStreamCount", unsafe {
            transform.GetStreamCount(&mut inputs, &mut outputs)
        })?;
        if (inputs, outputs) != (1, 1) {
            return Err(unexpected("requires one input and one output stream"));
        }
        let (mut ins, mut outs) = ([0], [0]);
        let (input_id, output_id) = match unsafe { transform.GetStreamIDs(&mut ins, &mut outs) } {
            Ok(()) => (ins[0], outs[0]),
            Err(error) if error.code() == E_NOTIMPL => (0, 0),
            Err(error) => {
                return Err(Failure {
                    failed: "GetStreamIDs",
                    hresult: error.code().0,
                });
            }
        };
        let (source, encoded) = query("build media types", media_types(input, output, profile))?;
        // The projected methods erase positive HRESULTs. Keep the exact status
        // and use flags=0 (commit, not TEST_ONLY) on this private instance.
        let table = transform.vtable();
        let raw = transform.as_raw();
        let out = unsafe { (table.SetOutputType)(raw, output_id, encoded.as_raw(), 0) };
        Ok(set_types(out.0, || unsafe {
            (table.SetInputType)(raw, input_id, source.as_raw(), 0).0
        }))
    }

    fn media_types(
        input: &Input,
        output: GUID,
        profile: u32,
    ) -> windows::core::Result<(IMFMediaType, IMFMediaType)> {
        unsafe {
            let source = MFCreateMediaType()?;
            let encoded = MFCreateMediaType()?;
            for (media, subtype) in [(&source, &input.subtype), (&encoded, &output)] {
                media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                media.SetGUID(&MF_MT_SUBTYPE, subtype)?;
                media.SetUINT64(
                    &MF_MT_FRAME_SIZE,
                    (u64::from(WIDTH) << 32) | u64::from(HEIGHT),
                )?;
                media.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(FPS) << 32) | 1)?;
                media.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
                media.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                media.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
                media.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
                media.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
                media.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            }
            source.SetUINT32(&MF_MT_DEFAULT_STRIDE, input.stride)?;
            source.SetUINT32(&MF_MT_SAMPLE_SIZE, input.stride * input.rows)?;
            source.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;
            source.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
            encoded.SetUINT32(&MF_MT_AVG_BITRATE, BITRATE)?;
            encoded.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
            Ok((source, encoded))
        }
    }

    fn video_processor(complete: &mut bool) -> Probe<Value> {
        let mut device = None;
        query("D3D11CreateDevice", unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
        })?;
        let device = device.ok_or_else(|| unexpected("missing D3D11 device"))?;
        let video: ID3D11VideoDevice = query("ID3D11VideoDevice", device.cast())?;
        let rate = DXGI_RATIONAL {
            Numerator: FPS,
            Denominator: 1,
        };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: WIDTH,
            InputHeight: HEIGHT,
            OutputFrameRate: rate,
            OutputWidth: WIDTH,
            OutputHeight: HEIGHT,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let enumerator = query("CreateVideoProcessorEnumerator", unsafe {
            video.CreateVideoProcessorEnumerator(&desc)
        })?;
        let conversion = enumerator.cast::<ID3D11VideoProcessorEnumerator1>();
        let bgra = DXGI_FORMAT_B8G8R8A8_UNORM;
        let check = |format, bit: D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT| {
            query("CheckVideoProcessorFormat", unsafe {
                enumerator.CheckVideoProcessorFormat(format)
            })
            .map(|flags| flags & bit.0 as u32 != 0)
        };
        let input = check(bgra, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT);
        *complete &= input.is_ok();
        let outputs = INPUTS.each_ref().map(|format| {
            let output = check(format.dxgi, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT);
            let pair = match &conversion {
                Ok(api) => query("CheckVideoProcessorFormatConversion", unsafe {
                    api.CheckVideoProcessorFormatConversion(bgra, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                        format.dxgi, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709)
                }).map(|value| value.as_bool()),
                Err(error) => Err(Failure { failed: "ID3D11VideoProcessorEnumerator1", hresult: error.code().0 }),
            };
            *complete &= output.is_ok() && pair.is_ok();
            json!({"format": format.name, "output_flag": evidence(output), "conversion": evidence(pair)})
        });
        Ok(json!({"bgra8_input_flag": evidence(input), "outputs": outputs}))
    }
}

#[cfg(test)]
mod tests {
    use super::set_types;

    #[test]
    fn output_requires_exact_s_ok_before_attempting_input() {
        for status in [1, -1] {
            let types = set_types(status, || panic!("must not commit input without output"));
            assert_eq!(types.set_output_hresult, status);
            assert_eq!(types.set_input_hresult, None);
            assert!(!types.both_s_ok);
        }
    }

    #[test]
    fn input_failure_or_nonzero_success_is_not_a_negotiated_pair() {
        for status in [-1, 1, 0] {
            let types = set_types(0, || status);
            assert_eq!(types.set_input_hresult, Some(status));
            assert_eq!(types.both_s_ok, status == 0);
        }
    }
}
