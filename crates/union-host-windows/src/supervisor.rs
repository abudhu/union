//! A child process isolates potentially stuck driver/COM calls. The supervisor
//! itself performs no capture. Forced termination is NEVER graceful-cleanup proof.
use crate::cli::{Args, Invocation, Mode};
use crate::fixture;
use crate::report::{Report, Stage, Status};
use std::io::{self, IsTerminal, Read, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub const WORKER_FLAG: &str = "--union-internal-worker-v1";
const WORKER_PRELUDE: &[u8] = b"UNION-HOST-WORKER/1\n";
const OUTPUT_LIMIT: usize = 1_048_576;
type Drain = mpsc::Receiver<Result<Vec<u8>, String>>;

// The private flag and framed stdin prevent accidental activation. Synthetic
// results also require a pipe, but neither check authenticates the pipe peer.
// A real public mode (including explicit --probe consent for capture) is still
// required before the worker can reach native code.
pub fn check_worker_handoff(mode: Mode) -> Result<(), &'static str> {
    let stdin = io::stdin();
    if stdin.is_terminal() || !is_pipe(&stdin) {
        return Err("stdin must be a pipe, not a terminal or other input source");
    }
    if mode == Mode::SyntheticFixture {
        let stdout = io::stdout();
        if stdout.is_terminal() || !is_pipe(&stdout) {
            return Err("stdout must be a pipe for a synthetic fixture");
        }
    }
    let mut reader = stdin.lock();
    let mut prelude = [0; WORKER_PRELUDE.len()];
    if reader.read_exact(&mut prelude).is_err() || prelude != WORKER_PRELUDE {
        return Err("missing, truncated or invalid prelude");
    }
    // The parent closes its only writer immediately. Require EOF without
    // buffering or allocating based on caller-supplied lengths.
    match reader.read_exact(&mut [0]) {
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(()),
        _ => Err("expected EOF after prelude"),
    }
}

#[cfg(windows)]
fn is_pipe(stream: &impl std::os::windows::io::AsRawHandle) -> bool {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};

    // SAFETY: this only queries the process's borrowed stdio handle, without
    // closing or mutating it. Null/invalid handles are not reported as pipes.
    (unsafe { GetFileType(HANDLE(stream.as_raw_handle())) }) == FILE_TYPE_PIPE
}

#[cfg(unix)]
fn is_pipe(stream: &impl std::os::fd::AsFd) -> bool {
    use std::fs::File;
    use std::os::unix::fs::FileTypeExt;

    stream
        .as_fd()
        .try_clone_to_owned()
        .and_then(|fd| File::from(fd).metadata())
        .is_ok_and(|metadata| metadata.file_type().is_fifo())
}

#[cfg(not(any(windows, unix)))]
fn is_pipe(_: &impl IsTerminal) -> bool {
    false
}

pub fn run(args: &Args) -> Report {
    match launch(args) {
        Ok(report) => report,
        Err(error) => {
            let mut report = Report::new(args);
            report.runtime = Stage::failed(error);
            report.shutdown = Stage::failed(
                "worker did not produce a verified final report; graceful COM/MF/WGC cleanup is unverified",
            );
            report.stop_reason = Some("supervisor_failure_or_timeout".into());
            report
        }
    }
}

fn launch(args: &Args) -> Result<Report, String> {
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut command = Command::new(executable);
    command.args([WORKER_FLAG, "--json"]);
    let budget = Duration::from_secs(match &args.invocation {
        Invocation::Probe(capture) => {
            command.args(["--probe", "--seconds", &capture.seconds.to_string()]);
            if let Some(index) = capture.monitor_index {
                command.args(["--monitor-index", &index.to_string()]);
            }
            capture.seconds + 10
        }
        Invocation::InventoryOnly => {
            command.arg("--inventory-only");
            15
        }
        Invocation::SyntheticFixture(path) => {
            command.arg("--synthetic-fixture").arg(path.as_path());
            15
        }
    });
    let stdout_limit = OUTPUT_LIMIT
        + if args.mode() == Mode::SyntheticFixture {
            fixture::MAX_BYTES + 1
        } else {
            0
        };
    let (status, stdout, stderr) = supervise(command, budget, stdout_limit)?;
    complete_worker_report(args, status.code(), &stdout).map_err(|error| {
        format!(
            "worker report invalid ({status}): {error}; stderr={}",
            String::from_utf8_lossy(&stderr)
        )
    })
}

