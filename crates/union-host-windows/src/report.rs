use crate::cli::{Args, Invocation, Mode};
use crate::fixture;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    NotRun,
    Succeeded,
    Failed,
    Unsupported,
    NotImplemented,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Stage {
    pub status: Status,
    pub detail: String,
}

#[allow(dead_code)] // Windows-only constructors are still checked by portable tests.
impl Stage {
    pub fn not_run(detail: impl Into<String>) -> Self {
        Self {
            status: Status::NotRun,
            detail: detail.into(),
        }
    }
    pub fn succeeded(detail: impl Into<String>) -> Self {
        Self {
            status: Status::Succeeded,
            detail: detail.into(),
        }
    }
    pub fn failed(detail: impl Into<String>) -> Self {
        Self {
            status: Status::Failed,
            detail: detail.into(),
        }
    }
    pub fn unsupported(detail: impl Into<String>) -> Self {
        Self {
            status: Status::Unsupported,
            detail: detail.into(),
        }
    }
    pub fn not_implemented(detail: impl Into<String>) -> Self {
        Self {
            status: Status::NotImplemented,
            detail: detail.into(),
        }
    }
    fn ok(&self) -> bool {
        self.status == Status::Succeeded
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MftInfo {
    pub clsid: Option<String>,
    pub friendly_name: Option<String>,
    pub hardware_url: Option<String>,
    pub async_transform: Option<bool>,
    pub attribute_errors: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub index: usize,
    pub primary: bool,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FixtureOutput {
    #[serde(flatten)]
    pub stage: Stage,
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Report {
    pub schema_version: u32,
    pub mode: Mode,
    pub os: String,
    pub process_arch: String,
    pub native_arch: Option<String>,
    pub requested_seconds: u64,
    pub requested_monitor_index: Option<usize>,
    pub selected_monitor_index: Option<usize>,
    pub architecture: Stage,
    pub runtime: Stage,
    pub inventory: Stage,
    pub capture: Stage,
    pub encoding: Stage,
    pub shutdown: Stage,
    pub hardware_mfts: Vec<MftInfo>,
    pub monitors: Vec<MonitorInfo>,
    pub capture_frames_received: u64,
    pub capture_frames_copied: u64,
    pub capture_frames_released: u64,
    pub copy_gpu_completions: u64,
    pub last_frame_width: Option<u32>,
    pub last_frame_height: Option<u32>,
    pub capture_pixel_format: Option<String>,
    pub encoded_samples: u64,
    pub selected_encoder_clsid: Option<String>,
    pub encoder_async_runtime: Option<bool>,
    pub encode_input_source: Option<String>,
    pub conversion_path: Option<String>,
    pub converted_frames: u64,
    pub encoder_input_samples: u64,
    pub need_input_events: u64,
    pub have_output_events: u64,
    pub encoded_bytes: u64,
    pub validated_h264_samples: u64,
    pub h264_sample_layout: Option<String>,
    pub h264_nal_types: Vec<u8>,
    pub h264_sps_bytes: Vec<usize>,
    pub h264_pps_bytes: Vec<usize>,
    pub encoder_drained: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synthetic_fixture: Option<FixtureOutput>,
    pub elapsed_ms: u64,
    pub stop_reason: Option<String>,
    pub cleanup_errors: Vec<String>,
}

/// A copied frame can proceed only after both close calls succeed. Cleanup
/// evidence never replaces a capture error; the caller owns the native lifetimes.
#[cfg(any(windows, test))]
pub fn after_capture_close<T, E>(
    capture: Result<T, E>,
    errors: &mut Vec<String>,
    close_session: impl FnOnce() -> Result<(), String>,
    close_pool: impl FnOnce() -> Result<(), String>,
) -> Result<Option<T>, E> {
    let session = close_session();
    let pool = close_pool();
    let closed = session.is_ok() && pool.is_ok();
    errors.extend([session, pool].into_iter().filter_map(Result::err));
    capture.map(|texture| closed.then_some(texture))
}

impl Report {
    pub fn new(args: &Args) -> Self {
        let synthetic = args.mode() == Mode::SyntheticFixture;
        let (seconds, monitor_index) = match &args.invocation {
            Invocation::Probe(capture) => (capture.seconds, capture.monitor_index),
            Invocation::InventoryOnly => (10, None),
            Invocation::SyntheticFixture(_) => (0, None),
        };
        Self {
            schema_version: 1,
            mode: args.mode(),
            os: std::env::consts::OS.into(),
            process_arch: std::env::consts::ARCH.into(),
            native_arch: None,
            requested_seconds: seconds,
            requested_monitor_index: monitor_index,
            selected_monitor_index: None,
            architecture: Stage::not_run("native Windows ARM64 check has not run"),
            runtime: Stage::not_run("COM/MF not initialized"),
            inventory: Stage::not_run("no hardware transforms enumerated"),
            capture: Stage::not_run(if synthetic {
                "WGC, monitor enumeration and D3D11 capture are not used in synthetic fixture mode"
            } else {
                "capture requires explicit --probe; inventory does not capture"
            }),
            encoding: Stage::not_run("no hardware transform activated; inventory does not encode"),
            shutdown: Stage::not_run("no native resources acquired"),
            hardware_mfts: Vec::new(),
            monitors: Vec::new(),
            capture_frames_received: 0,
            capture_frames_copied: 0,
            capture_frames_released: 0,
            copy_gpu_completions: 0,
            last_frame_width: None,
            last_frame_height: None,
            capture_pixel_format: None,
            encoded_samples: 0,
            selected_encoder_clsid: None,
            encoder_async_runtime: None,
            encode_input_source: synthetic.then(|| fixture::SOURCE.into()),
            conversion_path: None,
            converted_frames: 0,
            encoder_input_samples: 0,
            need_input_events: 0,
            have_output_events: 0,
            encoded_bytes: 0,
            validated_h264_samples: 0,
            h264_sample_layout: None,
            h264_nal_types: Vec::new(),
            h264_sps_bytes: Vec::new(),
            h264_pps_bytes: Vec::new(),
            encoder_drained: false,
            synthetic_fixture: synthetic.then(|| FixtureOutput {
                stage: Stage::not_run(
                    "no file published; requires verified single-frame encode and native shutdown",
                ),
                width: fixture::WIDTH,
                height: fixture::HEIGHT,
                bytes: 0,
            }),
            elapsed_ms: 0,
            stop_reason: None,
            cleanup_errors: Vec::new(),
        }
    }

    #[cfg(any(windows, test))]
    pub fn capture_failed(&mut self, detail: String) {
        self.capture = Stage::failed(detail);
        self.stop_reason
            .get_or_insert_with(|| "capture_error".into());
    }

    #[cfg(any(windows, test))]
    pub fn finish_shutdown(&mut self) {
        self.shutdown = if self.cleanup_errors.is_empty() {
            Stage::succeeded(
                "acquired frame/session/pool resources closed; activated encoder shutdown verified when applicable; MFShutdown and CoUninitialize completed",
            )
        } else {
            Stage::failed("native cleanup unverified; see cleanup_errors")
        };
    }

    fn clean_runtime(&self) -> bool {
        self.architecture.ok()
            && self.runtime.ok()
            && self.inventory.ok()
            && self.shutdown.ok()
            && self.cleanup_errors.is_empty()
    }

    pub fn synthetic_ready(&self) -> bool {
        self.mode == Mode::SyntheticFixture
            && self.clean_runtime()
            && self.capture.status == Status::NotRun
            && self.monitors.is_empty()
            && self.selected_monitor_index.is_none()
            && self.capture_frames_received == 0
            && self.capture_frames_copied == 0
            && self.capture_frames_released == 0
            && self.copy_gpu_completions == 0
            && self.last_frame_width.is_none()
            && self.last_frame_height.is_none()
            && self.capture_pixel_format.is_none()
            && self.encoding.ok()
            && self.selected_encoder_clsid.as_ref().is_some_and(|id| {
                self.hardware_mfts
                    .iter()
                    .any(|entry| entry.clsid.as_ref() == Some(id))
            })
            && self.encoder_async_runtime == Some(true)
            && self.encode_input_source.as_deref() == Some(fixture::SOURCE)
            && self.converted_frames == 1
            && self.encoder_input_samples == 1
            && self.need_input_events >= 1
            && self.have_output_events == 1
            && self.encoded_samples == 1
            && (1..=fixture::MAX_BYTES as u64).contains(&self.encoded_bytes)
            && self.validated_h264_samples == 1
            && self.h264_sample_layout.as_deref() == Some("annex_b")
            && matches!(self.h264_sps_bytes.as_slice(), [bytes] if (5..=4096).contains(bytes))
            && matches!(self.h264_pps_bytes.as_slice(), [bytes] if (2..=4096).contains(bytes))
            && fixture::canonical_nal_order(&self.h264_nal_types)
            && self.encoder_drained
            && self.synthetic_fixture.as_ref().is_some_and(|output| {
                output.width == fixture::WIDTH && output.height == fixture::HEIGHT
            })
    }

    pub fn exit_code(&self) -> u8 {
        if self.architecture.status == Status::Unsupported {
            return 2;
        }
        if !self.clean_runtime() {
            return 1;
        }
        match self.mode {
            Mode::InventoryOnly => 0,
            Mode::SyntheticFixture => u8::from(
                !(self.synthetic_ready()
                    && self.synthetic_fixture.as_ref().is_some_and(|output| {
                        output.stage.ok() && output.bytes == self.encoded_bytes
                    })),
            ),
            Mode::Probe
                if self.capture.ok()
                    && self.capture_frames_copied > 0
                    && self.copy_gpu_completions == self.capture_frames_copied
                    && self.capture_frames_received == self.capture_frames_copied
                    && self.capture_frames_received == self.capture_frames_released
                    && self.encoding.ok()
                    && self.selected_encoder_clsid.is_some()
                    && self.encoder_async_runtime == Some(true)
                    && self.encode_input_source.as_deref() == Some("captured_monitor")
                    && self.converted_frames == 1
                    && self.encoder_input_samples == self.converted_frames
                    && self.converted_frames <= self.capture_frames_copied
                    && self.need_input_events >= self.encoder_input_samples
                    && self.have_output_events >= self.encoded_samples
                    && self.encoded_samples > 0
                    && self.encoded_bytes > 0
                    && self.validated_h264_samples == self.encoded_samples
                    && matches!(self.h264_sample_layout.as_deref(), Some("annex_b" | "avcc"))
                    && !self.h264_sps_bytes.is_empty()
                    && !self.h264_pps_bytes.is_empty()
                    && self
                        .h264_nal_types
                        .iter()
                        .any(|kind| (1..=5).contains(kind))
                    && self.encoder_drained =>
            {
                0
            }
            Mode::Probe => 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::CaptureArgs;

    fn report(mode: Mode) -> Report {
        Report::new(&Args {
            invocation: match mode {
                Mode::InventoryOnly => Invocation::InventoryOnly,
                Mode::Probe => Invocation::Probe(CaptureArgs {
                    seconds: 1,
                    monitor_index: None,
                }),
                Mode::SyntheticFixture => {
                    Invocation::SyntheticFixture(fixture::FixturePath::parse("new.h264").unwrap())
                }
            },
            json: true,
        })
    }

    fn initialized(report: &mut Report) {
        report.architecture = Stage::succeeded("unit fixture, not a native observation");
        report.runtime = Stage::succeeded("unit fixture");
        report.inventory = Stage::succeeded("unit fixture enumeration (zero entries)");
        report.shutdown = Stage::succeeded("unit fixture");
    }

    #[test]
    fn capture_close_requires_both_and_preserves_a_separate_capture_error() {
        use std::cell::RefCell;

        let failure = |name| Some(String::from(name));
        for (capture, session, pool, expected) in [
            (Ok(42), None, None, Ok(Some(42))),
            (Ok(42), failure("session"), None, Ok(None)),
            (Ok(42), None, failure("pool"), Ok(None)),
            (Ok(42), failure("session"), failure("pool"), Ok(None)),
            (
                Err("capture"),
                failure("session"),
                failure("pool"),
                Err("capture"),
            ),
        ] {
            let calls = RefCell::new(Vec::new());
            let mut errors = Vec::new();
            let result = after_capture_close(
                capture,
                &mut errors,
                || {
                    calls.borrow_mut().push("session");
                    session.clone().map_or(Ok(()), Err)
                },
                || {
                    calls.borrow_mut().push("pool");
                    pool.clone().map_or(Ok(()), Err)
                },
            );
            assert_eq!(calls.into_inner(), ["session", "pool"]);
            assert_eq!(
                errors,
                [session, pool].into_iter().flatten().collect::<Vec<_>>()
            );
            assert_eq!(result, expected);
        }
    }

    #[test]
    fn capture_failed_preserves_deadline_stop_reason_in_json() {
        let mut r = report(Mode::Probe);
        r.stop_reason = Some("capture_deadline_without_frame".into());
        r.capture_failed("no real frames copied before capture deadline".into());
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["stop_reason"], "capture_deadline_without_frame");
        assert_eq!(json["capture"]["status"], "failed");
        assert_eq!(
            json["capture"]["detail"],
            "no real frames copied before capture deadline"
        );
        assert_eq!(json["capture_frames_copied"], 0);

        let mut r = report(Mode::Probe);
        r.capture_failed("capture API error".into());
        assert_eq!(r.stop_reason.as_deref(), Some("capture_error"));
    }

    #[test]
    fn unrun_is_failure() {
        assert_eq!(report(Mode::Probe).exit_code(), 1);
    }

    #[test]
    fn unsupported_platform_is_exit_two() {
        let mut r = report(Mode::Probe);
        r.architecture = Stage::unsupported("unit fixture");
        assert_eq!(r.exit_code(), 2);
    }

    #[test]
    fn inventory_success_does_not_claim_hardware_support() {
        let mut r = report(Mode::InventoryOnly);
        initialized(&mut r);
        assert_eq!(r.exit_code(), 0);
        assert_eq!(r.capture.status, Status::NotRun);
        assert_eq!(r.encoding.status, Status::NotRun);
        assert_eq!(r.encoded_samples, 0);
    }

    #[test]
    fn capture_and_enumeration_cannot_pass_full_probe() {
        let mut r = report(Mode::Probe);
        initialized(&mut r);
        r.capture = Stage::succeeded("unit fixture");
        r.capture_frames_received = 1;
        r.capture_frames_copied = 1;
        r.capture_frames_released = 1;
        r.copy_gpu_completions = 1;
        assert_eq!(r.exit_code(), 1);
        r.encoding = Stage::succeeded("unit fixture");
        assert_eq!(r.exit_code(), 1, "zero output samples must fail");
        r.encoded_samples = 1;
        assert_eq!(
            r.exit_code(),
            1,
            "raw sample count alone is not encode proof"
        );
        complete_encoding_fixture(&mut r);
        assert_eq!(r.exit_code(), 0);
        r.encode_input_source = Some("SYNTHETIC_PROBE_ONLY".into());
        assert_eq!(
            r.exit_code(),
            1,
            "synthetic input cannot pass captured-frame proof"
        );
        r.encode_input_source = Some("captured_monitor".into());
        r.capture_frames_released = 0;
        assert_eq!(r.exit_code(), 1, "unreleased frame must fail");
    }

    fn complete_encoding_fixture(r: &mut Report) {
        r.encoding = Stage::succeeded("synthetic unit state");
        r.encoded_samples = 1;
        r.selected_encoder_clsid = Some("synthetic unit fixture CLSID".into());
        r.encoder_async_runtime = Some(true);
        r.encode_input_source = Some("captured_monitor".into());
        r.converted_frames = 1;
        r.encoder_input_samples = 1;
        r.need_input_events = 1;
        r.have_output_events = 1;
        r.encoded_bytes = 12;
        r.validated_h264_samples = 1;
        r.h264_sample_layout = Some("annex_b".into());
        r.h264_nal_types = vec![5];
        r.h264_sps_bytes = vec![4];
        r.h264_pps_bytes = vec![2];
        r.encoder_drained = true;
    }

    fn complete_probe_fixture() -> Report {
        let mut r = report(Mode::Probe);
        initialized(&mut r);
        r.capture = Stage::succeeded("synthetic unit state");
        r.capture_frames_received = 1;
        r.capture_frames_released = 1;
        r.capture_frames_copied = 1;
        r.copy_gpu_completions = 1;
        complete_encoding_fixture(&mut r);
        assert_eq!(r.exit_code(), 0);
        r
    }

    #[test]
    fn inconsistent_capture_counters_cannot_pass_even_with_output() {
        let mut r = complete_probe_fixture();
        r.copy_gpu_completions = 0;
        assert_eq!(r.exit_code(), 1, "missing GPU completion");
        r.copy_gpu_completions = 1;
        r.capture_frames_received = 2;
        r.capture_frames_released = 2;
        assert_eq!(
            r.exit_code(),
            1,
            "received/released exceeds copied/completed"
        );
    }

    #[test]
    fn cleanup_failure_is_never_success() {
        let mut r = complete_probe_fixture();
        r.cleanup_errors
            .push("unit fixture: encoder shutdown timeout".into());
        assert_eq!(r.exit_code(), 1);
        r.finish_shutdown();
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["encoding"]["status"], "succeeded");
        assert_eq!(json["shutdown"]["status"], "failed");
        assert_eq!(
            json["cleanup_errors"][0],
            "unit fixture: encoder shutdown timeout"
        );
        assert_eq!(r.exit_code(), 1);
    }

    #[test]
    fn json_is_explicit_about_missing_encoding() {
        let r = report(Mode::Probe);
        let value = serde_json::to_value(r).unwrap();
        assert_eq!(value["encoding"]["status"], "not_run");
        assert_eq!(value["encoded_samples"], 0);
        assert_eq!(value["capture_frames_copied"], 0);
    }
}
