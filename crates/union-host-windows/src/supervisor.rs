//! A child process isolates potentially stuck driver/COM calls. The supervisor
//! itself performs no capture. Forced termination is NEVER graceful-cleanup proof.
use crate::cli::{Args, Invocation, Mode};
use crate::desktop_pipe;
use crate::fixture;
use crate::report::{Report, Stage, Status};
use std::io::{self, IsTerminal, Read, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub const WORKER_FLAG: &str = "--union-internal-worker-v1";
const WORKER_PRELUDE: &[u8] = b"UNION-HOST-WORKER/1\n";
const OUTPUT_LIMIT: usize = 1_048_576;
pub(crate) fn admission_seconds(access: crate::cli::Access) -> u64 {
    match access {
        crate::cli::Access::View => 15,
        crate::cli::Access::Control => union_core::wire::CONTROL_ADMISSION_SECONDS,
    }
}
// Additional time for WGC/encoder startup, the in-flight frame, drain/FIN,
// peer close and endpoint idle, plus parent/worker startup and report output.
const VIEW_OUTER_GRACE_SECS: u64 = 17;
type Drain = mpsc::Receiver<Result<Vec<u8>, String>>;

pub(crate) fn launcher_connected() -> bool {
    let mut input = io::stdin();
    let mut bytes = [0; desktop_pipe::START.len()];
    is_pipe(&input)
        && is_pipe(&io::stdout())
        && input.read_exact(&mut bytes).is_ok()
        && bytes == desktop_pipe::START
}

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
    if mode == Mode::SyntheticStream {
        let stdout = io::stdout();
        if stdout.is_terminal() || !is_pipe(&stdout) {
            return Err("stdout must be a pipe for a synthetic stream worker");
        }
    }
    if mode == Mode::SyntheticVideoLoopback {
        let stdout = io::stdout();
        if stdout.is_terminal() || !is_pipe(&stdout) {
            return Err("stdout must be a pipe for a synthetic video loopback worker");
        }
    }
    if mode.live() {
        let stdout = io::stdout();
        if stdout.is_terminal() || !is_pipe(&stdout) {
            return Err("stdout must be a pipe for a live view worker");
        }
    }
    let mut reader = stdin.lock();
    let mut prelude = [0; WORKER_PRELUDE.len()];
    if reader.read_exact(&mut prelude).is_err() || prelude != WORKER_PRELUDE {
        return Err("missing, truncated or invalid prelude");
    }
    #[cfg(windows)]
    if *desktop_pipe::MANAGED {
        drop(reader);
        return crate::control_stop::watch_owner().map_err(|_| "cannot watch desktop owner");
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
    if let Some(owner) = *desktop_pipe::OWNER {
        command.arg(owner);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0);
        }
    }
    command.arg(WORKER_FLAG);
    if !args.mode().live() {
        command.arg("--json");
    }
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
        Invocation::SyntheticStream => {
            command.arg("--synthetic-stream");
            15
        }
        Invocation::SyntheticVideoLoopback => {
            command.arg("--synthetic-video-loopback");
            15
        }
        Invocation::ServeView(view) => {
            command
                .args([
                    view.access.flag(),
                    &view.bind.to_string(),
                    &view.client_ip.to_string(),
                ])
                .arg(&view.client_cert)
                .args([
                    &view.client_pin.to_string(),
                    "--monitor-index",
                    &view.monitor_index.to_string(),
                ]);
            if view.gpu_input {
                command.args([
                    "--gpu-input",
                    "--codec",
                    view.codec.name(),
                    "--fps",
                    &u32::from(view.rate).to_string(),
                    "--mbps",
                    &u32::from(view.bitrate).to_string(),
                ]);
            }
            if view.local_cursor {
                command.arg("--local-cursor");
            }
            if let Some(mode) = view.clipboard_argument() {
                command.args(["--clipboard", mode]);
            }
            if let Some(mode) = view.files_argument() {
                command.args(["--file-clipboard", mode]);
            }
            if let Some(mode) = view.image_clipboard_argument() {
                command.args(["--image-clipboard", mode]);
            }
            if view.playback_audio {
                command.arg("--playback-audio");
            }
            if view.administrator_windows {
                command.arg("--administrator-windows");
            }
            match view.seconds {
                Some(seconds) => {
                    command.args(["--seconds", &seconds.to_string()]);
                }
                None => {
                    command.arg("--until-disconnect");
                }
            }
            command.arg("--json");
            view.seconds.unwrap_or(0) + admission_seconds(view.access) + VIEW_OUTER_GRACE_SECS
        }
    });
    let stdout_limit = OUTPUT_LIMIT
        + if args.mode() == Mode::SyntheticFixture {
            fixture::MAX_BYTES + 1
        } else {
            0
        };
    let desktop = matches!(&args.invocation, Invocation::ServeView(view) if view.seconds.is_none());
    let (status, stdout, stderr) = supervise_mode(command, budget, stdout_limit, desktop)?;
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
    if let Invocation::ServeView(view) = &args.invocation
        && (report.requested_seconds != view.seconds.unwrap_or(0)
            || report.requested_monitor_index != Some(view.monitor_index)
            || report.live_view.as_ref().is_none_or(|live| {
                live.gpu_input_requested != view.gpu_input
                    || live.codec != view.codec
                    || live.requested_fps != view.rate
                    || live.target_mbps != view.bitrate
                    || live.until_disconnect != view.seconds.is_none()
                    || live.local_cursor != view.local_cursor
                    || live.clipboard.is_some() != view.clipboard.enabled()
                    || live.clipboard.as_ref().is_some_and(|stats| {
                        (stats.sent != 0 && !(stats.paired && view.clipboard.send))
                            || (stats.received != 0 && !(stats.paired && view.clipboard.receive))
                    })
                    || live.input.as_ref().is_some_and(|input| {
                        input.elevated.is_some() && !view.administrator_windows
                    })
            }))
    {
        return Err(
            "worker live-view report disagrees with requested mode, monitor, input path, codec, rate, clipboard, administrator windows or duration".into(),
        );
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
    if let Some(boundary) = report
        .live_view
        .as_ref()
        .and_then(|live| live.desktop_boundary)
        && (code != Some(1)
            || report.stop_reason.as_deref() != Some("desktop_retryable_boundary")
            || report.verified_desktop_boundary() != Some(boundary))
    {
        return Err("worker retry boundary disagrees with verified teardown".into());
    }
    if !payload.is_empty() || code != Some(i32::from(report.exit_code())) {
        return Err("worker payload/exit status mismatch".into());
    }
    Ok((report, None))
}

