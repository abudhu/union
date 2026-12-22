//! One-shot Windows ARM64 lab. No peer, listener, arbitrary payload or target.
//! A tagged record is not delivery: require an exact owned-window receipt.
use std::process::ExitCode;

#[cfg(all(windows, target_arch = "aarch64"))]
#[path = "owned_input/native.rs"]
mod native;
#[cfg(any(test, all(windows, target_arch = "aarch64")))]
#[path = "owned_input/trial.rs"]
mod trial;
#[cfg(all(windows, target_arch = "aarch64"))]
#[path = "../src/host_lifecycle/windows_desktop.rs"]
mod windows_desktop;

#[cfg(all(windows, target_arch = "aarch64"))]
fn main() -> ExitCode {
    if std::env::args_os().skip(1).ne(["--isolated-owned-input"]) {
        return ExitCode::from(2);
    }
    native::run()
}

#[cfg(not(all(windows, target_arch = "aarch64")))]
fn main() -> ExitCode {
    ExitCode::from(2)
}
