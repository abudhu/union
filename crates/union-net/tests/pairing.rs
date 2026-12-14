use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};

use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{ClientConfig, Connecting, Connection, ConnectionError, Endpoint};
use rcgen::{
    CertificateParams, ExtendedKeyUsagePurpose, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256,
};
use rustls::pki_types::CertificateDer;
use rustls::{
    AlertDescription, RootCertStore,
    crypto::{CryptoProvider, ring},
    pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer},
    server::WebPkiClientVerifier,
    version::TLS13,
};
use std::sync::Arc;
use tokio::time::timeout;
use union_net::{
    EnrolledPeer, Fingerprint, Identity, IdentityError, MAX_PEER_FILE_LEN, PairedListener,
    PeerCertificate, Role, UNION_ALPN, client_config,
};
use zeroize::Zeroizing;

const LOOPBACK: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
const DEADLINE: Duration = Duration::from_secs(5);
const MARKER: &[u8] = b"paired";

struct Loopback {
    client: Endpoint,
    server: TestServer,
}

enum TestServer {
    Paired(PairedListener),
    Fixture(Endpoint),
}

impl Loopback {
    fn paired(host: &Identity, client: &EnrolledPeer) -> Self {
        Self::new(TestServer::Paired(
            PairedListener::bind_loopback(host, client).expect("bind paired listener on loopback"),
        ))
    }

    // Only tests of the client's verifier need a deliberately different host fixture.
    fn fixture(tls: rustls::ServerConfig) -> Self {
        let config =
            quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls).unwrap()));
        Self::new(TestServer::Fixture(
            Endpoint::server(config, LOOPBACK).expect("bind fixture server on loopback"),
        ))
    }

    fn new(server: TestServer) -> Self {
        let client = Endpoint::client(LOOPBACK).expect("bind test client on loopback");
        Self { client, server }
    }

    fn server_addr(&self) -> SocketAddr {
        match &self.server {
            TestServer::Paired(listener) => listener.local_addr(),
            TestServer::Fixture(endpoint) => endpoint.local_addr(),
        }
        .expect("bound server address")
    }

    fn connect(&self, config: ClientConfig, name: &str) -> Connecting {
        self.client
            .connect_with(config, self.server_addr(), name)
            .expect("start QUIC handshake")
    }

    async fn handshake(
        &self,
        connect: Connecting,
    ) -> (
        Result<Connection, ConnectionError>,
        Result<Connection, ConnectionError>,
    ) {
        let server = async {
            match &self.server {
                TestServer::Paired(listener) => {
                    listener.accept().await.expect("paired listener open")
                }
                TestServer::Fixture(endpoint) => {
                    endpoint
                        .accept()
                        .await
                        .expect("fixture endpoint open")
                        .await
                }
            }
        };
        timeout(DEADLINE, async { tokio::join!(connect, server) })
            .await
            .expect("handshake deadline")
    }

    fn close(&self) {
        self.client.close(0u32.into(), b"test finished");
        match &self.server {
            TestServer::Paired(listener) => listener.close(0u32.into(), b"test finished"),
            TestServer::Fixture(endpoint) => endpoint.close(0u32.into(), b"test finished"),
        }
    }

    async fn shutdown(&self) {
        self.close();
        let server_idle = async {
            match &self.server {
                TestServer::Paired(listener) => listener.wait_idle().await,
                TestServer::Fixture(endpoint) => endpoint.wait_idle().await,
            }
        };
        timeout(DEADLINE, async {
            tokio::join!(self.client.wait_idle(), server_idle);
        })
        .await
        .expect("test endpoint shutdown deadline");
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        self.close();
    }
}

fn enroll(peer: &PeerCertificate) -> EnrolledPeer {
    let displayed = peer.fingerprint().to_string();
    PeerCertificate::import(peer.role(), &peer.export())
        .unwrap()
        .confirm(displayed.parse().unwrap())
        .unwrap()
}

fn paired() -> (Identity, Identity, EnrolledPeer, EnrolledPeer) {
    let host = Identity::generate(Role::Host).unwrap();
    let client = Identity::generate(Role::Client).unwrap();
    let host_pin = enroll(host.public_peer());
    let client_pin = enroll(client.public_peer());
    (host, client, host_pin, client_pin)
}