fn complete_worker_report(args: &Args, code: Option<i32>, stdout: &[u8]) -> Result<Report, String> {
    let (mut report, payload) = read_worker_report(args, code, stdout)?;
    if let (Invocation::SyntheticFixture(path), Some(payload)) = (&args.invocation, payload) {
        // The worker has exited, the report and payload are verified, and the
        // watchdog can no longer terminate a writer partway through publication.
        let output = report
            .synthetic_fixture
            .as_mut()
            .expect("verified fixture report");
        match fixture::publish(path, payload) {
            Ok(()) => {
                output.stage =
                    Stage::succeeded("published original Annex B to a new regular local file");
                output.bytes = payload.len() as u64;
                report.stop_reason = Some("synthetic_fixture_published".into());
            }
            Err(error) => {
                output.stage = Stage::failed(format!("publish synthetic fixture: {error}"));
                report.stop_reason = Some("fixture_publish_error".into());
            }
        }
    }
    Ok(report)
}

/// Internal stdout: bounded JSON line, then raw bytes only for a completed
/// synthetic job. Keep existing capture/inventory output JSON-only and the
/// private stdin prelude unchanged. The public CLI never emits payload bytes.
pub fn write_worker_report(
    report: &Report,
    payload: Option<&[u8]>,
    mut writer: impl Write,
) -> io::Result<u8> {
    let successful_fixture = match payload {
        Some(payload)
            if report.synthetic_ready()
                && fixture::validate_size(payload.len()).is_ok()
                && payload.len() as u64 == report.encoded_bytes =>
        {
            true
        }
        None if !report.synthetic_ready() => false,
        _ => return Err(io::Error::other("inconsistent synthetic worker result")),
    };
    let json = serde_json::to_vec(report)?;
    if json.len() > OUTPUT_LIMIT {
        return Err(io::Error::other(
            "worker JSON exceeded bounded report limit",
        ));
    }
    writer.write_all(&json)?;
    writer.write_all(b"\n")?;
    if let Some(payload) = payload {
        writer.write_all(payload)?;
    }
    writer.flush()?;
    Ok(if successful_fixture {
        0
    } else {
        report.exit_code()
    })
}

fn read_worker_report<'a>(
    args: &Args,
    code: Option<i32>,
    stdout: &'a [u8],
) -> Result<(Report, Option<&'a [u8]>), String> {
    let (json, payload) = if args.mode() == Mode::SyntheticFixture {
        let delimiter = stdout
            .iter()
            .position(|&byte| byte == b'\n')
            .ok_or("missing worker JSON delimiter")?;
        (&stdout[..delimiter], &stdout[delimiter + 1..])
    } else {
        (stdout, &[][..])
    };
    if json.len() > OUTPUT_LIMIT {
        return Err("worker JSON exceeded bounded report limit".into());
    }
    let report: Report = serde_json::from_slice(json).map_err(|error| error.to_string())?;
    if report.schema_version != 1
        || report.mode != args.mode()
        || report.os != std::env::consts::OS
        || report.process_arch != std::env::consts::ARCH
    {
        return Err("worker identity/schema mismatch".into());
    }
    if report.mode == Mode::SyntheticFixture {
        let output = report
            .synthetic_fixture
            .as_ref()
            .ok_or("worker missing synthetic fixture status")?;
        if output.stage.status != Status::NotRun || output.bytes != 0 {
            return Err("worker cannot publish an output file".into());
        }
    }
    if report.synthetic_ready() {
        if code != Some(0) || payload.len() as u64 != report.encoded_bytes {
            return Err("synthetic worker exit or payload length disagrees with report".into());
        }
        let parsed = fixture::validate_bytes(payload)?;
        if parsed.nal_types != report.h264_nal_types
            || !parsed
                .sps
                .iter()
                .map(Vec::len)
                .eq(report.h264_sps_bytes.iter().copied())
            || !parsed
                .pps
                .iter()
                .map(Vec::len)
                .eq(report.h264_pps_bytes.iter().copied())
        {
            return Err("synthetic H.264 payload disagrees with worker report".into());
        }
        return Ok((report, Some(payload)));
    }
    if !payload.is_empty() || code != Some(i32::from(report.exit_code())) {
        return Err("worker payload/exit status mismatch".into());
    }
    Ok((report, None))
}

