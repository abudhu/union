//! Explicit certificate enrollment and mutually authenticated QUIC. Session
//! transport defaults to loopback; LAN viewing and control require separate opt-ins.
//!
//! Admitted [`SessionListener`] and [`ClientConnection`] sessions expose data
//! through [`DataStreams`]. Bulk lanes carry raw frames; video lanes require
//! [`VideoWriter`] and [`VideoReader`] for payload I/O. The standalone
//! [`PairedListener`] pairing harness is not an admitted application session.
//!
//! The raw server configuration is not part of the public API:
//! ```compile_fail
//! use union_net::server_config as _;
//! ```
#![forbid(unsafe_code)]

pub mod files;
mod identity;
pub mod image;
#[cfg(any(target_os = "macos", target_os = "windows"))]
mod native_store;
mod session;
mod streams;
pub mod text;
mod tls;
mod video;
pub mod view_only;

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub use native_store::{NativeIdentityStore, NativeStoreError, ShiftTapIdentityStore};

pub use identity::{
    EnrolledPeer, Fingerprint, Identity, IdentityError, MAX_PEER_FILE_LEN, PeerCertificate, Role,
};
pub use session::{
    ClientConnection, ClientShiftLease, FocusLeaveOutcome, HostConnection, HostControl,
    HostObservation, HostRunOutcome, HostStatus, InputLab, InputObserver, InputSnapshot,
    InteractiveInput, KeyCleanupError, KeyDownAccounting, KeyDownEffect, KeyReleaseAttempt,
    KeyReleaseAttestor, KeyReleaseConfirmError, KeyReleaseDelivery, KeyTrialEnd, KeyTrialReceipt,
    KeyTrialRun, KeyUpAttempt, LogicalDesktop, PendingKeyRelease, Reject, SessionConfig,
    SessionFailure, SessionListener, ShiftTapClientAcquire, ShiftTapHost, ShiftTapHostAcquire,
    ShiftTapListener, ShiftTapPair, ShiftTapTeardown,
};
pub use session::{ClipboardLink, PasteCheck, TextError, TextFrame};
pub use streams::audio::{PlaybackReader, PlaybackWriter};
pub use streams::{
    DATA_PREAMBLE_LEN, DataFrame, DataKind, DataReader, DataStreams, DataWriter, MAX_DATA_BODY,
    PresentationAuthority, STREAM_RECEIVE_WINDOW, StreamFailure,
};
pub use tls::{
    InteractiveExtensions, ListenerBindError, PairedListener, TlsConfigError, UNION_ALPN,
    client_config,
};
pub use union_core::wire::InputReceipt;
pub use video::{
    ReceivedVideo, VideoAuProgress, VideoClock, VideoFailure, VideoReader, VideoWriteAgeEdge,
    VideoWriter,
};
