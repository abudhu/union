#[cfg(any(test, all(windows, target_arch = "aarch64")))]
#[path = "desktop/controller.rs"]
mod controller;

#[cfg(all(windows, target_arch = "aarch64"))]
#[path = "../ordinary.rs"]
mod ordinary;
#[cfg(all(windows, target_arch = "aarch64"))]
#[path = "desktop/panel.rs"]
mod panel;
#[cfg(any(test, all(windows, target_arch = "aarch64")))]
#[path = "desktop/session.rs"]
mod session;
#[cfg(any(test, all(windows, target_arch = "aarch64")))]
#[path = "desktop/store.rs"]
mod store;
#[cfg(any(test, all(windows, target_arch = "aarch64")))]
#[path = "../desktop_wire.rs"]
pub mod wire;

#[cfg(all(windows, target_arch = "aarch64"))]
fn main() -> std::process::ExitCode {
    if std::env::args_os().len() != 1 {
        return std::process::ExitCode::from(2);
    }
    controller::run()
}

#[cfg(not(all(windows, target_arch = "aarch64")))]
fn main() -> std::process::ExitCode {
    std::process::ExitCode::from(2)
}
