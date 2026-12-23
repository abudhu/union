//! Optional LocalSystem component: show the ordinary host the genuine UAC
//! prompt, deliver the operator's own answer and, only when the operator turns
//! it on, insert input while an elevated window has focus. It has no network,
//! clipboard, files, settings or stored decisions, and never acts by itself.
//! The service only waits for the installed host and starts one helper per
//! connection. A helper lives on its one desktop until the host leaves.
#[cfg(all(windows, target_arch = "aarch64"))]
#[path = "consent/helper.rs"]
mod helper;
#[cfg(all(windows, target_arch = "aarch64"))]
#[path = "consent/input.rs"]
mod input;
#[cfg(all(windows, target_arch = "aarch64"))]
#[path = "consent/service.rs"]
mod service;

#[cfg(all(windows, target_arch = "aarch64"))]
fn main() -> std::process::ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let done = match args.as_slice() {
        [] => service::run(),
        [desktop, service, pipe] => {
            match (desktop.as_str(), service.parse(), pipe.parse::<usize>()) {
                (helper::DESKTOP, Ok(service), Ok(pipe)) => helper::run(service, pipe),
                (input::DESKTOP, Ok(service), Ok(pipe)) => input::run(service, pipe),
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