fn check_peer(connection: &Connection, expected: &[u8]) {
    let certs = connection
        .peer_identity()
        .unwrap()
        .downcast::<Vec<CertificateDer<'static>>>()
        .unwrap();
    assert_eq!(certs.len(), 1);
    assert_eq!(certs[0].as_ref(), expected);
    let handshake = connection
        .handshake_data()
        .unwrap()
        .downcast::<quinn::crypto::rustls::HandshakeData>()
        .unwrap();
    assert_eq!(handshake.protocol.as_deref(), Some(UNION_ALPN));
}

async fn marker(sender: &Connection, receiver: &Connection) {
    timeout(DEADLINE, async {
        let mut send = sender.open_uni().await.unwrap();
        send.write_all(MARKER).await.unwrap();
        send.finish().unwrap();
        let mut recv = receiver.accept_uni().await.unwrap();
        assert_eq!(recv.read_to_end(MARKER.len()).await.unwrap(), MARKER);
    })
    .await
    .expect("marker deadline");
}

#[tokio::test]
async fn paired_peers_connect() {
    let (host, client, host_pin, client_pin) = paired();
    assert_ne!(
        host.public_peer().fingerprint(),
        client.public_peer().fingerprint()
    );
    let quic = Loopback::paired(&host, &client_pin);
    let addr = quic.server_addr();
    assert_eq!(addr.ip(), Ipv4Addr::LOCALHOST);
    assert_ne!(addr.port(), 0);
    let (dialer, listener) = quic
        .handshake(quic.connect(
            client_config(&client, &host_pin).unwrap(),
            Role::Host.dns_name(),
        ))
        .await;
    let (dialer, listener) = (
        dialer.expect("host authenticated"),
        listener.expect("client authenticated"),
    );
    check_peer(&dialer, host.public_peer().der());
    check_peer(&listener, client.public_peer().der());
    marker(&dialer, &listener).await;
    quic.shutdown().await;
}

#[tokio::test]
async fn closed_paired_listener_yields_no_connection() {
    let (host, _, _, client_pin) = paired();
    let listener = PairedListener::bind_loopback(&host, &client_pin).unwrap();
    listener.close(0u32.into(), b"test finished");
    assert!(
        timeout(DEADLINE, listener.accept())
            .await
            .unwrap()
            .is_none()
    );
}

fn assert_alert(result: Result<Connection, ConnectionError>, alert: rustls::AlertDescription) {
    let err = result.expect_err("rejecting side must not accept a connection");
    let expected = quinn::TransportErrorCode::crypto(alert.into());
    match err {
        ConnectionError::TransportError(actual) => assert_eq!(actual.code, expected, "{actual}"),
        other => panic!("expected a local TLS alert, got {other:?}"),
    }
}

async fn assert_peer_alert(
    result: Result<Connection, ConnectionError>,
    alert: rustls::AlertDescription,
) {
    // The client may finish its local handshake before the host verifies the client's cert.
    let error = match result {
        Ok(conn) => timeout(DEADLINE, conn.closed())
            .await
            .expect("peer never closed connection"),
        Err(error) => error,
    };
    let expected = quinn::TransportErrorCode::crypto(alert.into());
    match error {
        ConnectionError::ConnectionClosed(actual) => {
            assert_eq!(actual.error_code, expected, "{actual}")
        }
        other => panic!("expected the peer TLS alert, got {other:?}"),
    }
}

#[tokio::test]
async fn unpaired_client_is_rejected() {
    let (host, _, host_pin, client_pin) = paired();
    let stranger = Identity::generate(Role::Client).unwrap();
    let quic = Loopback::paired(&host, &client_pin);
    let (dialer, listener) = quic
        .handshake(quic.connect(
            client_config(&stranger, &host_pin).unwrap(),
            Role::Host.dns_name(),
        ))
        .await;
    assert_alert(listener, rustls::AlertDescription::AccessDenied);
    assert_peer_alert(dialer, rustls::AlertDescription::AccessDenied).await;
    quic.shutdown().await;
}

#[tokio::test]
async fn wrong_host_is_rejected() {
    let (host, client, host_pin, client_pin) = paired();
    let quic = Loopback::paired(&host, &client_pin);
    let (dialer, listener) = quic
        .handshake(quic.connect(
            client_config(&client, &host_pin).unwrap(),
            Role::Client.dns_name(),
        ))
        .await;
    assert_alert(dialer, rustls::AlertDescription::BadCertificate);
    assert_peer_alert(listener, rustls::AlertDescription::BadCertificate).await;
    quic.shutdown().await;
}

