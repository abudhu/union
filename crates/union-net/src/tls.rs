use std::{
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::Arc,
    time::Duration,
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

#[path = "memory.rs"]
pub(crate) mod memory;

pub const UNION_ALPN: &[u8] = b"union/1";
// Never negotiate an interactive connection down to a read-only, trial,
// or lab profile, even if the other endpoint offers the same capabilities.
// Revision 2 requires request-scoped host refusals. Reject a mixed pair
// during admission, not on the first picture gap during a live session.
pub(crate) const INTERACTIVE_ALPN: &[u8] = b"union-control/2";
pub(crate) const INTERACTIVE_IMAGE_ALPN: &[u8] = b"union-control/2+image/1";
pub(crate) const PLAYBACK_AUDIO_ALPN: &[u8] = b"union-control/2+audio/1";
const IMAGE_AUDIO_ALPN: &[u8] = b"union-control/2+image/1+audio/1";

/// Which optional interactive protocols this endpoint offers. Content still
/// needs the owning lane's local permission and, for clipboard, peer direction.
#[derive(Clone, Copy, Default)]
pub struct InteractiveExtensions {
    pub images: bool,
    pub playback_audio: bool,
}

impl InteractiveExtensions {
    pub(crate) fn alpn(self) -> &'static [u8] {
        match (self.images, self.playback_audio) {
            (true, true) => IMAGE_AUDIO_ALPN,
            (true, false) => INTERACTIVE_IMAGE_ALPN,
            (false, true) => PLAYBACK_AUDIO_ALPN,
            (false, false) => INTERACTIVE_ALPN,
        }
    }

    fn includes_audio(alpn: &[u8]) -> bool {
        matches!(alpn, PLAYBACK_AUDIO_ALPN | IMAGE_AUDIO_ALPN)
    }

    pub(crate) fn negotiated(link: &Connection) -> Self {
        let data = link
            .handshake_data()
            .and_then(|data| data.downcast::<quinn::crypto::rustls::HandshakeData>().ok());
        let alpn = data
            .as_ref()
            .and_then(|data| data.protocol.as_deref())
            .unwrap_or_default();
        Self {
            images: matches!(alpn, INTERACTIVE_IMAGE_ALPN | IMAGE_AUDIO_ALPN),
            playback_audio: Self::includes_audio(alpn),
        }
    }
}

pub(crate) fn is_interactive_alpn(alpn: &[u8]) -> bool {
    matches!(
        alpn,
        INTERACTIVE_ALPN | INTERACTIVE_IMAGE_ALPN | PLAYBACK_AUDIO_ALPN | IMAGE_AUDIO_ALPN
    )
}

fn alpn_protocols(preferred: &[u8]) -> Vec<Vec<u8>> {
    let protocols: &[&[u8]] = match preferred {
        IMAGE_AUDIO_ALPN => &[
            IMAGE_AUDIO_ALPN,
            INTERACTIVE_IMAGE_ALPN,
            PLAYBACK_AUDIO_ALPN,
            INTERACTIVE_ALPN,
        ],
        INTERACTIVE_IMAGE_ALPN => &[INTERACTIVE_IMAGE_ALPN, INTERACTIVE_ALPN],
        PLAYBACK_AUDIO_ALPN => &[PLAYBACK_AUDIO_ALPN, INTERACTIVE_ALPN],
        _ => return vec![preferred.to_vec()],
    };
    protocols.iter().map(|p| p.to_vec()).collect()
}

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
    client_config_with_alpn(client, host, UNION_ALPN)
}

pub(crate) fn client_config_with_alpn(
    client: &Identity,
    host: &EnrolledPeer,
    alpn: &[u8],
) -> Result<quinn::ClientConfig, TlsConfigError> {
    Ok(quinn::ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(client_tls(client, host, alpn)?)?,
    )))
}

