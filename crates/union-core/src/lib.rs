//! Portable protocol and safety decisions. No operating-system or network I/O.
#![forbid(unsafe_code)]

pub mod audio;
pub mod availability;
pub mod cadence;
pub mod clipboard;
pub mod clipboard_image;
pub mod codec_bench;
pub mod drag;
pub mod focus;
pub mod geometry;
pub mod hevc;
pub mod lease;
pub mod session;
pub mod transfer;
pub mod video;
pub mod wire;

pub const PROTOCOL_VERSION: u16 = 1;

#[cfg(test)]
mod tests {
    #[test]
    fn protocol_version_is_one() {
        assert_eq!(super::PROTOCOL_VERSION, 1);
    }
}
