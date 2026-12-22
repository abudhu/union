use std::{fmt, str::FromStr, sync::Arc};

use rcgen::{
    CertificateParams, DnType, ExtendedKeyUsagePurpose, KeyPair, KeyUsagePurpose,
    PKCS_ECDSA_P256_SHA256,
};
use rustls::{
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
    server::ParsedCertificate,
    sign::CertifiedKey,
};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use x509_parser::{extensions::GeneralName, parse_x509_certificate};
use zeroize::Zeroizing;

const PEER_MAGIC: &[u8] = b"UNION-PEER\x01";
const PEER_HEADER_LEN: usize = PEER_MAGIC.len() + 2;
pub(crate) const MAX_CERT_DER_LEN: usize = 2048;
/// Maximum serialized size of a `.union-peer` file, including its header.
pub const MAX_PEER_FILE_LEN: usize = PEER_HEADER_LEN + MAX_CERT_DER_LEN;

/// The two TLS roles. Their DNS names are logical TLS names, not network addresses.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role {
    Host,
    Client,
}

impl Role {
    pub const fn dns_name(self) -> &'static str {
        match self {
            Self::Host => "union-host.invalid",
            Self::Client => "union-client.invalid",
        }
    }
}

#[derive(Debug, thiserror::Error, Eq, PartialEq)]
pub enum IdentityError {
    #[error("invalid or oversized .union-peer representation")]
    InvalidPeerFile,
    #[error("invalid or oversized end-entity certificate")]
    InvalidCertificate,
    #[error("certificate DNS name or usage does not match the intended role")]
    WrongRole,
    #[error("fingerprint must be exactly 64 hexadecimal digits")]
    InvalidFingerprint,
    #[error("confirmed fingerprint differs from the imported certificate")]
    FingerprintMismatch,
    #[error("could not generate a local identity")]
    GenerationFailed,
    #[error("invalid private identity or key does not match the certificate")]
    InvalidKey,
}

/// SHA-256 of exact certificate DER. Display as 64 unseparated lowercase hex digits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Fingerprint([u8; 32]);

impl Fingerprint {
    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(out, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl FromStr for Fingerprint {
    type Err = IdentityError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.len() != 64 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(IdentityError::InvalidFingerprint);
        }
        let mut digest = [0; 32];
        for (i, byte) in digest.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16)
                .map_err(|_| IdentityError::InvalidFingerprint)?;
        }
        Ok(Self(digest))
    }
}

/// A public certificate candidate; parsing it does not enroll or authenticate it.
#[derive(Debug)]
pub struct PeerCertificate {
    role: Role,
    der: CertificateDer<'static>,
}

impl PeerCertificate {
    /// Parse the bounded `.union-peer` format: magic/version, u16 big-endian length, exact DER.
    /// This checks the certificate's structure and role; TLS checks validity and signatures.
    pub fn import(role: Role, bytes: &[u8]) -> Result<Self, IdentityError> {
        if bytes.len() > MAX_PEER_FILE_LEN {
            return Err(IdentityError::InvalidPeerFile);
        }
        let payload = bytes
            .strip_prefix(PEER_MAGIC)
            .ok_or(IdentityError::InvalidPeerFile)?;
        let (size, der) = payload
            .split_first_chunk::<2>()
            .ok_or(IdentityError::InvalidPeerFile)?;
        if usize::from(u16::from_be_bytes(*size)) != der.len() {
            return Err(IdentityError::InvalidPeerFile);
        }
        Self::from_der(role, der)
    }

    pub fn from_der(role: Role, der: &[u8]) -> Result<Self, IdentityError> {
        validate_certificate(role, der)?;
        Ok(Self {
            role,
            der: der.to_vec().into(),
        })
    }

    pub fn export(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(PEER_HEADER_LEN + self.der.len());
        bytes.extend_from_slice(PEER_MAGIC);
        bytes.extend_from_slice(&(self.der.len() as u16).to_be_bytes());
        bytes.extend_from_slice(&self.der);
        bytes
    }

    pub fn role(&self) -> Role {
        self.role
    }

    pub fn der(&self) -> &[u8] {
        self.der.as_ref()
    }

    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint(Sha256::digest(&self.der).into())
    }

    /// Enroll only after checking trust out of band. `confirmed` must be the fingerprint
    /// independently displayed by the intended peer, not a value copied from this candidate.
    pub fn confirm(self, confirmed: Fingerprint) -> Result<EnrolledPeer, IdentityError> {
        if self.fingerprint() != confirmed {
            return Err(IdentityError::FingerprintMismatch);
        }
        Ok(EnrolledPeer(self))
    }
}