#[allow(
    deprecated,
    reason = "match the explicitly selected B1 rustls ring provider"
)]
fn fixture_provider() -> Arc<CryptoProvider> {
    Arc::new(ring::default_provider())
}

fn fixture_roots(der: &[u8]) -> RootCertStore {
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(der.to_vec())).unwrap();
    roots
}

fn fixture_params(role: Role) -> CertificateParams {
    let mut params = CertificateParams::new(vec![role.dns_name().to_owned()]).unwrap();
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![match role {
        Role::Host => ExtendedKeyUsagePurpose::ServerAuth,
        Role::Client => ExtendedKeyUsagePurpose::ClientAuth,
    }];
    params
}

fn fixture_key(key: &KeyPair) -> PrivateKeyDer<'static> {
    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()))
}

fn fixture_client(
    host: &[u8],
    identity: Option<(CertificateDer<'static>, &KeyPair)>,
    alpn: &[u8],
) -> rustls::ClientConfig {
    let builder = rustls::ClientConfig::builder_with_provider(fixture_provider())
        .with_protocol_versions(&[&TLS13])
        .unwrap()
        .with_root_certificates(fixture_roots(host));
    let mut tls = match identity {
        Some((cert, key)) => builder
            .with_client_auth_cert(vec![cert], fixture_key(key))
            .unwrap(),
        None => builder.with_no_client_auth(),
    };
    tls.alpn_protocols = vec![alpn.to_vec()];
    tls
}

fn fixture_server(
    cert: CertificateDer<'static>,
    key: &KeyPair,
    client: &[u8],
) -> rustls::ServerConfig {
    let provider = fixture_provider();
    let verifier = WebPkiClientVerifier::builder_with_provider(
        Arc::new(fixture_roots(client)),
        Arc::clone(&provider),
    )
    .build()
    .unwrap();
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&TLS13])
        .unwrap()
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![cert], fixture_key(key))
        .unwrap();
    tls.alpn_protocols = vec![UNION_ALPN.to_vec()];
    tls
}

fn with_fixture_client(config: rustls::ClientConfig) -> ClientConfig {
    ClientConfig::new(Arc::new(QuicClientConfig::try_from(config).unwrap()))
}

#[tokio::test]
async fn certificate_change_is_rejected() {
    let host = Identity::generate(Role::Host).unwrap();
    let client = Identity::generate(Role::Client).unwrap();
    let host_name = Role::Host.dns_name();
    let shared_key = Zeroizing::new(KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap());

    // Reissue using the exact same key, subject, SAN and usages; only the cert changes.
    let mut params = fixture_params(Role::Host);
    let old = params.self_signed(&*shared_key).unwrap();
    params.serial_number = Some(42u64.into());
    let new = params.self_signed(&*shared_key).unwrap();
    assert_ne!(old.der(), new.der());
    let old_pin = enroll(&PeerCertificate::from_der(Role::Host, old.der()).unwrap());
    let quic = Loopback::fixture(fixture_server(
        new.der().clone(),
        &shared_key,
        client.public_peer().der(),
    ));
    let (dialer, listener) = quic
        .handshake(quic.connect(client_config(&client, &old_pin).unwrap(), host_name))
        .await;
    assert_alert(dialer, AlertDescription::AccessDenied);
    assert_peer_alert(listener, AlertDescription::AccessDenied).await;
    quic.shutdown().await;

    let mut params = fixture_params(Role::Client);
    let old = params.self_signed(&*shared_key).unwrap();
    params.serial_number = Some(42u64.into());
    let new = params.self_signed(&*shared_key).unwrap();
    assert_ne!(old.der(), new.der());
    let old_pin = enroll(&PeerCertificate::from_der(Role::Client, old.der()).unwrap());
    let quic = Loopback::paired(&host, &old_pin);
    let changed = with_fixture_client(fixture_client(
        host.public_peer().der(),
        Some((new.der().clone(), &shared_key)),
        UNION_ALPN,
    ));
    let (dialer, listener) = quic.handshake(quic.connect(changed, host_name)).await;
    assert_alert(listener, AlertDescription::AccessDenied);
    assert_peer_alert(dialer, AlertDescription::AccessDenied).await;
    quic.shutdown().await;
}