fn drain(mut pipe: impl Read + Send + 'static, limit: usize) -> io::Result<Drain> {
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new().spawn(move || {
        let mut bytes = Vec::new();
        let mut buffer = [0; 8192];
        let mut overflow = false;
        let result = loop {
            match pipe.read(&mut buffer) {
                Ok(0) if overflow => {
                    break Err("worker output exceeded bounded report limit".into());
                }
                Ok(0) => break Ok(bytes),
                Ok(count) => {
                    let retain = count.min(limit.saturating_sub(bytes.len()));
                    bytes.extend_from_slice(&buffer[..retain]);
                    overflow |= retain != count;
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => break Err(format!("read worker output: {error}")),
            }
        };
        let _ = sender.send(result);
    })?;
    Ok(receiver)
}

fn connect(child: &mut Child, stdout_limit: usize) -> Result<(Drain, Drain), String> {
    let mut stdin = child.stdin.take().ok_or("worker stdin pipe missing")?;
    let stdout = drain(
        child.stdout.take().ok_or("worker stdout pipe missing")?,
        stdout_limit,
    )
    .map_err(|error| format!("start worker stdout drain: {error}"))?;
    let stderr = drain(
        child.stderr.take().ok_or("worker stderr pipe missing")?,
        OUTPUT_LIMIT,
    )
    .map_err(|error| format!("start worker stderr drain: {error}"))?;
    // The entire fixed prelude fits in the fresh, private pipe without waiting
    // for the child to read. Drop the sole writer before waiting for the worker.
    stdin
        .write_all(WORKER_PRELUDE)
        .map_err(|error| format!("write worker prelude: {error}"))?;
    Ok((stdout, stderr))
}

fn terminate_and_reap(child: &mut Child, cause: &str) -> String {
    let killed = child.kill();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return format!(
                    "{cause}; worker terminated/reaped ({status}); native cleanup NOT verified"
                );
            }
            _ if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            outcome => {
                return format!("{cause}; kill={killed:?}; reaping UNCONFIRMED: {outcome:?}");
            }
        }
    }
}

fn supervise(
    mut command: Command,
    budget: Duration,
    stdout_limit: usize,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>), String> {
    let deadline = Instant::now() + budget;
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("spawn worker: {error}"))?;
    supervise_child(&mut child, deadline, budget, stdout_limit)
}

