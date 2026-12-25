#[cfg(all(windows, target_arch = "aarch64"))]
mod audio;
mod cli;
#[cfg(all(windows, target_arch = "aarch64"))]
mod clipboard;
mod codec_benchmark;
#[cfg(any(windows, test))]
mod control_stop;
mod desktop_pipe;
#[cfg(any(all(windows, target_arch = "aarch64"), test))]
mod file_drop;
#[cfg(all(windows, target_arch = "aarch64"))]
mod files;
mod fixture;
#[cfg(any(windows, test))]
mod fixture_card;
mod host_desktop_check;
#[cfg(any(all(windows, target_arch = "aarch64"), test))]
mod host_lifecycle;
#[cfg(any(all(windows, target_arch = "aarch64"), test))]
mod host_lock_check;
#[cfg(any(all(windows, target_arch = "aarch64"), test))]
mod host_window;
#[cfg(any(all(windows, target_arch = "aarch64"), test))]
mod interactive;
#[cfg(all(windows, target_arch = "aarch64"))]
mod live_clipboard;
#[cfg(any(windows, test))]
mod loopback_outcome;
#[cfg(all(windows, target_arch = "aarch64"))]
#[path = "bin/desktop/panel.rs"]
mod panel;
#[cfg(all(windows, target_arch = "aarch64"))]
mod prompt;
mod report;
mod supervisor;
mod video_capabilities;
#[cfg(all(windows, target_arch = "aarch64"))]
mod windows_cursor;
#[cfg(any(all(windows, target_arch = "aarch64"), test))]
mod windows_lifecycle;
#[cfg(windows)]
mod windows_probe;

use union_host_windows::codec;
#[cfg(windows)]
use union_host_windows::stream;

use cli::{Args, ParseResult};
use report::Report;
#[cfg(not(windows))]
use report::Stage;

fn main() -> std::process::ExitCode {
    run_cli(
        std::env::args().skip(1 + usize::from(*desktop_pipe::MANAGED)),
        supervisor::run,
        run,
    )
}

#[cfg(all(windows, target_arch = "aarch64"))]
fn check_host_lock() -> std::process::ExitCode {
    host_lock_check::run()
}

#[cfg(not(all(windows, target_arch = "aarch64")))]
fn check_host_lock() -> std::process::ExitCode {
    std::process::ExitCode::from(2)
}

fn run_cli(
    arguments: impl Iterator<Item = String>,
    supervise: impl FnOnce(&Args) -> Report,
    worker: impl FnOnce(&Args) -> (Report, Option<Vec<u8>>),
) -> std::process::ExitCode {
    run_cli_with_checks(
        arguments,
        supervise,
        worker,
        check_host_lock,
        host_desktop_check::run,
        video_capabilities::run,
    )
}