#[tokio::test]
async fn expired_certificate_is_rejected() {
    let host = Identity::generate(Role::Host).unwrap();
    let client = Identity::generate(Role::Client).unwrap();
    let host_name = Role::Host.dns_name();
    let key = Zeroizing::new(KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap());
    let expired = |role| {
        let mut params = fixture_params(role);
        params.not_before = rcgen::date_time_ymd(2000, 1, 1);
        params.not_after = rcgen::date_time_ymd(2001, 1, 1);
        params.self_signed(&*key).unwrap()
    };

    let cert = expired(Role::Host);
    let pin = enroll(&PeerCertificate::from_der(Role::Host, cert.der()).unwrap());
    let quic = Loopback::fixture(fixture_server(
        cert.der().clone(),
        &key,
        client.public_peer().der(),
    ));
    let (dialer, listener) = quic
        .handshake(quic.connect(client_config(&client, &pin).unwrap(), host_name))
        .await;
    assert_alert(dialer, AlertDescription::CertificateExpired);
    assert_peer_alert(listener, AlertDescription::CertificateExpired).await;
    quic.shutdown().await;

    let cert = expired(Role::Client);
    let pin = enroll(&PeerCertificate::from_der(Role::Client, cert.der()).unwrap());
    let quic = Loopback::paired(&host, &pin);
    let expired = with_fixture_client(fixture_client(
        host.public_peer().der(),
        Some((cert.der().clone(), &key)),
        UNION_ALPN,
    ));
    let (dialer, listener) = quic.handshake(quic.connect(expired, host_name)).await;
    assert_alert(listener, AlertDescription::CertificateExpired);
    assert_peer_alert(dialer, AlertDescription::CertificateExpired).await;
    quic.shutdown().await;
}

#[tokio::test]
async fn missing_client_certificate_is_rejected() {
    let (host, _, _, client_pin) = paired();
    let quic = Loopback::paired(&host, &client_pin);
    let without_cert =
        with_fixture_client(fixture_client(host.public_peer().der(), None, UNION_ALPN));
    let (dialer, listener) = quic
        .handshake(quic.connect(without_cert, Role::Host.dns_name()))
        .await;
    assert_alert(listener, AlertDescription::CertificateRequired);
    assert_peer_alert(dialer, AlertDescription::CertificateRequired).await;
    quic.shutdown().await;
}

#[tokio::test]
async fn wrong_alpn_is_rejected() {
    let (host, _, _, client_pin) = paired();
    let quic = Loopback::paired(&host, &client_pin);
    let wrong = with_fixture_client(fixture_client(host.public_peer().der(), None, b"union/2"));
    let (dialer, listener) = quic
        .handshake(quic.connect(wrong, Role::Host.dns_name()))
        .await;
    assert_alert(listener, AlertDescription::NoApplicationProtocol);
    assert_peer_alert(dialer, AlertDescription::NoApplicationProtocol).await;
    quic.shutdown().await;
}

#[tokio::test]
async fn zero_rtt_is_disabled() {
    let (host, client, host_pin, client_pin) = paired();
    let quic = Loopback::paired(&host, &client_pin);
    let config = client_config(&client, &host_pin).unwrap();
    let host_name = Role::Host.dns_name();
    let (dialer, listener) = quic
        .handshake(quic.connect(config.clone(), host_name))
        .await;
    marker(&listener.unwrap(), &dialer.unwrap()).await;
    let fresh = match quic.connect(config, host_name).into_0rtt() {
        Ok(_) => panic!("a reconnect made early data available"),
        Err(connecting) => connecting,
    };
    let (dialer, listener) = quic.handshake(fresh).await;
    check_peer(&dialer.unwrap(), host.public_peer().der());
    check_peer(&listener.unwrap(), client.public_peer().der());
    quic.shutdown().await;
}