#[derive(Debug, thiserror::Error)]
pub enum ListenerBindError {
    #[error(transparent)]
    Tls(#[from] TlsConfigError),
    #[error("could not bind QUIC listener: {0}")]
    Io(#[from] io::Error),
}

/// A loopback-only QUIC listener that authenticates one enrolled client.
pub struct PairedListener {
    endpoint: Endpoint,
    expected_source: Option<Ipv4Addr>,
    tap_source: Option<SocketAddrV4>,
}

impl PairedListener {
    /// Bind to `127.0.0.1:0` using the current async runtime.
    pub fn bind_loopback(
        host: &Identity,
        client: &EnrolledPeer,
    ) -> Result<Self, ListenerBindError> {
        Self::bind(loopback_address(), None, host, client, UNION_ALPN, |_| {})
    }

    pub(crate) fn bind_session_loopback(
        host: &Identity,
        client: &EnrolledPeer,
    ) -> Result<Self, ListenerBindError> {
        Self::bind(
            loopback_address(),
            None,
            host,
            client,
            UNION_ALPN,
            configure_session_server,
        )
    }

    // Only SessionListener's validated opt-in can call this constructor.
    pub(crate) fn bind_session_view(
        addr: SocketAddrV4,
        client_ip: Ipv4Addr,
        host: &Identity,
        client: &EnrolledPeer,
        alpn: &[u8],
    ) -> Result<Self, ListenerBindError> {
        Self::bind(addr, Some(client_ip), host, client, alpn, |config| {
            configure_view_server(config, alpn)
        })
    }

    pub(crate) fn bind_session_tap(
        addr: SocketAddrV4,
        source: SocketAddrV4,
        host: &Identity,
        client: &EnrolledPeer,
    ) -> Result<Self, ListenerBindError> {
        let mut listener = Self::bind(addr, None, host, client, UNION_ALPN, |config| {
            config.transport_config(tap_transport(Role::Host));
            config.max_incoming(1).migration(false);
        })?;
        listener.tap_source = Some(source);
        Ok(listener)
    }

    fn bind(
        addr: SocketAddrV4,
        expected_source: Option<Ipv4Addr>,
        host: &Identity,
        client: &EnrolledPeer,
        alpn: &[u8],
        configure: impl FnOnce(&mut quinn::ServerConfig),
    ) -> Result<Self, ListenerBindError> {
        let mut config = server_config(host, client, alpn)?;
        configure(&mut config);
        let endpoint = Endpoint::server(config, addr.into())?;
        Ok(Self {
            endpoint,
            expected_source,
            tap_source: None,
        })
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
        self.accept_observed(|| {}).await
    }

    pub(crate) async fn accept_observed(
        &self,
        attempted: impl FnOnce(),
    ) -> Option<Result<Connection, ConnectionError>> {
        loop {
            let incoming = self.endpoint.accept().await?;
            let remote = incoming.remote_address();
            if match self.tap_source {
                Some(source) => remote == SocketAddr::V4(source),
                None => allows_source(self.expected_source, remote),
            } {
                attempted();
                return Some(incoming.await); // Quinn completes mutual TLS before making this ready.
            }
            // Drop this attempt without advancing the handshake or sending a response.
            incoming.ignore();
            // Give the caller's accept deadline a poll even if the queue stays ready.
            tokio::task::yield_now().await;
        }
    }

    pub(crate) fn matches_tap_source(&self, remote: SocketAddr) -> bool {
        self.tap_source
            .is_some_and(|source| remote == SocketAddr::V4(source))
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

fn server_config(
    host: &Identity,
    client: &EnrolledPeer,
    alpn: &[u8],
) -> Result<quinn::ServerConfig, TlsConfigError> {
    let crypto = QuicServerConfig::try_from(server_tls(host, client, alpn)?)?;
    Ok(quinn::ServerConfig::with_crypto(Arc::new(crypto)))
}

fn loopback_address() -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)
}

fn configure_session_server(config: &mut quinn::ServerConfig) {
    config.transport_config(session_transport(Role::Host));
    config.max_incoming(4).migration(false);
}

fn allows_source(expected: Option<Ipv4Addr>, remote: SocketAddr) -> bool {
    expected.is_none_or(|ip| matches!(remote, SocketAddr::V4(addr) if *addr.ip() == ip))
}

fn configure_view_server(config: &mut quinn::ServerConfig, alpn: &[u8]) {
    config.transport_config(view_transport(Role::Host, alpn));
    config.max_incoming(4).migration(false);
}

// Credit, not record size. Allow several fragments in flight while keeping
// a stalled receiver far below one maximum AU. Two candidate uni streams
// can each consume a grant; keep connection headroom for control.
pub(crate) const VIEW_STREAM_WINDOW: u32 = 64 * 1024;
// One fresh desktop bootstrap (~540 kB) plus framing should not need a
// MAX_STREAM_DATA round trip. An established 1.77 MB IDR still needs a
// draining reader. Bound the entire interactive connection to 2 MiB.
const INTERACTIVE_STREAM_WINDOW: u32 = 640 * 1024;
const INTERACTIVE_WINDOW: u32 = 3 * INTERACTIVE_STREAM_WINDOW + VIEW_STREAM_WINDOW;

// Retain both video grants, the text grant and their control headroom even
// if the image stream consumes its full QUIC stream grant without being read.
// Upgrade only after authenticated admission and successful ALPN negotiation.
pub(crate) fn enable_image_credit(link: &Connection, role: Role) {
    match role {
        Role::Host => {
            link.set_send_window(u64::from(INTERACTIVE_WINDOW + INTERACTIVE_STREAM_WINDOW));
            link.set_max_concurrent_bi_streams(2u32.into());
        }
        Role::Client => {
            link.set_receive_window((INTERACTIVE_WINDOW + INTERACTIVE_STREAM_WINDOW).into())
        }
    }
}

pub(crate) const STREAM_WINDOW: u32 = 16 * 1024;

#[test]
fn view_only_source_policy_compares_exact_ipv4_and_not_the_ephemeral_port() {
    let client = Ipv4Addr::new(10, 0, 1, 8);
    for port in [50111, 50112] {
        assert!(allows_source(
            Some(client),
            SocketAddrV4::new(client, port).into()
        ));
    }
    for remote in [
        "10.0.1.9:50111",
        "127.0.0.1:50111",
        "[::ffff:10.0.1.8]:50111",
    ] {
        assert!(!allows_source(Some(client), remote.parse().unwrap()));
    }
}

pub(crate) fn inbound_uni_limit(role: Role) -> u32 {
    if role == Role::Host { 1 } else { 2 }
}

pub(crate) fn session_transport(role: Role) -> Arc<quinn::TransportConfig> {
    Arc::new(transport(role, inbound_uni_limit(role), 10_000))
}

pub(crate) const VIEW_IDLE_MS: u32 = 10_000;

pub(crate) fn view_transport(role: Role, alpn: &[u8]) -> Arc<quinn::TransportConfig> {
    let mut config = transport(role, inbound_uni_limit(role), VIEW_IDLE_MS);
    let interactive = is_interactive_alpn(alpn);
    let stream = if interactive {
        // Transport PINGs keep a quiet desktop connected, never renew input
        // leases, and still require peer traffic within the finite idle limit.
        config.keep_alive_interval(Some(Duration::from_secs(3)));
        INTERACTIVE_STREAM_WINDOW
    } else {
        VIEW_STREAM_WINDOW
    };
    // An opted-in interactive host may grant a second client bidi. Even a
    // completely unread text lane must leave both video grants and control
    // headroom intact. No extra per-stream or video credit.
    let connection = if interactive {
        INTERACTIVE_WINDOW
    } else {
        2 * stream + VIEW_STREAM_WINDOW
    };
    // Neither authenticated view route has a bulk lane. Quinn's per-stream
    // grant also covers control; the application control body cap is unchanged.
    match role {
        Role::Host => config.send_window(u64::from(connection)),
        Role::Client => config
            .stream_receive_window(stream.into())
            .receive_window(connection.into()),
    };
    if InteractiveExtensions::includes_audio(alpn) {
        use union_core::audio::MAX_PACKET;
        match role {
            // Quinn requires the local feature on even for send-only use.
            // Advertise zero reverse DATAGRAM credit; reserve framing metadata.
            Role::Host => config
                .datagram_receive_buffer_size(Some(0))
                .datagram_send_buffer_size(MAX_PACKET + 64),
            Role::Client => config.datagram_receive_buffer_size(Some(8 * MAX_PACKET)),
        };
    }
    Arc::new(config)
}

pub(crate) fn tap_transport(role: Role) -> Arc<quinn::TransportConfig> {
    // Both endpoints need finite headroom over the 14s owner deadline.
    Arc::new(transport(role, 0, 20_000)) // Single client-originated control stream; no data lanes.
}

fn transport(role: Role, uni_limit: u32, idle_ms: u32) -> quinn::TransportConfig {
    let mut transport = quinn::TransportConfig::default();
    transport
        .max_concurrent_bidi_streams(u32::from(role == Role::Host).into())
        .max_concurrent_uni_streams(uni_limit.into())
        .stream_receive_window(STREAM_WINDOW.into())
        .receive_window(65_536u32.into())
        .send_window(65_536)
        .max_idle_timeout(Some(VarInt::from_u32(idle_ms).into()))
        .datagram_receive_buffer_size(None)
        .datagram_send_buffer_size(0);
    transport
}

fn client_tls(
    client: &Identity,
    host: &EnrolledPeer,
    alpn: &[u8],
) -> Result<rustls::ClientConfig, TlsConfigError> {
    check_roles(client, Role::Client, host, Role::Host)?;
    let provider = provider();
    let pinned = PinnedHost::new(host.leaf(), Arc::clone(&provider))?;
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(pinned))
        .with_client_cert_resolver(Arc::new(SingleCertAndKey::from(client.certified())));
    tls.alpn_protocols = alpn_protocols(alpn);
    tls.enable_early_data = false;
    tls.resumption = Resumption::disabled();
    Ok(tls)
}

fn server_tls(
    host: &Identity,
    client: &EnrolledPeer,
    alpn: &[u8],
) -> Result<rustls::ServerConfig, TlsConfigError> {
    check_roles(host, Role::Host, client, Role::Client)?;
    let provider = provider();
    let pinned = PinnedClient::new(client.leaf(), Arc::clone(&provider))?;
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&TLS13])?
        .with_client_cert_verifier(Arc::new(pinned))
        .with_cert_resolver(Arc::new(SingleCertAndKey::from(host.certified())));
    tls.alpn_protocols = alpn_protocols(alpn);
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
#[path = "view_flight_tests.rs"]
mod flight;
#[cfg(test)]
#[path = "audio_tests.rs"]
mod playback_tests;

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

    fn assert_transport_idle(
        config: Arc<quinn::TransportConfig>,
        idle_ms: u32,
        keep_alive: Option<Duration>,
    ) {
        // Pinned Quinn exposes these fields via Debug, but has no getters.
        let fields = format!("{config:?}");
        let expected = VarInt::from_u32(idle_ms);
        assert!(
            fields.contains(&format!("max_idle_timeout: Some({expected:?}),")),
            "expected finite QUIC idle of {idle_ms} ms: {fields}"
        );
        assert!(
            fields.contains(&format!("keep_alive_interval: {keep_alive:?},")),
            "{fields}"
        );
    }

    #[test]
    fn transport_idle_tap_host_has_bounded_headroom() {
        assert_transport_idle(tap_transport(Role::Host), 20_000, None);
    }

    #[test]
    fn transport_idle_tap_client_has_bounded_headroom() {
        assert_transport_idle(tap_transport(Role::Client), 20_000, None);
    }

    #[test]
    fn transport_idle_only_interactive_keeps_alive_with_finite_peer_timeout() {
        for role in [Role::Host, Role::Client] {
            assert_transport_idle(session_transport(role), 10_000, None);
            assert_transport_idle(view_transport(role, UNION_ALPN), 10_000, None);
            assert_transport_idle(
                view_transport(role, INTERACTIVE_ALPN),
                10_000,
                Some(Duration::from_secs(3)),
            );
        }
    }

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
        let dial = client_tls(&client, &pin(&host), UNION_ALPN).unwrap();
        let listen = server_tls(&host, &pin(&client), UNION_ALPN).unwrap();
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
