//! Explicit public certificate files for a view-only pair. No network or credential
//! store operation is performed by import.

use std::{
    fs::{self, Metadata, OpenOptions},
    io::{self, Read},
    path::Path,
};

use crate::{EnrolledPeer, Fingerprint, IdentityError, MAX_PEER_FILE_LEN, PeerCertificate, Role};
#[cfg(any(target_os = "macos", target_os = "windows"))]
use crate::{NativeIdentityStore, NativeStoreError, ShiftTapIdentityStore};
#[cfg(any(test, target_os = "macos", target_os = "windows"))]
use {crate::Identity, std::io::Write};

#[derive(Debug, thiserror::Error)]
pub enum PairingFileError {
    #[error("peer file I/O: {0}")]
    Io(#[from] io::Error),
    #[error("peer file must be a regular file, not a symlink or special file")]
    NotRegularFile,
    #[error(transparent)]
    Identity(#[from] IdentityError),
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[error(transparent)]
    Store(#[from] NativeStoreError),
}

/// Import exactly one B1 public certificate and check the full SHA-256 `fingerprint`
/// confirmed independently from the intended peer. Use a user-controlled local path.
pub fn load_peer(
    role: Role,
    path: &Path,
    fingerprint: Fingerprint,
) -> Result<EnrolledPeer, PairingFileError> {
    check_peer_metadata(&fs::symlink_metadata(path)?)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Darwin fcntl.h: O_NOFOLLOW | O_NONBLOCK. A racing leaf replacement
        // must not follow a symlink or block opening a FIFO before fstat.
        options.custom_flags(0x100 | 0x4);
    }
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "x86_64")
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Linux O_NOFOLLOW differs between these architectures; O_NONBLOCK is shared.
        let no_follow = if cfg!(target_arch = "aarch64") {
            0x8000
        } else {
            0x20000
        };
        options.custom_flags(no_follow | 0x800);
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Win32 FILE_FLAG_OPEN_REPARSE_POINT: inspect rather than follow a racing leaf.
        options.custom_flags(0x0020_0000);
    }
    let file = options.open(path)?;
    check_peer_metadata(&file.metadata()?)?;
    let bytes = read_peer_bytes(file)?;
    Ok(PeerCertificate::import(role, &bytes)?.confirm(fingerprint)?)
}

fn require_regular(meta: &Metadata) -> Result<(), PairingFileError> {
    if !meta.is_file() {
        return Err(PairingFileError::NotRegularFile);
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT includes tags besides symlinks.
        if meta.file_attributes() & 0x0400 != 0 {
            return Err(PairingFileError::NotRegularFile);
        }
    }
    Ok(())
}

fn check_peer_metadata(meta: &Metadata) -> Result<(), PairingFileError> {
    require_regular(meta)?;
    if meta.len() > MAX_PEER_FILE_LEN as u64 {
        return Err(IdentityError::InvalidPeerFile.into());
    }
    Ok(())
}

fn read_peer_bytes(reader: impl Read) -> Result<Vec<u8>, PairingFileError> {
    let mut bytes = Vec::new();
    // Bound the read independently of metadata, which can go stale.
    reader
        .take((MAX_PEER_FILE_LEN + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_PEER_FILE_LEN {
        return Err(IdentityError::InvalidPeerFile.into());
    }
    Ok(bytes)
}

/// Only for the explicitly invoked export command. Reuse the saved identity for
/// `role`; if the native slot is absent, create and save it before exporting.
/// The destination must be a new local file in a user-controlled directory.
/// On failure after creating it, an empty or incomplete public file may remain;
/// remove it manually before retrying. Do not initialize the same slot concurrently.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn export_local_identity(role: Role, path: &Path) -> Result<Fingerprint, PairingFileError> {
    write_export(path, || match NativeIdentityStore::load(role) {
        Ok(identity) => Ok(identity),
        Err(NativeStoreError::NotFound) => {
            let identity = Identity::generate(role)?;
            NativeIdentityStore::save(&identity)?;
            Ok(identity)
        }
        Err(err) => Err(err.into()),
    })
}

/// Explicit provisioning only: reserve a new public output and load or
/// initialize the dedicated trial role. Runtime trial entry only loads it.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn provision_shift_tap_identity(
    role: Role,
    path: &Path,
) -> Result<Fingerprint, PairingFileError> {
    write_export(path, || match ShiftTapIdentityStore::load(role) {
        Ok(identity) => Ok(identity),
        Err(NativeStoreError::NotFound) => {
            let identity = Identity::generate(role)?;
            ShiftTapIdentityStore::save(&identity)?;
            Ok(identity)
        }
        Err(error) => Err(error.into()),
    })
}