#[test]
fn peer_file_is_exact_bounded_certificate_only() {
    let host = Identity::generate(Role::Host).unwrap();
    let peer = host.public_peer();
    let export = peer.export();
    let header = export.len() - peer.der().len();
    assert_eq!(&export[header..], peer.der());
    assert!(matches!(
        PeerCertificate::import(Role::Host, &[0; MAX_PEER_FILE_LEN + 1]),
        Err(IdentityError::InvalidPeerFile)
    ));
    assert!(matches!(
        PeerCertificate::import(Role::Host, &export[..export.len() - 1]),
        Err(IdentityError::InvalidPeerFile)
    ));
    assert!(matches!(
        PeerCertificate::import(Role::Client, &export),
        Err(IdentityError::WrongRole)
    ));
    let mut wrong_magic = export.clone();
    wrong_magic[0] ^= 1;
    assert!(matches!(
        PeerCertificate::import(Role::Host, &wrong_magic),
        Err(IdentityError::InvalidPeerFile)
    ));
    let mut trailing = export;
    trailing.push(0);
    assert!(matches!(
        PeerCertificate::import(Role::Host, &trailing),
        Err(IdentityError::InvalidPeerFile)
    ));
    let len = (peer.der().len() as u16 + 1).to_be_bytes();
    trailing[header - 2..header].copy_from_slice(&len);
    assert!(matches!(
        PeerCertificate::import(Role::Host, &trailing),
        Err(IdentityError::InvalidCertificate)
    ));
    assert!(matches!(
        PeerCertificate::from_der(Role::Host, b"not DER"),
        Err(IdentityError::InvalidCertificate)
    ));
}

#[test]
fn fingerprint_is_exact_sha256_and_confirmation_is_required() {
    use sha2::{Digest, Sha256};
    let host = Identity::generate(Role::Host).unwrap();
    let other = Identity::generate(Role::Host).unwrap();
    let peer = host.public_peer();
    let displayed = peer.fingerprint().to_string();
    assert_eq!(displayed, format!("{:x}", Sha256::digest(peer.der())));
    assert_eq!(
        displayed.to_uppercase().parse::<Fingerprint>().unwrap(),
        peer.fingerprint()
    );
    for invalid in [
        "".to_owned(),
        "f".repeat(63),
        "f".repeat(65),
        "z".repeat(64),
        "é".repeat(32),
        format!(" {displayed}"),
    ] {
        assert_eq!(
            invalid.parse::<Fingerprint>(),
            Err(IdentityError::InvalidFingerprint)
        );
    }
    let imported = PeerCertificate::import(Role::Host, &peer.export()).unwrap();
    assert!(matches!(
        imported.confirm(other.public_peer().fingerprint()),
        Err(IdentityError::FingerprintMismatch)
    ));
    assert_eq!(enroll(peer).certificate().der(), peer.der());
}

#[tokio::test]
async fn handshake_signature_must_use_the_enrolled_key() {
    let (host, client, host_pin, client_pin) = paired();
    let wrong_key = Zeroizing::new(KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap());
    let wrong_signer = |der: &[u8]| {
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(wrong_key.serialized_der()));
        let signer = ring::sign::any_ecdsa_type(&key).unwrap();
        // Bypass only fixture cert/key matching, not TLS signing. The certificate
        // is the enrolled leaf; the CertificateVerify signature uses another key.
        let mismatched =
            rustls::sign::CertifiedKey::new(vec![CertificateDer::from(der.to_vec())], signer);
        Arc::new(rustls::sign::SingleCertAndKey::from(mismatched))
    };
    let fixture_key = Zeroizing::new(KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap());
    let fixture = fixture_params(Role::Host)
        .self_signed(&*fixture_key)
        .unwrap();
    let mut tls = fixture_server(
        fixture.der().clone(),
        &fixture_key,
        client.public_peer().der(),
    );
    tls.cert_resolver = wrong_signer(host.public_peer().der());
    let quic = Loopback::fixture(tls);
    let (dialer, listener) = quic
        .handshake(quic.connect(
            client_config(&client, &host_pin).unwrap(),
            Role::Host.dns_name(),
        ))
        .await;
    assert_alert(dialer, AlertDescription::DecryptError);
    assert_peer_alert(listener, AlertDescription::DecryptError).await;
    quic.shutdown().await;

    let mut tls = fixture_client(host.public_peer().der(), None, UNION_ALPN);
    tls.client_auth_cert_resolver = wrong_signer(client.public_peer().der());
    let quic = Loopback::paired(&host, &client_pin);
    let (dialer, listener) = quic
        .handshake(quic.connect(with_fixture_client(tls), Role::Host.dns_name()))
        .await;
    assert_alert(listener, AlertDescription::DecryptError);
    assert_peer_alert(dialer, AlertDescription::DecryptError).await;
    quic.shutdown().await;
}
