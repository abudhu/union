mod cli;
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
// Native codec paths also have portable tests.
mod codec;
mod fixture;
#[cfg(any(windows, test))]
mod fixture_card;
mod report;
mod supervisor;
#[cfg(windows)]
mod windows_probe;

use cli::{Args, ParseResult};
use report::Report;
#[cfg(not(windows))]
use report::Stage;

fn main() -> std::process::ExitCode {
    run_cli(std::env::args().skip(1), supervisor::run, run)
}

fn run_cli(
    arguments: impl Iterator<Item = String>,
    supervise: impl FnOnce(&Args) -> Report,
    worker: impl FnOnce(&Args) -> (Report, Option<Vec<u8>>),
) -> std::process::ExitCode {
    let mut arguments = arguments.peekable();
    let worker_requested = arguments
        .next_if(|arg| arg == supervisor::WORKER_FLAG)
        .is_some();
    let args = match Args::parse(arguments) {
        Ok(ParseResult::Help) if !worker_requested => {
            println!("{}", cli::HELP);
            return std::process::ExitCode::SUCCESS;
        }
        Ok(ParseResult::Help) => {
            eprintln!("worker handoff rejected: {}", cli::EXPLICIT_MODE);
            return std::process::ExitCode::from(2);
        }
        Ok(ParseResult::Run(args)) => args,
        Err(error) => {
            eprintln!("{error}\n\n{}", cli::HELP);
            return std::process::ExitCode::from(2);
        }
    };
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
