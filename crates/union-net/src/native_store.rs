//! Explicit opt-in storage in the user session's native credential store.

use keyring::Entry;
use zeroize::Zeroizing;

use crate::{Identity, IdentityError, Role, identity::MAX_CERT_DER_LEN};

const SERVICE: &str = "org.union-remote-desktop.identity.v1";
const SHIFT_TAP_SERVICE: &str = "org.union-remote-desktop.shift-tap.identity.v1";
const MAGIC: &[u8] = b"UNION-ID\x01";
const MAX_KEY_DER_LEN: usize = 384;
// Includes both certificates and PKCS#8 keys without exceeding the Windows generic
// credential blob limit (2560 bytes). This is separate from the public peer format.
const MAX_RECORD_LEN: usize = MAGIC.len() + 4 + MAX_CERT_DER_LEN + MAX_KEY_DER_LEN;

#[derive(Debug, thiserror::Error)]
pub enum NativeStoreError {
    #[error("no saved identity for this role")]
    NotFound,
    #[error("the native credential store could not complete the operation")]
    Backend,
    #[error("invalid saved identity record")]
    InvalidRecord,
    #[error("invalid saved identity: {0}")]
    Identity(#[from] IdentityError),
}

/// The two role slots in Union's native credential namespace. No default or mock
/// keyring builder is consulted. No operations are performed on construction.
pub struct NativeIdentityStore;

impl NativeIdentityStore {
    /// Read and validate an identity. Absent, inaccessible and invalid records are
    /// errors; loading never generates an identity or writes the store.
    pub fn load(role: Role) -> Result<Identity, NativeStoreError> {
        let entry = native_entry(SERVICE, role)?;
        let bytes = Zeroizing::new(entry.get_secret().map_err(store_error)?);
        decode(role, &bytes)
    }

    /// Explicitly save (or replace) the identity of this role. Call only when
    /// the user has chosen to create or rotate an identity, not after a load error.
    /// `keyring` 3.6.3 uses Windows `CRED_PERSIST_ENTERPRISE`; roaming depends on
    /// the Windows account and policy. Do not treat this as machine-bound storage.
    pub fn save(identity: &Identity) -> Result<(), NativeStoreError> {
        let record = encode(identity)?;
        native_entry(SERVICE, identity.public_peer().role())?
            .set_secret(&record)
            .map_err(store_error)
    }
}

/// Separate trial-only role slots. No fallback to ordinary pairing.
pub struct ShiftTapIdentityStore;

impl ShiftTapIdentityStore {
    pub fn load(role: Role) -> Result<Identity, NativeStoreError> {
        let entry = native_entry(SHIFT_TAP_SERVICE, role)?;
        let bytes = Zeroizing::new(entry.get_secret().map_err(store_error)?);
        decode(role, &bytes)
    }

    pub(super) fn save(identity: &Identity) -> Result<(), NativeStoreError> {
        let record = encode(identity)?;
        native_entry(SHIFT_TAP_SERVICE, identity.public_peer().role())?
            .set_secret(&record)
            .map_err(store_error)
    }
}

fn native_entry(service: &str, role: Role) -> Result<Entry, NativeStoreError> {
    let account = match role {
        Role::Host => "host",
        Role::Client => "client",
    };
    #[cfg(target_os = "macos")]
    let credential = keyring::macos::MacCredential::new_with_target(None, service, account);
    #[cfg(target_os = "windows")]
    let credential = keyring::windows::WinCredential::new_with_target(None, service, account);
    Ok(Entry::new_with_credential(Box::new(
        credential.map_err(store_error)?,
    )))
}

fn store_error(error: keyring::Error) -> NativeStoreError {
    match error {
        keyring::Error::NoEntry => NativeStoreError::NotFound,
        // Never propagate backend error payloads, which can include secret bytes.
        _ => NativeStoreError::Backend,
    }
}

fn encode(identity: &Identity) -> Result<Zeroizing<Vec<u8>>, NativeStoreError> {
    let cert = identity.public_peer().der();
    let key = identity.pkcs8.as_slice();
    if !(1..=MAX_CERT_DER_LEN).contains(&cert.len()) || !(1..=MAX_KEY_DER_LEN).contains(&key.len())
    {
        return Err(NativeStoreError::InvalidRecord);
    }
    let mut record = Zeroizing::new(Vec::with_capacity(MAGIC.len() + 4 + cert.len() + key.len()));
    record.extend_from_slice(MAGIC);
    record.extend_from_slice(&(cert.len() as u16).to_be_bytes());
    record.extend_from_slice(&(key.len() as u16).to_be_bytes());
    record.extend_from_slice(cert);
    record.extend_from_slice(key);
    Ok(record)
}

fn decode(role: Role, bytes: &[u8]) -> Result<Identity, NativeStoreError> {
    if bytes.len() > MAX_RECORD_LEN {
        return Err(NativeStoreError::InvalidRecord);
    }
    let body = bytes
        .strip_prefix(MAGIC)
        .ok_or(NativeStoreError::InvalidRecord)?;
    let ([a, b, c, d], payload) = body
        .split_first_chunk::<4>()
        .ok_or(NativeStoreError::InvalidRecord)?;
    let cert_len = usize::from(u16::from_be_bytes([*a, *b]));
    let key_len = usize::from(u16::from_be_bytes([*c, *d]));
    if !(1..=MAX_CERT_DER_LEN).contains(&cert_len)
        || !(1..=MAX_KEY_DER_LEN).contains(&key_len)
        || payload.len() != cert_len + key_len
    {
        return Err(NativeStoreError::InvalidRecord);
    }
    let (cert, pkcs8) = payload.split_at(cert_len);
    Ok(Identity::from_parts(role, cert, pkcs8)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_record_is_bounded_and_matches_role_and_key() {
        let host = Identity::generate(Role::Host).unwrap();
        let other_host = Identity::generate(Role::Host).unwrap();
        let record = encode(&host).unwrap();
        let recovered = decode(Role::Host, &record).unwrap();
        assert_eq!(
            host.public_peer().fingerprint(),
            recovered.public_peer().fingerprint()
        );
        assert!(matches!(
            decode(Role::Client, &record),
            Err(NativeStoreError::Identity(IdentityError::WrongRole))
        ));
        assert!(matches!(
            decode(Role::Host, &record[..record.len() - 1]),
            Err(NativeStoreError::InvalidRecord)
        ));
        assert!(matches!(
            decode(Role::Host, &[0; MAX_RECORD_LEN + 1]),
            Err(NativeStoreError::InvalidRecord)
        ));
        assert!(matches!(
            Identity::from_parts(Role::Host, host.public_peer().der(), &other_host.pkcs8),
            Err(IdentityError::InvalidKey)
        ));
    }
}