fn drain(
    mut pipe: impl Read + Send + 'static,
    limit: usize,
    progress: Option<mpsc::SyncSender<Instant>>,
) -> io::Result<Drain> {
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
                    let mut chunk = &buffer[..count];
                    if bytes.is_empty()
                        && let Some(ref sender) = progress
                    {
                        while let Some((&tag, rest)) = chunk.split_first() {
                            match tag {
                                PROGRESS => {
                                    let _ = sender.try_send(watchdog_now());
                                }
                                desktop_pipe::READY | desktop_pipe::CONNECTED
                                    if *desktop_pipe::MANAGED =>
                                {
                                    let _ = desktop_pipe::notify(tag);
                                }
                                _ => break,
                            }
                            chunk = rest;
                        }
                    }
                    let retain = chunk.len().min(limit.saturating_sub(bytes.len()));
                    bytes.extend_from_slice(&chunk[..retain]);
                    overflow |= retain != chunk.len();
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => break Err(format!("read worker output: {error}")),
            }
        };
        let _ = sender.send(result);
    })?;
    Ok(receiver)
}

fn connect(
    child: &mut Child,
    stdout_limit: usize,
    progress: Option<mpsc::SyncSender<Instant>>,
    stopping: &std::sync::Arc<std::sync::OnceLock<Instant>>,
) -> Result<(Drain, Drain), String> {
    let mut stdin = child.stdin.take().ok_or("worker stdin pipe missing")?;
    let stdout = drain(
        child.stdout.take().ok_or("worker stdout pipe missing")?,
        stdout_limit,
        progress,
    )
    .map_err(|error| format!("start worker stdout drain: {error}"))?;
    let stderr = drain(
        child.stderr.take().ok_or("worker stderr pipe missing")?,
        OUTPUT_LIMIT,
        None,
    )
    .map_err(|error| format!("start worker stderr drain: {error}"))?;
    // The console path closes its only writer immediately. In desktop mode
    // loss of either parent must also close the worker's cancellation pipe.
    stdin
        .write_all(WORKER_PRELUDE)
        .map_err(|error| format!("write worker prelude: {error}"))?;
    if *desktop_pipe::MANAGED {
        let stopping = stopping.clone();
        std::thread::Builder::new()
            .spawn(move || {
                let _ = io::stdin().read(&mut [0]);
                let _ = stopping.set(watchdog_now() + STOP_GRACE);
                drop(stdin);
            })
            .map_err(|error| format!("start desktop stop relay: {error}"))?;
    }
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

#[cfg(any(test, all(windows, target_arch = "aarch64")))]
pub(crate) fn supervise(
    command: Command,
    budget: Duration,
    stdout_limit: usize,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>), String> {
    supervise_mode(command, budget, stdout_limit, false)
}

fn supervise_mode(
    mut command: Command,
    budget: Duration,
    stdout_limit: usize,
    desktop: bool,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>), String> {
    let deadline = watchdog_now() + budget;
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("spawn worker: {error}"))?;
    supervise_child_mode(&mut child, deadline, budget, stdout_limit, desktop)
}