fn supervise_child(
    child: &mut Child,
    deadline: Instant,
    budget: Duration,
    stdout_limit: usize,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>), String> {
    let (stdout, stderr) = connect(child, stdout_limit)
        .map_err(|error| terminate_and_reap(child, &format!("worker handoff failed: {error}")))?;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            Ok(None) => {
                let cause = format!("worker exceeded {} ms overall deadline", budget.as_millis());
                return Err(terminate_and_reap(child, &cause));
            }
            Err(error) => {
                let cause = format!("worker wait failed: {error}");
                return Err(terminate_and_reap(child, &cause));
            }
        }
    };
    // Bounded even if an unexpected descendant inherited a pipe. These readers
    // have no native resources, and parent process exit ends them on failure.
    let stdout = stdout
        .recv_timeout(Duration::from_secs(1))
        .map_err(|error| format!("stdout drain deadline: {error}"))??;
    let stderr = stderr
        .recv_timeout(Duration::from_secs(1))
        .map_err(|error| format!("stderr drain deadline: {error}"))??;
    Ok((status, stdout, stderr))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::{TEST_ANNEX_B, TestDirectory};
    use crate::report::MftInfo;

    const FIXTURE_ENV: &str = "UNION_HOST_SUPERVISOR_UNIT_FIXTURE";

    fn fixture(action: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "supervisor::tests::owned_child_fixture",
                "--nocapture",
            ])
            .env(FIXTURE_ENV, action);
        command
    }

    // Test only: coherent gate fields, not proof of any native call or encode.
    fn ready_synthetic_report(args: &Args) -> Report {
        let mut r = Report::new(args);
        r.architecture = Stage::succeeded("test");
        r.runtime = Stage::succeeded("test");
        r.inventory = Stage::succeeded("test");
        r.shutdown = Stage::succeeded("test");
        r.encoding = Stage::succeeded("test");
        r.hardware_mfts.push(MftInfo {
            clsid: Some("test CLSID".into()),
            friendly_name: None,
            hardware_url: None,
            async_transform: None,
            attribute_errors: Vec::new(),
        });
        r.selected_encoder_clsid = r.hardware_mfts[0].clsid.clone();
        r.encoder_async_runtime = Some(true);
        r.converted_frames = 1;
        r.encoder_input_samples = 1;
        r.need_input_events = 1;
        r.have_output_events = 1;
        r.encoded_samples = 1;
        r.validated_h264_samples = 1;
        r.encoded_bytes = TEST_ANNEX_B.len() as u64;
        r.h264_sample_layout = Some("annex_b".into());
        r.h264_nal_types = vec![9, 7, 8, 5];
        r.h264_sps_bytes = vec![5];
        r.h264_pps_bytes = vec![2];
        r.encoder_drained = true;
        r
    }

    #[test]
    fn synthetic_gate_publishes_exact_bytes_only_after_verified_worker_exit() {
        let dir = TestDirectory::new();
        let path = dir.child("new.h264");
        let args = Args {
            invocation: Invocation::SyntheticFixture(path.clone()),
            json: true,
        };
        let r = ready_synthetic_report(&args);
        assert!(r.synthetic_ready());
        assert_eq!(r.exit_code(), 1, "encode without publication cannot pass");
        let mut wire = Vec::new();
        let code = write_worker_report(&r, Some(TEST_ANNEX_B), &mut wire).unwrap();
        assert_eq!(code, 0);
        for (code, wire) in [
            (None, wire.as_slice()),
            (Some(1), &wire),
            (Some(0), &wire[..wire.len() - 1]),
        ] {
            assert!(complete_worker_report(&args, code, wire).is_err());
            assert!(!path.as_path().exists());
        }
        let mut corrupt = wire.clone();
        corrupt[wire.len() - TEST_ANNEX_B.len() + 24] = 0xb4;
        assert!(complete_worker_report(&args, Some(0), &corrupt).is_err());
        assert!(!path.as_path().exists());
        let r = complete_worker_report(&args, Some(0), &wire).unwrap();
        assert_eq!(r.exit_code(), 0);
        let output = r.synthetic_fixture.unwrap();
        assert_eq!(output.stage.status, Status::Succeeded);
        assert_eq!(output.bytes, TEST_ANNEX_B.len() as u64);
        assert_eq!(std::fs::read(path.as_path()).unwrap(), TEST_ANNEX_B);
        let collision = complete_worker_report(&args, Some(0), &wire).unwrap();
        assert_eq!(collision.exit_code(), 1);
        let output = collision.synthetic_fixture.unwrap();
        assert_eq!(output.stage.status, Status::Failed);
        assert_eq!(output.bytes, 0);
        assert_eq!(std::fs::read(path.as_path()).unwrap(), TEST_ANNEX_B);
    }

    #[test]
    fn encoding_cleanup_and_capture_mismatches_cannot_open_a_destination() {
        let dir = TestDirectory::new();
        let path = dir.child("failed.h264");
        let args = Args {
            invocation: Invocation::SyntheticFixture(path.clone()),
            json: true,
        };
        let cases: [fn(&mut Report); 7] = [
            |r| r.encoding = Stage::failed("encoder error"),
            |r| r.cleanup_errors.push("shutdown error".into()),
            |r| r.shutdown = Stage::failed("shutdown stage error"),
            |r| r.capture_frames_received = 1,
            |r| r.encoder_drained = false,
            |r| r.validated_h264_samples = 2,
            |r| r.encoder_async_runtime = Some(false),
        ];
        for corrupt in cases {
            let mut r = ready_synthetic_report(&args);
            corrupt(&mut r);
            assert!(!r.synthetic_ready());
            assert!(write_worker_report(&r, Some(TEST_ANNEX_B), Vec::new()).is_err());
            let mut wire = Vec::new();
            assert_eq!(write_worker_report(&r, None, &mut wire).unwrap(), 1);
            let checked = complete_worker_report(&args, Some(1), &wire).unwrap();
            assert_eq!(
                checked.synthetic_fixture.unwrap().stage.status,
                Status::NotRun
            );
            wire.extend_from_slice(TEST_ANNEX_B);
            assert!(complete_worker_report(&args, Some(1), &wire).is_err());
            assert!(!path.as_path().exists());
        }
    }

    #[test]
    fn owned_child_fixture() {
        // Portable subprocess fixture only. Never invokes a Windows probe and
        // is not a native acceptance case (not an ignored test either).
        let action = std::env::var(FIXTURE_ENV);
        if matches!(action.as_deref(), Ok(action) if action != "unconnected") {
            check_worker_handoff(Mode::InventoryOnly).unwrap();
        }
        match action.as_deref() {
            Ok("sleep" | "unconnected") => {
                std::thread::sleep(Duration::from_secs(5));
                std::process::exit(37);
            }
            Ok("output") => {
                println!("owned-child-unit-fixture");
                std::process::exit(37);
            }
            Ok("overflow") => {
                use std::io::Write;
                std::io::stdout()
                    .write_all(&vec![b'x'; OUTPUT_LIMIT + 10_000])
                    .unwrap();
                std::process::exit(37);
            }
            Ok("legacy-env-routing") => {
                // Observe the actual CLI routing decision, not a platform exit
                // code that could be identical for both paths. Neither effect
                // invokes native APIs, even if the routing regresses on Windows.
                let _ = crate::run_cli(
                    ["--inventory-only".into()].into_iter(),
                    |args| {
                        println!("supervisor route");
                        Report::new(args)
                    },
                    |args| {
                        println!("direct worker route");
                        (Report::new(args), None)
                    },
                );
                std::process::exit(37);
            }
            _ => {}
        }
    }

    #[test]
    fn inherited_legacy_env_cannot_select_worker_route() {
        let mut command = fixture("legacy-env-routing");
        command.env("UNION_HOST_PROBE_CHILD", "1");
        let (status, output, _) = supervise(command, Duration::from_secs(3), OUTPUT_LIMIT).unwrap();
        assert_eq!(status.code(), Some(37));
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("supervisor route"), "{output}");
        assert!(!output.contains("direct worker route"), "{output}");
    }

    #[test]
    fn failed_handoff_terminates_and_reaps_owned_child() {
        let mut child = fixture("unconnected")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let budget = Duration::from_secs(3);
        let error =
            supervise_child(&mut child, Instant::now() + budget, budget, OUTPUT_LIMIT).unwrap_err();
        assert!(error.contains("worker stdin pipe missing"), "{error}");
        assert!(error.contains("terminated/reaped"), "{error}");
        assert_ne!(child.try_wait().unwrap().unwrap().code(), Some(37));
    }

    #[test]
    fn real_child_output_and_exit_are_retained() {
        let (status, output, _) =
            supervise(fixture("output"), Duration::from_secs(3), OUTPUT_LIMIT).unwrap();
        assert_eq!(status.code(), Some(37));
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("owned-child-unit-fixture")
        );
    }

    #[test]
    fn real_child_is_killed_and_reaped_at_deadline() {
        let start = Instant::now();
        let error =
            supervise(fixture("sleep"), Duration::from_millis(80), OUTPUT_LIMIT).unwrap_err();
        assert!(error.contains("deadline"), "{error}");
        assert!(error.contains("terminated/reaped"), "{error}");
        assert!(start.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn oversized_child_output_does_not_deadlock_or_get_accepted() {
        let error =
            supervise(fixture("overflow"), Duration::from_secs(3), OUTPUT_LIMIT).unwrap_err();
        assert!(error.contains("exceeded bounded report limit"), "{error}");
    }
}
