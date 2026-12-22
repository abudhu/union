//! Native macOS H.264/HEVC streaming and the standalone H.264 Annex B probe.
pub mod callback;
#[cfg(target_os = "macos")]
mod clipboard;
#[cfg(target_os = "macos")]
mod files;
pub mod h264;
#[cfg(target_os = "macos")]
mod image_pasteboard;
#[cfg(target_os = "macos")]
pub mod interaction;
#[cfg(target_os = "macos")]
#[doc(hidden)]
/// Native implementation and the CLI's fixture entry point. The raw
/// frame runner must stay private so callers cannot bypass preflight.
///
/// ```compile_fail
/// use union_client_macos::native::run as unchecked_native_probe;
/// ```
pub mod native;
#[cfg(any(target_os = "macos", test))]
mod physical_key;
#[cfg(target_os = "macos")]
pub mod presentation;
#[cfg(target_os = "macos")]
pub mod stream;
#[cfg(any(target_os = "macos", test))]
pub mod view_timing;
