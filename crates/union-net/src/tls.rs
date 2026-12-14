use std::{
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::Arc,
};

use quinn::{Connection, ConnectionError, Endpoint, VarInt};

use quinn::crypto::rustls::{NoInitialCipherSuite, QuicClientConfig, QuicServerConfig};
use rustls::{
    CertificateError, DigitallySignedStruct, DistinguishedName, Error, RootCertStore,
    SignatureScheme,
    client::{
        Resumption, VerifierBuilderError, WebPkiServerVerifier,
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        verify_server_name,
    },
    crypto::{CryptoProvider, ring},
    pki_types::{CertificateDer, ServerName, UnixTime},
    server::{
        NoServerSessionStorage, ParsedCertificate, WebPkiClientVerifier,
        danger::{ClientCertVerified, ClientCertVerifier},
    },
    sign::SingleCertAndKey,
    version::TLS13,
};

use crate::{EnrolledPeer, Identity, Role};

pub const UNION_ALPN: &[u8] = b"union/1";

// B1 explicitly selects one provider. rustls deprecates ring's constructor for its
// lack of post-quantum algorithms, not for failure to provide TLS 1.3.
#[allow(deprecated, reason = "B1 explicitly requires the rustls ring provider")]
pub(crate) fn provider() -> Arc<CryptoProvider> {
    Arc::new(ring::default_provider())
}

#[derive(Debug, thiserror::Error)]
pub enum TlsConfigError {
    #[error("local identity or enrolled peer has the wrong role")]
    WrongRole,
    #[error("rustls configuration: {0}")]
    Rustls(#[from] rustls::Error),
    #[error("WebPKI configuration: {0}")]
    Verifier(#[from] VerifierBuilderError),
    #[error("Quinn TLS configuration: {0}")]
    Quinn(#[from] NoInitialCipherSuite),
}

/// Dial with the host's logical TLS name (`Role::Host.dns_name()`), not the socket address.
/// Await the outgoing handshake before opening application streams.
pub fn client_config(
    client: &Identity,
    host: &EnrolledPeer,
) -> Result<quinn::ClientConfig, TlsConfigError> {
    Ok(quinn::ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(client_tls(client, host)?)?,
    )))
}

#[derive(Debug, thiserror::Error)]
pub enum ListenerBindError {
    #[error(transparent)]
    Tls(#[from] TlsConfigError),
    #[error("could not bind QUIC loopback listener: {0}")]
    Io(#[from] io::Error),
}

/// A loopback-only QUIC listener that authenticates one enrolled client.
pub struct PairedListener {
    endpoint: Endpoint,
}

impl PairedListener {
    /// Bind to `127.0.0.1:0` using the current async runtime.
    pub fn bind_loopback(
        host: &Identity,
        client: &EnrolledPeer,
    ) -> Result<Self, ListenerBindError> {
        Self::bind(host, client, |_| {})
    }

    pub(crate) fn bind_session_loopback(
        host: &Identity,
        client: &EnrolledPeer,
    ) -> Result<Self, ListenerBindError> {
        Self::bind(host, client, |config| {
            config.transport_config(session_transport(Role::Host));
            config.max_incoming(4).migration(false);
        })
    }

    fn bind(
        host: &Identity,
        client: &EnrolledPeer,
        configure: impl FnOnce(&mut quinn::ServerConfig),
    ) -> Result<Self, ListenerBindError> {
        let crypto =
            QuicServerConfig::try_from(server_tls(host, client)?).map_err(TlsConfigError::from)?;
        let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
        configure(&mut config);
        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        let endpoint = Endpoint::server(config, addr)?;
        Ok(Self { endpoint })
    }

    /// The bound loopback address and assigned port.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }

    /// Wait for one attempt and return its handshake result.
    ///
    /// A successful connection is returned only after client authentication completes.
    /// An unsuccessful attempt returns `Some(Err(_))`; `None` means the endpoint has stopped.
    pub async fn accept(&self) -> Option<Result<Connection, ConnectionError>> {
        let incoming = self.endpoint.accept().await?;
        Some(incoming.await)
    }

    /// Stop accepting and close all connections.
    pub fn close(&self, error_code: VarInt, reason: &[u8]) {
        self.endpoint.close(error_code, reason);
    }

    /// Wait for connections to drain after closing the listener.
    pub async fn wait_idle(&self) {
        self.endpoint.wait_idle().await;
    }
}

pub(crate) const STREAM_WINDOW: u32 = 16 * 1024;

pub(crate) fn inbound_uni_limit(role: Role) -> u32 {
    if role == Role::Host { 1 } else { 2 }
}

pub(crate) fn session_transport(role: Role) -> Arc<quinn::TransportConfig> {
    let mut transport = quinn::TransportConfig::default();
    transport
        .max_concurrent_bidi_streams(u32::from(role == Role::Host).into())
        .max_concurrent_uni_streams(inbound_uni_limit(role).into())
        .stream_receive_window(STREAM_WINDOW.into())
        .receive_window(65_536u32.into())
        .send_window(65_536)
        .max_idle_timeout(Some(VarInt::from_u32(10_000).into()))
        .datagram_receive_buffer_size(None)
        .datagram_send_buffer_size(0);
    Arc::new(transport)
}

fn client_tls(
    client: &Identity,
    host: &EnrolledPeer,
) -> Result<rustls::ClientConfig, TlsConfigError> {
    check_roles(client, Role::Client, host, Role::Host)?;
    let provider = provider();
    let pinned = PinnedHost::new(host.leaf(), Arc::clone(&provider))?;
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(pinned))
        .with_client_cert_resolver(Arc::new(SingleCertAndKey::from(client.certified())));
    tls.alpn_protocols = vec![UNION_ALPN.to_vec()];
    tls.enable_early_data = false;
    tls.resumption = Resumption::disabled();
    Ok(tls)
}

fn server_tls(
    host: &Identity,
    client: &EnrolledPeer,
) -> Result<rustls::ServerConfig, TlsConfigError> {
    check_roles(host, Role::Host, client, Role::Client)?;
    let provider = provider();
    let pinned = PinnedClient::new(client.leaf(), Arc::clone(&provider))?;
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&TLS13])?
        .with_client_cert_verifier(Arc::new(pinned))
        .with_cert_resolver(Arc::new(SingleCertAndKey::from(host.certified())));
    tls.alpn_protocols = vec![UNION_ALPN.to_vec()];
    tls.send_tls13_tickets = 0;
    tls.max_tls13_tickets = 0;
    tls.session_storage = Arc::new(NoServerSessionStorage {});
    tls.max_early_data_size = 0;
    tls.send_half_rtt_data = false;
    Ok(tls)
}