fn run_cli_with_checks(
    arguments: impl Iterator<Item = String>,
    supervise: impl FnOnce(&Args) -> Report,
    worker: impl FnOnce(&Args) -> (Report, Option<Vec<u8>>),
    check_lock: impl FnOnce() -> std::process::ExitCode,
    check_desktop: impl FnOnce() -> std::process::ExitCode,
    check_video: impl FnOnce() -> std::process::ExitCode,
) -> std::process::ExitCode {
    // Reserve this flag even in positional slots (e.g. a certificate path).
    // A worker handoff must never turn into a local encoder activation.
    let mut arguments = arguments.collect::<Vec<_>>().into_iter();
    if *desktop_pipe::MANAGED {
        let tail = arguments.as_slice();
        let first = usize::from(tail.first().is_some_and(|s| s == supervisor::WORKER_FLAG));
        if tail.get(first).map(String::as_str) != Some("--serve-control")
            || !tail.ends_with(&["--until-disconnect".into(), "--json".into()])
        {
            return std::process::ExitCode::from(2);
        }
    }
    if arguments
        .as_slice()
        .iter()
        .any(|arg| arg == codec_benchmark::FLAG || arg == codec_benchmark::GOP_FLAG)
    {
        if *desktop_pipe::MANAGED
            || arguments
                .as_slice()
                .iter()
                .any(|arg| arg == "--video-capabilities")
        {
            return std::process::ExitCode::from(2);
        }
        return codec_benchmark::run(arguments.as_slice());
    }
    if arguments
        .as_slice()
        .iter()
        .any(|arg| arg == "--video-capabilities")
    {
        if arguments.as_slice() == ["--video-capabilities", "--json"] {
            return check_video();
        }
        eprintln!("expected --video-capabilities --json only, outside a worker");
        return std::process::ExitCode::from(2);
    }
    let worker_requested = arguments
        .as_slice()
        .first()
        .is_some_and(|arg| arg == supervisor::WORKER_FLAG);
    if worker_requested {
        arguments.next();
    }
    let args = match Args::parse(arguments) {
        Ok(ParseResult::Help) if !worker_requested => {
            println!("{}", cli::HELP);
            return std::process::ExitCode::SUCCESS;
        }
        Ok(ParseResult::Help) => {
            eprintln!("worker handoff rejected: {}", cli::EXPLICIT_MODE);
            return std::process::ExitCode::from(2);
        }
        Ok(ParseResult::PairExport(path)) if !worker_requested => return pair_export(&path),
        Ok(ParseResult::PairExport(_)) => {
            eprintln!("worker handoff rejected: pair export is not a worker mode");
            return std::process::ExitCode::from(2);
        }
        Ok(ParseResult::CheckHostLock) if !worker_requested => return check_lock(),
        Ok(ParseResult::CheckHostLock) => {
            eprintln!("worker handoff rejected: host lock check is not a worker mode");
            return std::process::ExitCode::from(2);
        }
        Ok(ParseResult::CheckHostDesktop) if !worker_requested => return check_desktop(),
        Ok(ParseResult::CheckHostDesktop) => {
            eprintln!("worker handoff rejected: host desktop check is not a worker mode");
            return std::process::ExitCode::from(2);
        }
        Ok(ParseResult::PrepareTap(path)) if !worker_requested => {
            return tap_platform::prepare(&path);
        }
        Ok(ParseResult::ServeTap(tap)) if !worker_requested => return tap_platform::serve(tap),
        Ok(ParseResult::PrepareTap(_) | ParseResult::ServeTap(_)) => {
            eprintln!(
                "worker handoff rejected: isolated Shift tap requires explicit main-process opt-in"
            );
            return std::process::ExitCode::from(2);
        }
        Ok(ParseResult::Run(args)) => args,
        Err(error) => {
            eprintln!("{error}\n\n{}", cli::HELP);
            return std::process::ExitCode::from(2);
        }
    };
    if *desktop_pipe::MANAGED && !worker_requested && !supervisor::launcher_connected() {
        return std::process::ExitCode::from(2);
    }
    #[cfg(windows)]
    if args.mode() == cli::Mode::ServeControl
        && !*desktop_pipe::MANAGED
        && let Err(error) = control_stop::install()
    {
        eprintln!("cannot guard control-mode console interrupts: {error}");
        return std::process::ExitCode::FAILURE;
    }
    if worker_requested {
        if let Err(error) = supervisor::check_worker_handoff(args.mode()) {
            eprintln!("worker handoff rejected: {error}");
            return std::process::ExitCode::from(2);
        }
        let (report, fixture) = worker(&args);
        let mut stdout = std::io::stdout().lock();
        return match supervisor::write_worker_report(&report, fixture.as_deref(), &mut stdout) {
            Ok(code) => std::process::ExitCode::from(code),
            Err(error) => {
                eprintln!("worker report failed: {error}");
                std::process::ExitCode::FAILURE
            }
        };
    }
    let report = supervise(&args);
    if args.json {
        println!(
            "{}",
            serde_json::to_string(&report).expect("serialize report")
        );
    } else {
        println!(
            "Union Windows capability report ({} / {})",
            report.os, report.process_arch
        );
        for (name, stage) in [
            ("architecture", &report.architecture),
            ("runtime", &report.runtime),
            ("inventory", &report.inventory),
            ("capture", &report.capture),
            ("encoding", &report.encoding),
            ("shutdown", &report.shutdown),
        ] {
            println!("{name}: {:?}: {}", stage.status, stage.detail);
        }
        println!(
            "hardware MFTs: {}; copied frames: {}; encoded samples: {}",
            report.hardware_mfts.len(),
            report.capture_frames_copied,
            report.encoded_samples
        );
        println!("Use --json for all attributes and evidence fields.");
    }
    std::process::ExitCode::from(report.exit_code())
}

mod tap_platform {
    use crate::cli::TapArgs;
    use std::{path::Path, process::ExitCode};

    #[cfg(all(windows, target_arch = "aarch64"))]
    pub(super) fn prepare(path: &Path) -> ExitCode {
        match union_net::view_only::provision_shift_tap_identity(union_net::Role::Host, path) {
            Ok(pin) => {
                println!("shift_tap_host_public_sha256={pin}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("shift tap provisioning: {error}");
                ExitCode::FAILURE
            }
        }
    }

    #[cfg(all(windows, target_arch = "aarch64"))]
    pub(super) fn serve(tap: TapArgs) -> ExitCode {
        use union_net::{Role, ShiftTapIdentityStore, ShiftTapListener, view_only::load_peer};
        let run = || -> Result<bool, Box<dyn std::error::Error>> {
            let mac = load_peer(Role::Client, &tap.cert, tap.pin)?;
            let local = ShiftTapIdentityStore::load(Role::Host)?;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(async {
                let listener = ShiftTapListener::bind(tap.pair, &local, &mac)?;
                Ok(crate::host_window::native::run_shift_tap(listener).await)
            })
        };
        match run() {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) => ExitCode::FAILURE,
            Err(error) => {
                eprintln!("shift tap startup: {error}");
                ExitCode::FAILURE
            }
        }
    }

