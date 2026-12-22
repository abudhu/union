#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(all(windows, target_arch = "aarch64"))]
#[path = "../ordinary.rs"]
mod ordinary;
#[cfg(all(windows, target_arch = "aarch64"))]
#[path = "desktop/panel.rs"]
mod panel;
#[cfg(any(test, all(windows, target_arch = "aarch64")))]
#[path = "desktop/session.rs"]
mod session;
#[cfg(all(windows, target_arch = "aarch64"))]
#[path = "desktop/window.rs"]
mod window;
#[cfg(any(test, all(windows, target_arch = "aarch64")))]
#[path = "../desktop_wire.rs"]
pub mod wire;

#[cfg(all(windows, target_arch = "aarch64"))]
fn main() -> std::process::ExitCode {
    if std::env::args_os().len() != 1 {
        return std::process::ExitCode::from(2);
    }
    window::run()
}

#[cfg(not(all(windows, target_arch = "aarch64")))]
fn main() -> std::process::ExitCode {
    std::process::ExitCode::from(2)
}