#[cfg(test)]
fn supervise_child(
    child: &mut Child,
    deadline: Instant,
    budget: Duration,
    stdout_limit: usize,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>), String> {
    supervise_child_mode(child, deadline, budget, stdout_limit, false)
}

// The worker sends only this prefix byte while the foreground desktop is
// making progress. It cannot occur at the start of a JSON report. No pulse
// ever extends a timed run or an outstanding input lease.
const PROGRESS: u8 = 0x1e;
pub(crate) const DESKTOP_GRACE: Duration = Duration::from_secs(30);
const STOP_GRACE: Duration = Duration::from_secs(12);

fn watchdog_now() -> Instant {
    #[cfg(all(windows, target_arch = "aarch64"))]
    if *desktop_pipe::MANAGED {
        return desktop_pipe::awake_instant();
    }
    Instant::now()
}

#[cfg(windows)]
pub(crate) fn desktop_progress() -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(&[PROGRESS])?;
    out.flush()
}

fn supervise_child_mode(
    child: &mut Child,
    deadline: Instant,
    budget: Duration,
    stdout_limit: usize,
    desktop: bool,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>), String> {
    let (progress, pulses) = mpsc::sync_channel(1);
    let stopping = std::sync::Arc::new(std::sync::OnceLock::new());
    let (stdout, stderr) = connect(child, stdout_limit, desktop.then_some(progress), &stopping)
        .map_err(|error| terminate_and_reap(child, &format!("worker handoff failed: {error}")))?;
    let mut limit = deadline;
    let status = match wait_for_progress(
        &mut limit,
        watchdog_now,
        || child.try_wait(),
        std::thread::sleep,
        &pulses,
        || stopping.get().copied(),
    ) {
        Ok(Some(status)) => status,
        Ok(None) => {
            let cause = if desktop {
                "desktop worker exceeded admission or progress deadline".to_string()
            } else {
                format!("worker exceeded {} ms overall deadline", budget.as_millis())
            };
            return Err(terminate_and_reap(child, &cause));
        }
        Err(error) => {
            let cause = format!("worker wait failed: {error}");
            return Err(terminate_and_reap(child, &cause));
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
fn wait_for_exit<T>(
    mut deadline: Instant,
    now: impl FnMut() -> Instant,
    poll: impl FnMut() -> io::Result<Option<T>>,
    sleep: impl FnMut(Duration),
) -> io::Result<Option<T>> {
    wait_for_progress(&mut deadline, now, poll, sleep, &mpsc::channel().1, || None)
}

fn wait_for_progress<T>(
    limit: &mut Instant,
    mut now: impl FnMut() -> Instant,
    mut poll: impl FnMut() -> io::Result<Option<T>>,
    mut sleep: impl FnMut(Duration),
    pulses: &mpsc::Receiver<Instant>,
    stop_at: impl Fn() -> Option<Instant>,
) -> io::Result<Option<T>> {
    loop {
        if let Ok(at) = pulses.try_recv()
            && at < *limit
        {
            *limit = at + DESKTOP_GRACE;
        }
        let deadline = stop_at().map_or(*limit, |stop| stop.min(*limit));
        if now() >= deadline {
            break;
        }
        match poll()? {
            // The poll can observe an exit or return after the deadline even
            // if it started on time. Do not pass a late exit to report validation.
            Some(status) => {
                let end = stop_at().map_or(deadline, |stop| stop.min(deadline));
                return Ok((now() < end).then_some(status));
            }
            None => {
                let remaining = deadline.saturating_duration_since(now());
                if remaining.is_zero() {
                    break;
                }
                sleep(Duration::from_millis(5).min(remaining));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::{TEST_ANNEX_B, TestDirectory};
    use crate::report::MftInfo;
    use std::cell::Cell;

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

    #[test]
    fn a_report_cannot_claim_effects_outside_the_host_bound() {
        let crate::cli::ParseResult::Run(mut args) = Args::parse(
            [
                "--serve-control",
                "192.168.1.10:4433",
                "192.168.1.11",
                "mac.der",
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "--monitor-index",
                "0",
                "--clipboard",
                "to-mac",
                "--json",
            ]
            .map(str::to_owned),
        )
        .unwrap() else {
            panic!("expected control mode");
        };
        let mut report = Report::new(&args);
        let code = Some(i32::from(report.exit_code()));
        let live = report.live_view.as_mut().unwrap();
        live.clipboard = Some(
            union_net::text::TextStats {
                paired: true,
                failed: false,
                sent: 4,
                received: 1,
                rejected: 2,
            }
            .into(),
        );
        let invalid = serde_json::to_vec(&report).unwrap();
        assert!(read_worker_report(&args, code, &invalid).is_err());
        report
            .live_view
            .as_mut()
            .unwrap()
            .clipboard
            .as_mut()
            .unwrap()
            .received = 0;
        let valid = serde_json::to_vec(&report).unwrap();
        assert!(read_worker_report(&args, code, &valid).is_ok());
        assert_eq!(
            serde_json::to_value(&report).unwrap()["live_view"]["clipboard"],
            serde_json::json!({"paired":true,"failed":false,"sent":4,"received":0,"rejected":2})
        );
        let Invocation::ServeView(view) = &mut args.invocation else {
            unreachable!()
        };
        view.clipboard = Default::default();
        assert!(read_worker_report(&args, code, &valid).is_err());
        assert!(
            serde_json::to_value(Report::new(&args)).unwrap()["live_view"]
                .get("clipboard")
                .is_none()
        );
        let mut elevated = serde_json::to_value(Report::new(&args)).unwrap();
        elevated["live_view"]["input"] = serde_json::json!({
            "inserted": 1, "cleanup_inserted": 0, "unresolved": 0,
            "elevated": {"connections": 1, "inserted": 1},
        });
        let elevated = serde_json::to_vec(&elevated).unwrap();
        assert!(read_worker_report(&args, code, &elevated).is_err());
        let Invocation::ServeView(view) = &mut args.invocation else {
            unreachable!()
        };
        view.administrator_windows = true;
        assert!(read_worker_report(&args, code, &elevated).is_ok());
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
    fn progress_prefix_is_opt_in_and_cannot_hide_malformed_worker_output() {
        let payload = [PROGRESS, PROGRESS, b'{', PROGRESS, b'}'];
        let (tx, rx) = mpsc::sync_channel(1);
        let desktop = drain(io::Cursor::new(payload), 3, Some(tx)).unwrap();
        assert_eq!(desktop.recv().unwrap().unwrap(), &payload[2..]);
        assert!(rx.try_recv().is_ok());
        let timed = drain(io::Cursor::new(payload), 3, None).unwrap();
        assert!(timed.recv().unwrap().is_err());
    }

    #[test]
    fn desktop_pulses_extend_only_a_live_worker_and_never_resurrect_a_stall() {
        let (send, pulses) = mpsc::sync_channel(1);
        let start = Instant::now();
        let now = std::cell::Cell::new(start);
        let mut stop = start + DESKTOP_GRACE;
        let workday = Duration::from_secs(8 * 60 * 60);
        let status = wait_for_progress(
            &mut stop,
            || now.get(),
            || Ok(None::<()>),
            |_| {
                let at = now.get()
                    + if now.get() < start + workday {
                        Duration::from_secs(5)
                    } else {
                        DESKTOP_GRACE
                    };
                now.set(at);
                send.send(at).unwrap();
            },
            &pulses,
            || None,
        )
        .unwrap();
        assert_eq!(status, None);
        assert_eq!(now.get(), start + workday + DESKTOP_GRACE);
    }

    #[test]
    fn desktop_stop_has_a_fixed_cleanup_deadline_despite_late_progress() {
        let (send, pulses) = mpsc::sync_channel(1);
        let start = Instant::now();
        let now = Cell::new(start);
        let mut limit = start + DESKTOP_GRACE;
        let cutoff = start + STOP_GRACE;
        let status = wait_for_progress(
            &mut limit,
            || now.get(),
            || {
                assert!(now.get() < cutoff);
                Ok(None::<()>)
            },
            |_| {
                now.set(now.get() + Duration::from_secs(1));
                send.send(now.get()).unwrap();
            },
            &pulses,
            || Some(cutoff),
        )
        .unwrap();
        assert_eq!(status, None);
        assert_eq!(now.get(), cutoff);
    }

    #[test]
    fn watchdog_does_not_poll_at_or_after_deadline() {
        let deadline = Instant::now();
        for elapsed in [Duration::ZERO, Duration::from_millis(1)] {
            let mut polls = 0;
            let status = wait_for_exit(
                deadline,
                || deadline + elapsed,
                || {
                    polls += 1;
                    Ok(Some(37))
                },
                |_| panic!("expired watchdog slept"),
            )
            .unwrap();
            assert_eq!((status, polls), (None, 0));
        }
    }

    #[test]
    fn watchdog_rejects_ready_exit_observed_at_or_after_deadline() {
        let start = Instant::now();
        let deadline = start + Duration::from_millis(1);
        for elapsed in [Duration::ZERO, Duration::from_millis(1)] {
            let now = Cell::new(start);
            let mut polls = 0;
            let status = wait_for_exit(
                deadline,
                || now.get(),
                || {
                    polls += 1;
                    now.set(deadline + elapsed);
                    Ok(Some(37))
                },
                |_| panic!("ready exit caused sleep"),
            )
            .unwrap();
            assert_eq!((status, polls), (None, 1));
        }
    }

    #[test]
    fn watchdog_accepts_ready_exit_observed_before_deadline() {
        let start = Instant::now();
        let deadline = start + Duration::from_millis(2);
        let now = Cell::new(start);
        let status = wait_for_exit(
            deadline,
            || now.get(),
            || {
                now.set(start + Duration::from_millis(1));
                Ok(Some(37))
            },
            |_| panic!("ready exit caused sleep"),
        )
        .unwrap();
        assert_eq!(status, Some(37));
    }

    #[test]
    fn watchdog_limits_pending_sleep_to_remaining_budget() {
        let start = Instant::now();
        let deadline = start + Duration::from_millis(8);
        let now = Cell::new(start);
        let mut sleeps = Vec::new();
        let status = wait_for_exit::<()>(
            deadline,
            || now.get(),
            || Ok(None),
            |delay| {
                sleeps.push(delay);
                now.set(now.get() + delay);
            },
        )
        .unwrap();
        assert_eq!(status, None);
        assert_eq!(sleeps, [Duration::from_millis(5), Duration::from_millis(3)]);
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