fn check_roles(
    local: &Identity,
    local_role: Role,
    peer: &EnrolledPeer,
    peer_role: Role,
) -> Result<(), TlsConfigError> {
    if local.public_peer().role() == local_role && peer.certificate().role() == peer_role {
        Ok(())
    } else {
        Err(TlsConfigError::WrongRole)
    }
}

fn roots(leaf: &CertificateDer<'static>) -> Result<Arc<RootCertStore>, Error> {
    let mut roots = RootCertStore::empty();
    roots.add(leaf.clone())?;
    Ok(Arc::new(roots))
}

fn require_exact_leaf(
    expected: &CertificateDer<'_>,
    presented: &CertificateDer<'_>,
    intermediates: &[CertificateDer<'_>],
) -> Result<(), Error> {
    if expected != presented || !intermediates.is_empty() {
        return Err(CertificateError::ApplicationVerificationFailure.into());
    }
    Ok(())
}

#[derive(Debug)]
struct PinnedHost {
    leaf: CertificateDer<'static>,
    webpki: Arc<WebPkiServerVerifier>,
}

impl PinnedHost {
    fn new(
        leaf: &CertificateDer<'static>,
        provider: Arc<CryptoProvider>,
    ) -> Result<Self, TlsConfigError> {
        Ok(Self {
            leaf: leaf.clone(),
            webpki: WebPkiServerVerifier::builder_with_provider(roots(leaf)?, provider).build()?,
        })
    }
}

impl ServerCertVerifier for PinnedHost {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        require_exact_leaf(&self.leaf, end_entity, intermediates)?;
        self.webpki
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.webpki.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.webpki.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.webpki.supported_verify_schemes()
    }
}

#[derive(Debug)]
struct PinnedClient {
    leaf: CertificateDer<'static>,
    webpki: Arc<dyn ClientCertVerifier>,
}

impl PinnedClient {
    fn new(
        leaf: &CertificateDer<'static>,
        provider: Arc<CryptoProvider>,
    ) -> Result<Self, TlsConfigError> {
        Ok(Self {
            leaf: leaf.clone(),
            webpki: WebPkiClientVerifier::builder_with_provider(roots(leaf)?, provider).build()?,
        })
    }
}

impl ClientCertVerifier for PinnedClient {
    fn offer_client_auth(&self) -> bool {
        self.webpki.offer_client_auth()
    }

    fn client_auth_mandatory(&self) -> bool {
        self.webpki.client_auth_mandatory()
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.webpki.root_hint_subjects()
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        require_exact_leaf(&self.leaf, end_entity, intermediates)?;
        let verified = self
            .webpki
            .verify_client_cert(end_entity, intermediates, now)?;
        // Unlike the server certificate verifier, WebPKI's client verifier does not check DNS.
        let cert = ParsedCertificate::try_from(end_entity)?;
        let client_name = ServerName::try_from(Role::Client.dns_name())
            .map_err(|_| Error::General("invalid configured client DNS name".into()))?;
        verify_server_name(&cert, &client_name)?;
        Ok(verified)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.webpki.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.webpki.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.webpki.supported_verify_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PeerCertificate;
    use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair, KeyUsagePurpose};
    use rustls::{
        Connection, HandshakeKind, client::ClientSessionMemoryCache,
        server::ServerSessionMemoryCache,
    };
    use zeroize::Zeroizing;