#[cfg(any(test, target_os = "macos", target_os = "windows"))]
fn write_export(
    path: &Path,
    identity: impl FnOnce() -> Result<Identity, PairingFileError>,
) -> Result<Fingerprint, PairingFileError> {
    // Reserve the destination exclusively before accessing the credential store.
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    require_regular(&file.metadata()?)?;
    let identity = identity()?;
    let peer = identity.public_peer();
    file.write_all(&peer.export())?;
    Ok(peer.fingerprint())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let base = std::env::temp_dir();
            loop {
                let path = base.join(format!(
                    "union-view-pairing-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(err) => panic!("create test directory: {err}"),
                }
            }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn public_export_is_exact_b1_bytes_and_never_opens_an_existing_path_for_write() {
        let scratch = Scratch::new();
        let path = scratch.0.join("host.union-peer");
        let identity = Identity::generate(Role::Host).unwrap();
        let public = identity.public_peer().export();
        let fingerprint = identity.public_peer().fingerprint();
        let written = write_export(&path, || Ok(identity)).unwrap();
        assert_eq!(written, fingerprint);
        assert_eq!(fs::read(&path).unwrap(), public);
        assert!(matches!(
            write_export(&path, || panic!("existing output must not access the identity")),
            Err(PairingFileError::Io(err)) if err.kind() == io::ErrorKind::AlreadyExists
        ));
        assert_eq!(fs::read(&path).unwrap(), public);
    }

    #[test]
    fn import_checks_role_and_full_fingerprint_and_bounds_the_file() {
        let scratch = Scratch::new();
        let path = scratch.0.join("host.union-peer");
        let host = Identity::generate(Role::Host).unwrap();
        let public = host.public_peer().export();
        let fingerprint = host.public_peer().fingerprint();
        fs::write(&path, &public).unwrap();
        assert_eq!(
            load_peer(Role::Host, &path, fingerprint)
                .unwrap()
                .certificate()
                .export(),
            public
        );
        assert!(matches!(
            load_peer(Role::Client, &path, fingerprint),
            Err(PairingFileError::Identity(IdentityError::WrongRole))
        ));
        let mut wrong = fingerprint.to_string();
        let digit = if wrong.pop() == Some('0') { '1' } else { '0' };
        wrong.push(digit);
        assert!(matches!(
            load_peer(Role::Host, &path, wrong.parse().unwrap()),
            Err(PairingFileError::Identity(
                IdentityError::FingerprintMismatch
            ))
        ));
        fs::write(&path, [0; MAX_PEER_FILE_LEN + 1]).unwrap();
        assert!(matches!(
            load_peer(Role::Host, &path, fingerprint),
            Err(PairingFileError::Identity(IdentityError::InvalidPeerFile))
        ));
        assert!(matches!(
            load_peer(Role::Host, &scratch.0, fingerprint),
            Err(PairingFileError::NotRegularFile)
        ));
    }

    #[test]
    fn read_is_bounded_even_if_file_metadata_was_smaller() {
        let mut input = io::Cursor::new([0; MAX_PEER_FILE_LEN + 2]);
        assert!(matches!(
            read_peer_bytes(&mut input),
            Err(PairingFileError::Identity(IdentityError::InvalidPeerFile))
        ));
        assert_eq!(input.position(), (MAX_PEER_FILE_LEN + 1) as u64);
    }

    #[cfg(unix)]
    #[test]
    fn import_does_not_follow_leaf_symlinks_or_open_a_fifo() {
        let scratch = Scratch::new();
        let path = scratch.0.join("source.union-peer");
        let symlink = scratch.0.join("alias.union-peer");
        let fifo = scratch.0.join("pipe");
        let host = Identity::generate(Role::Host).unwrap();
        let fingerprint = host.public_peer().fingerprint();
        fs::write(&path, host.public_peer().export()).unwrap();
        std::os::unix::fs::symlink(&path, &symlink).unwrap();
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        for path in [&symlink, &fifo] {
            assert!(matches!(
                load_peer(Role::Host, path, fingerprint),
                Err(PairingFileError::NotRegularFile)
            ));
        }
        assert!(matches!(
            write_export(&symlink, || panic!("cannot replace a symlink")),
            Err(PairingFileError::Io(err)) if err.kind() == io::ErrorKind::AlreadyExists
        ));
    }
}