    #[cfg(not(all(windows, target_arch = "aarch64")))]
    pub(super) fn prepare(_: &Path) -> ExitCode {
        eprintln!("isolated Shift tap requires native Windows ARM64");
        ExitCode::from(2)
    }

    #[cfg(not(all(windows, target_arch = "aarch64")))]
    pub(super) fn serve(_: TapArgs) -> ExitCode {
        prepare(Path::new(""))
    }
}

#[cfg(windows)]
fn pair_export(path: &std::path::Path) -> std::process::ExitCode {
    match union_net::view_only::export_local_identity(union_net::Role::Host, path) {
        Ok(fingerprint) => {
            println!("{fingerprint}");
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("host public certificate export failed: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(windows))]
fn pair_export(_: &std::path::Path) -> std::process::ExitCode {
    eprintln!("host public certificate export requires Windows; no identity accessed");
    std::process::ExitCode::from(2)
}

fn run(args: &Args) -> (Report, Option<Vec<u8>>) {
    let start = std::time::Instant::now();
    let mut report = Report::new(args);
    #[cfg(windows)]
    let fixture = windows_probe::run(&args.invocation, &mut report);
    #[cfg(not(windows))]
    let fixture = {
        report.architecture = Stage::unsupported(
            "Windows ARM64 host required; no COM, Media Foundation or desktop capture invoked on this platform",
        );
        None
    };
    report.elapsed_ms = start.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    (report, fixture)
}

#[cfg(test)]
mod dispatch_tests {
    use super::*;
    use std::{cell::Cell, process::ExitCode};

    #[test]
    fn video_capabilities_requires_exact_non_worker_json_invocation() {
        let count = Cell::new(0);
        let call = |args: &[&str]| {
            run_cli_with_checks(
                args.iter().map(|value| (*value).to_owned()),
                |_| panic!("supervisor must not start"),
                |_| panic!("worker must not start"),
                || panic!("lock check must not start"),
                || panic!("desktop check must not start"),
                || {
                    count.set(count.get() + 1);
                    ExitCode::from(9)
                },
            )
        };
        let flag = "--video-capabilities";
        assert_eq!(call(&[flag, "--json"]), ExitCode::from(9));
        for args in [
            &[flag][..],
            &["--json", flag],
            &[flag, "--json", "--json"],
            &[flag, flag, "--json"],
            &[supervisor::WORKER_FLAG, flag, "--json"],
            &[flag, "--json", supervisor::WORKER_FLAG],
            &["--probe", flag, "--json"],
            &[flag, "--json", "--help"],
            &["--pair-export", flag],
            &["--check-host-desktop", flag],
        ] {
            assert_eq!(call(args), ExitCode::from(2), "{args:?}");
        }
        assert_eq!(count.get(), 1);
    }

    #[test]
    fn desktop_dispatch_uses_only_the_explicit_single_argument_path() {
        let count = Cell::new(0);
        let call = |args: &[&str]| {
            run_cli_with_checks(
                args.iter().map(|value| (*value).to_owned()),
                |_| panic!("supervisor must not start"),
                |_| panic!("worker must not start"),
                || panic!("lock check must not start"),
                || {
                    count.set(count.get() + 1);
                    ExitCode::from(9)
                },
                || panic!("video check must not start"),
            )
        };
        assert_eq!(call(&["--check-host-desktop"]), ExitCode::from(9));
        for args in [
            &[supervisor::WORKER_FLAG, "--check-host-desktop"][..],
            &["--check-host-desktop", supervisor::WORKER_FLAG],
            &["--check-host-desktop", "--help"],
            &["--check-host-desktop", "--check-host-lock"],
        ] {
            assert_eq!(call(args), ExitCode::from(2), "{args:?}");
        }
        assert_eq!(count.get(), 1);
    }

    #[test]
    fn dispatches_only_the_explicit_host_lock_check_once_without_worker() {
        let count = Cell::new(0);
        let call = |args: &[&str]| {
            run_cli_with_checks(
                args.iter().map(|value| (*value).to_owned()),
                |_| panic!("supervisor must not start"),
                |_| panic!("worker must not start"),
                || {
                    count.set(count.get() + 1);
                    ExitCode::from(9)
                },
                || panic!("desktop check must not start"),
                || panic!("video check must not start"),
            )
        };
        assert_eq!(call(&["--check-host-lock"]), ExitCode::from(9));
        for args in [
            &[][..],
            &["--check-host-lock", "--json"],
            &["--check-host-lock", "--check-host-lock"],
            &[supervisor::WORKER_FLAG, "--check-host-lock"],
            &["--check-host-lock", supervisor::WORKER_FLAG],
            &[supervisor::WORKER_FLAG, "--help"],
        ] {
            assert_eq!(call(args), ExitCode::from(2), "{args:?}");
        }
        assert_eq!(call(&["--help"]), ExitCode::SUCCESS);
        assert_eq!(count.get(), 1);
    }
}