    #[test]
    fn configured_client_verifier_checks_dns_and_eku() {
        let key = Zeroizing::new(KeyPair::generate().unwrap());
        let mut params = CertificateParams::new(vec![Role::Host.dns_name().to_owned()]).unwrap();
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        let wrong_name = params.self_signed(&*key).unwrap();
        let verifier = PinnedClient::new(wrong_name.der(), provider()).unwrap();
        let now = UnixTime::now();
        // Bypass only the import layer here to show the verifier itself checks DNS:
        // this fixture has the correct exact pin and passes the underlying client verifier.
        assert!(
            verifier
                .webpki
                .verify_client_cert(wrong_name.der(), &[], now)
                .is_ok()
        );
        assert!(matches!(
            verifier.verify_client_cert(wrong_name.der(), &[], now),
            Err(Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. }
            ))
        ));

        let mut params = CertificateParams::new(vec![Role::Client.dns_name().to_owned()]).unwrap();
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let wrong_eku = params.self_signed(&*key).unwrap();
        let verifier = PinnedClient::new(wrong_eku.der(), provider()).unwrap();
        assert!(matches!(
            verifier.verify_client_cert(wrong_eku.der(), &[], now),
            Err(Error::InvalidCertificate(
                CertificateError::InvalidPurpose | CertificateError::InvalidPurposeContext { .. }
            ))
        ));
    }

    fn pin(identity: &Identity) -> EnrolledPeer {
        let peer = identity.public_peer();
        PeerCertificate::import(peer.role(), &peer.export())
            .unwrap()
            .confirm(peer.fingerprint())
            .unwrap()
    }

    fn transfer(from: &mut Connection, to: &mut Connection) {
        let mut bytes = Vec::new();
        from.write_tls(&mut bytes).unwrap();
        let mut pending = bytes.as_slice();
        while !pending.is_empty() {
            assert_ne!(to.read_tls(&mut pending).unwrap(), 0);
            to.process_new_packets().unwrap();
        }
    }

    fn tls_handshake(
        client: &Arc<rustls::ClientConfig>,
        host: &Arc<rustls::ServerConfig>,
    ) -> HandshakeKind {
        let mut client = Connection::Client(
            rustls::ClientConnection::new(
                Arc::clone(client),
                ServerName::try_from(Role::Host.dns_name()).unwrap(),
            )
            .unwrap(),
        );
        let mut host = Connection::Server(rustls::ServerConnection::new(Arc::clone(host)).unwrap());
        // Real rustls handshakes over in-memory TLS records. Drain post-handshake
        // tickets before dropping endpoint state; the following connection reuses both configs.
        for _ in 0..8 {
            transfer(&mut client, &mut host);
            transfer(&mut host, &mut client);
            if !client.wants_write() && !host.wants_write() {
                assert!(!client.is_handshaking() && !host.is_handshaking());
                assert_eq!(
                    client.protocol_version(),
                    Some(rustls::ProtocolVersion::TLSv1_3)
                );
                let kind = client.handshake_kind().unwrap();
                assert_eq!(host.handshake_kind(), Some(kind));
                return kind;
            }
        }
        panic!("TLS handshake did not finish in bound");
    }

    #[test]
    fn neither_role_allows_tls_resumption() {
        let client = Identity::generate(Role::Client).unwrap();
        let host = Identity::generate(Role::Host).unwrap();
        let dial = client_tls(&client, &pin(&host)).unwrap();
        let listen = server_tls(&host, &pin(&client)).unwrap();
        assert!(!dial.enable_early_data);
        assert_eq!(listen.max_early_data_size, 0);
        assert!(!listen.send_half_rtt_data);
        assert_eq!(listen.max_tls13_tickets, 0);

        let mut ticket_caching = dial.clone();
        ticket_caching.resumption = Resumption::store(Arc::new(ClientSessionMemoryCache::new(8)));
        let mut ticket_issuing = listen.clone();
        ticket_issuing.send_tls13_tickets = 2;
        ticket_issuing.session_storage = ServerSessionMemoryCache::new(8);
        let (dial, listen) = (Arc::new(dial), Arc::new(listen));
        let (ticket_caching, ticket_issuing) = (Arc::new(ticket_caching), Arc::new(ticket_issuing));

        // Each production role requires a full handshake, even with a peer willing to resume.
        for (dial, listen) in [(&dial, &ticket_issuing), (&ticket_caching, &listen)] {
            assert_eq!(tls_handshake(dial, listen), HandshakeKind::Full);
            assert_eq!(tls_handshake(dial, listen), HandshakeKind::Full);
        }
        // Positive control: the same fixture resumes when both roles enable it.
        assert_eq!(
            tls_handshake(&ticket_caching, &ticket_issuing),
            HandshakeKind::Full
        );
        assert_eq!(
            tls_handshake(&ticket_caching, &ticket_issuing),
            HandshakeKind::Resumed
        );
    }
}
