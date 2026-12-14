//! Explicit certificate enrollment and mutually authenticated loopback QUIC.
//!
//! The raw server configuration is not part of the public API:
//! ```compile_fail
//! use union_net::server_config as _;
//! ```
#![forbid(unsafe_code)]

mod identity;
#[cfg(any(target_os = "macos", target_os = "windows"))]
mod native_store;
mod tls;

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub use native_store::{NativeIdentityStore, NativeStoreError};

pub use identity::{
    EnrolledPeer, Fingerprint, Identity, IdentityError, MAX_PEER_FILE_LEN, PeerCertificate, Role,
};
pub use tls::{ListenerBindError, PairedListener, TlsConfigError, UNION_ALPN, client_config};
