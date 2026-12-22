//! Optional paired file-transfer extension. The engine consumes only locally
//! selected sources and an explicitly authorized destination; clipboard and
//! drag adapters own how those objects are obtained and presented.
mod codec;
pub mod drag;
mod lane;
pub mod operator;
mod transfer;
pub mod tree;

pub(crate) use lane::Purpose;
pub use lane::{FileLane, FilePermit};
pub use transfer::{
    Destination, FileEngine, Offer, Phase, ReadSource, Snapshot, Source, WriteDestination,
};
pub use union_core::transfer::{Entry, Kind, Limits, Manifest, ManifestError};

#[derive(Debug, thiserror::Error)]
pub enum FileError {
    #[error("file sharing is unavailable on this connection")]
    Unavailable,
    #[error("invalid file sharing record")]
    Protocol,
    #[error("file transfer timed out")]
    Timeout,
    #[error("file contents changed or failed integrity checks")]
    Integrity,
    #[error("local file operation failed")]
    Storage(#[from] std::io::Error),
    #[error(transparent)]
    Manifest(#[from] ManifestError),
}
