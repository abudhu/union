use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};

use quinn::{Connection, Endpoint};
use tokio::time::timeout;
use union_core::wire::{Control, Header, Kind, MAX_CONTROL_BODY, encode_control};
use union_net::{
    ClientConnection, EnrolledPeer, Identity, PeerCertificate, Role, SessionConfig, SessionFailure,
    SessionListener, client_config,
};

pub const DEADLINE: Duration = Duration::from_secs(5);
pub const HOST: [u8; 16] = [1; 16];
pub const CLIENT: [u8; 16] = [2; 16];
pub const LOOPBACK: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));

pub struct Fixture {
    pub host: SessionListener,
    pub client: Identity,
    pub pin: EnrolledPeer,
    pub config: SessionConfig,
}

impl Fixture {
    pub fn new(capabilities: u32) -> Self {
        let host = Identity::generate(Role::Host).unwrap();
        let client = Identity::generate(Role::Client).unwrap();
        let enroll = |id: &Identity| {
            let cert = id.public_peer();
            PeerCertificate::import(cert.role(), &cert.export())
                .unwrap()
                .confirm(cert.fingerprint())
                .unwrap()
        };
        let pin = enroll(&host);
        let host = SessionListener::bind_loopback(
            &host,
            &enroll(&client),
            SessionConfig {
                local: HOST,
                expected_peer: CLIENT,
                capabilities,
            },
        )
        .unwrap();
        Self {
            host,
            client,
            pin,
            config: SessionConfig {
                local: CLIENT,
                expected_peer: HOST,
                capabilities,
            },
        }
    }

    pub async fn dial_client(&self) -> Result<ClientConnection, SessionFailure> {
        ClientConnection::connect(
            self.host.local_addr().unwrap(),
            &self.client,
            &self.pin,
            self.config,
        )
        .await
    }

    pub async fn dial_raw(&self, endpoint: &Endpoint) -> Connection {
        endpoint
            .connect_with(
                client_config(&self.client, &self.pin).unwrap(),
                self.host.local_addr().unwrap(),
                Role::Host.dns_name(),
            )
            .unwrap()
            .await
            .unwrap()
    }

    pub async fn open_raw(
        &self,
        endpoint: &Endpoint,
    ) -> (
        Connection,
        quinn::SendStream,
        quinn::RecvStream,
        union_core::session::SessionInfo,
    ) {
        let connection = self.dial_raw(endpoint).await;
        let opening = union_core::session::ClientOpening::new(
            self.config.local,
            self.config.expected_peer,
            self.config.capabilities,
        )
        .unwrap();
        let (mut send, mut receive) = connection.open_bi().await.unwrap();
        send.write_all(&frame(opening.open(), 0, 0)).await.unwrap();
        let (header, control) = read_frame(&mut receive).await;
        let info = opening.accept(&header, control).unwrap().info();
        (connection, send, receive, info)
    }
}

pub async fn within<T>(future: impl Future<Output = T>) -> T {
    timeout(DEADLINE, future)
        .await
        .expect("loopback test deadline")
}

pub fn frame(control: Control, generation: u64, sequence: u64) -> Vec<u8> {
    let mut buffer = [0; MAX_CONTROL_BODY];
    let body = encode_control(&control, &mut buffer).unwrap();
    let mut out = Header::new(Kind::Control, generation, sequence, body.len() as u32)
        .unwrap()
        .encode()
        .unwrap()
        .to_vec();
    out.extend_from_slice(body);
    out
}

pub async fn read_frame(receive: &mut quinn::RecvStream) -> (Header, Control) {
    let mut buffer = [0; union_core::wire::HEADER_LEN];
    receive.read_exact(&mut buffer).await.unwrap();
    let header = Header::decode(&buffer).unwrap();
    let mut body = [0; MAX_CONTROL_BODY];
    let body = &mut body[..header.payload_len as usize];
    receive.read_exact(body).await.unwrap();
    (
        header,
        union_core::wire::decode_control(&header, body).unwrap(),
    )
}