/// One explicitly confirmed pin. There is no implicit update or first-use trust.
#[derive(Debug)]
pub struct EnrolledPeer(PeerCertificate);

impl EnrolledPeer {
    pub fn certificate(&self) -> &PeerCertificate {
        &self.0
    }

    pub(crate) fn leaf(&self) -> &CertificateDer<'static> {
        &self.0.der
    }
}

/// Local identity. The private key is not exposed or formatted for debugging.
pub struct Identity {
    public: PeerCertificate,
    certified: Arc<CertifiedKey>,
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    pub(super) pkcs8: Zeroizing<Vec<u8>>,
}

impl Identity {
    /// Generate a distinct P-256 key and role-specific self-signed leaf in memory.
    /// This never queries or writes the operating system's credential store.
    pub fn generate(role: Role) -> Result<Self, IdentityError> {
        let mut params = CertificateParams::new(vec![role.dns_name().to_owned()])
            .map_err(|_| IdentityError::GenerationFailed)?;
        params
            .distinguished_name
            .push(DnType::CommonName, role.dns_name());
        let now = OffsetDateTime::now_utc();
        params.not_before = now - Duration::minutes(5);
        params.not_after = now + Duration::days(365);
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![match role {
            Role::Host => ExtendedKeyUsagePurpose::ServerAuth,
            Role::Client => ExtendedKeyUsagePurpose::ClientAuth,
        }];
        let key = Zeroizing::new(
            KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
                .map_err(|_| IdentityError::GenerationFailed)?,
        );
        let cert = params
            .self_signed(&*key)
            .map_err(|_| IdentityError::GenerationFailed)?;
        Self::from_parts(role, cert.der(), key.serialized_der())
    }

    pub fn public_peer(&self) -> &PeerCertificate {
        &self.public
    }

    pub(super) fn from_parts(role: Role, der: &[u8], pkcs8: &[u8]) -> Result<Self, IdentityError> {
        let public = PeerCertificate::from_der(role, der)?;
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8));
        let signing_key = rustls::crypto::ring::sign::any_ecdsa_type(&key)
            .map_err(|_| IdentityError::InvalidKey)?;
        let certified = CertifiedKey::new(vec![public.der.clone()], signing_key);
        certified
            .keys_match()
            .map_err(|_| IdentityError::InvalidKey)?;
        Ok(Self {
            public,
            certified: Arc::new(certified),
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            pkcs8: Zeroizing::new(pkcs8.to_vec()),
        })
    }

    pub(crate) fn certified(&self) -> Arc<CertifiedKey> {
        Arc::clone(&self.certified)
    }
}

fn validate_certificate(role: Role, der: &[u8]) -> Result<(), IdentityError> {
    if der.is_empty() || der.len() > MAX_CERT_DER_LEN {
        return Err(IdentityError::InvalidCertificate);
    }
    let (tail, cert) =
        parse_x509_certificate(der).map_err(|_| IdentityError::InvalidCertificate)?;
    if !tail.is_empty()
        || cert.issuer() != cert.subject()
        || cert.validity().not_before > cert.validity().not_after
    {
        return Err(IdentityError::InvalidCertificate);
    }
    cert.extensions_map()
        .map_err(|_| IdentityError::InvalidCertificate)?;
    if cert
        .extensions()
        .iter()
        .any(|e| e.parsed_extension().error().is_some())
        || cert
            .basic_constraints()
            .map_err(|_| IdentityError::InvalidCertificate)?
            .is_some_and(|ext| ext.value.ca)
    {
        return Err(IdentityError::InvalidCertificate);
    }
    let borrowed = CertificateDer::from(der);
    ParsedCertificate::try_from(&borrowed).map_err(|_| IdentityError::InvalidCertificate)?;
    let san = cert
        .subject_alternative_name()
        .map_err(|_| IdentityError::InvalidCertificate)?
        .ok_or(IdentityError::WrongRole)?;
    let usage = cert
        .key_usage()
        .map_err(|_| IdentityError::InvalidCertificate)?
        .ok_or(IdentityError::WrongRole)?;
    let eku = cert
        .extended_key_usage()
        .map_err(|_| IdentityError::InvalidCertificate)?
        .ok_or(IdentityError::WrongRole)?
        .value;
    let role_usage = match role {
        Role::Host => eku.server_auth && !eku.client_auth,
        Role::Client => eku.client_auth && !eku.server_auth,
    };
    if !matches!(san.value.general_names.as_slice(), [GeneralName::DNSName(name)] if *name == role.dns_name())
        || !usage.value.digital_signature()
        || usage.value.key_cert_sign()
        || usage.value.crl_sign()
        || !role_usage
        || eku.any
    {
        return Err(IdentityError::WrongRole);
    }
    Ok(())
}
