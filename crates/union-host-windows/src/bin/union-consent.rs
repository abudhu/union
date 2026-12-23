//! Optional LocalSystem component: show the ordinary host the genuine UAC
//! prompt and deliver the operator's own answer. It has no network, clipboard,
//! files, settings or stored decisions, and it never answers by itself.
//! The service only waits for the installed host and starts one helper per
//! connection. The helper lives on the Winlogon desktop until the host leaves.
#[cfg(all(windows, target_arch = "aarch64"))]
#[path = "consent/helper.rs"]
mod helper;
#[cfg(all(windows, target_arch = "aarch64"))]
#[path = "consent/service.rs"]
mod service;

#[cfg(all(windows, target_arch = "aarch64"))]
fn main() -> std::process::ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let done = match args.as_slice() {
        [] => service::run(),
        [mode, service, pipe] if mode == helper::MODE => {
            match (service.parse(), pipe.parse::<usize>()) {
                (Ok(service), Ok(pipe)) => helper::run(service, pipe),
                _ => return std::process::ExitCode::from(2),
            }
        }
        _ => return std::process::ExitCode::from(2),
    };
    match done {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(_) => std::process::ExitCode::FAILURE,
    }
}

#[cfg(not(all(windows, target_arch = "aarch64")))]
fn main() -> std::process::ExitCode {
    std::process::ExitCode::from(2)
}
