//! A child process isolates potentially stuck driver/COM calls. The supervisor
//! itself performs no capture. Forced termination is NEVER graceful-cleanup proof.
use crate::cli::{Args, Mode};
use crate::report::{Report, Stage};
use std::io::{self, IsTerminal, Read, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub const WORKER_FLAG: &str = "--union-internal-worker-v1";
const WORKER_PRELUDE: &[u8] = b"UNION-HOST-WORKER/1\n";
const OUTPUT_LIMIT: usize = 1_048_576;
type Drain = mpsc::Receiver<Result<Vec<u8>, String>>;

// The private argv flag plus framed stdin prevents accidental activation. It
// is not authentication against a local caller deliberately constructing both.
// A real public mode (including explicit --probe consent for capture) is still
// required before the worker can reach native code.
pub fn check_worker_handoff() -> Result<(), &'static str> {
    let stdin = io::stdin();
    if stdin.is_terminal() || !stdin_is_pipe(&stdin) {
        return Err("stdin must be a pipe, not a terminal or other input source");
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
fn stdin_is_pipe(stdin: &io::Stdin) -> bool {
    use std::os::windows::io::{AsRawHandle, RawHandle};

    // Signature and FILE_TYPE_PIPE from the Windows SDK fileapi.h/WinBase.h.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileType(file: RawHandle) -> u32;
    }
    const FILE_TYPE_PIPE: u32 = 0x0003;
    // SAFETY: this only queries the process's borrowed stdin handle, without
    // closing or mutating it. Null/invalid handles are not reported as pipes.
    (unsafe { GetFileType(stdin.as_raw_handle()) }) == FILE_TYPE_PIPE
}

#[cfg(unix)]
fn stdin_is_pipe(stdin: &io::Stdin) -> bool {
    use std::fs::File;
    use std::os::fd::AsFd;
    use std::os::unix::fs::FileTypeExt;

    stdin
        .as_fd()
        .try_clone_to_owned()
        .and_then(|fd| File::from(fd).metadata())
        .is_ok_and(|metadata| metadata.file_type().is_fifo())
}

#[cfg(not(any(windows, unix)))]
fn stdin_is_pipe(_: &io::Stdin) -> bool {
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
    command
        .arg(WORKER_FLAG)
        .arg(match args.mode {
            Mode::InventoryOnly => "--inventory-only",
            Mode::Probe => "--probe",
        })
        .arg("--json");
    if args.mode == Mode::Probe {
        command.args(["--seconds", &args.seconds.to_string()]);
        if let Some(index) = args.monitor_index {
            command.args(["--monitor-index", &index.to_string()]);
        }
    }
    // Includes startup/inventory/capture/cleanup; driver calls cannot silently
    // extend the capture duration indefinitely. Inventory gets 15 seconds.
    let budget = Duration::from_secs(match args.mode {
        Mode::Probe => args.seconds + 10,
        Mode::InventoryOnly => 15,
    });
    let (status, stdout, stderr) = supervise(command, budget)?;
    let report: Report = serde_json::from_slice(&stdout).map_err(|error| {
        format!(
            "worker report invalid ({status}): {error}; stderr={}",
            String::from_utf8_lossy(&stderr)
        )
    })?;
    if report.schema_version != 1
        || report.mode != args.mode
        || report.os != std::env::consts::OS
        || report.process_arch != std::env::consts::ARCH
        || status.code() != Some(i32::from(report.exit_code()))
    {
        return Err(format!(
            "worker identity/schema/exit status mismatch: {status}"
        ));
    }
    Ok(report)
}

fn drain(mut pipe: impl Read + Send + 'static) -> io::Result<Drain> {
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
                    let retain = count.min(OUTPUT_LIMIT.saturating_sub(bytes.len()));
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

fn connect(child: &mut Child) -> Result<(Drain, Drain), String> {
    let mut stdin = child.stdin.take().ok_or("worker stdin pipe missing")?;
    let stdout = drain(child.stdout.take().ok_or("worker stdout pipe missing")?)
        .map_err(|error| format!("start worker stdout drain: {error}"))?;
    let stderr = drain(child.stderr.take().ok_or("worker stderr pipe missing")?)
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
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>), String> {
    let deadline = Instant::now() + budget;
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("spawn worker: {error}"))?;
    supervise_child(&mut child, deadline, budget)
}

fn supervise_child(
    child: &mut Child,
    deadline: Instant,
    budget: Duration,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>), String> {
    let (stdout, stderr) = connect(child)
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
    fn owned_child_fixture() {
        // Portable subprocess fixture only. Never invokes a Windows probe and
        // is not a native acceptance case (not an ignored test either).
        let action = std::env::var(FIXTURE_ENV);
        if matches!(action.as_deref(), Ok(action) if action != "unconnected") {
            check_worker_handoff().unwrap();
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
                        Report::new(args)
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
        let (status, output, _) = supervise(command, Duration::from_secs(3)).unwrap();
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
        let error = supervise_child(&mut child, Instant::now() + budget, budget).unwrap_err();
        assert!(error.contains("worker stdin pipe missing"), "{error}");
        assert!(error.contains("terminated/reaped"), "{error}");
        assert_ne!(child.try_wait().unwrap().unwrap().code(), Some(37));
    }

    #[test]
    fn real_child_output_and_exit_are_retained() {
        let (status, output, _) = supervise(fixture("output"), Duration::from_secs(3)).unwrap();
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
        let error = supervise(fixture("sleep"), Duration::from_millis(80)).unwrap_err();
        assert!(error.contains("deadline"), "{error}");
        assert!(error.contains("terminated/reaped"), "{error}");
        assert!(start.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn oversized_child_output_does_not_deadlock_or_get_accepted() {
        let error = supervise(fixture("overflow"), Duration::from_secs(3)).unwrap_err();
        assert!(error.contains("exceeded bounded report limit"), "{error}");
    }
}
