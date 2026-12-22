use super::*;
use crate::tls::memory;

/// One authenticated, socket-free control session between two ephemeral peers.
/// Neither endpoint, identity, nor pin can be supplied by the caller.
pub struct InputLab {
    listener: SessionListener,
    endpoint: Endpoint,
    dial: Mutex<Option<(ClientOpening, quinn::ClientConfig)>>,
}

impl InputLab {
    /// Create both endpoints in the current Tokio runtime. No addresses are bound.
    pub fn new() -> Result<Self, SessionFailure> {
        Self::with_profile(ControlIdle::InputLab)
    }

    /// Socket-free interactive pair for integration tests. This does not
    /// start a control driver or attach any input receiver.
    #[doc(hidden)]
    pub fn new_interactive() -> Result<Self, SessionFailure> {
        Self::with_profile(ControlIdle::Interactive)
    }

    /// Exercise the ordinary video-only scheduler with real QUIC and TLS,
    /// without binding a loopback socket or enabling an input receiver.
    #[doc(hidden)]
    pub fn new_video() -> Result<Self, SessionFailure> {
        Self::with_profile(ControlIdle::Standard)
    }

    /// Initiate a peer close while leaving the client alive to observe it.
    #[doc(hidden)]
    pub async fn shutdown_host(&self) -> Result<(), SessionFailure> {
        self.listener.shutdown().await
    }

    fn with_profile(profile: ControlIdle) -> Result<Self, SessionFailure> {
        Self::with_alpns(profile, profile.alpn(), profile.alpn())
    }

    #[cfg(test)]
    pub(super) fn with_image_consent(host: bool, client: bool) -> Result<Self, SessionFailure> {
        let images = |images| crate::InteractiveExtensions {
            images,
            playback_audio: false,
        };
        Self::with_extensions(images(host), images(client))
    }

    #[cfg(test)]
    pub(super) fn with_extensions(
        host: crate::InteractiveExtensions,
        client: crate::InteractiveExtensions,
    ) -> Result<Self, SessionFailure> {
        Self::with_alpns(ControlIdle::Interactive, host.alpn(), client.alpn())
    }

    fn with_alpns(
        profile: ControlIdle,
        host_alpn: &[u8],
        client_alpn: &[u8],
    ) -> Result<Self, SessionFailure> {
        let (host, host_pin) = memory::identity(Role::Host)?;
        let (client, client_pin) = memory::identity(Role::Client)?;
        let mut config = interactive::config(&host, &client_pin);
        if matches!(profile, ControlIdle::Standard | ControlIdle::ViewOnly) {
            config.capabilities = CAP_VIDEO;
        }
        let opening = ClientOpening::new(config.expected_peer, config.local, config.capabilities)?;
        let mut tls = client_config_with_alpn(&client, &host_pin, client_alpn)?;
        tls.transport_config(view_transport(Role::Client, client_alpn));
        let (paired, endpoint) =
            memory::endpoints_with_alpn(&host, &client_pin, Duration::ZERO, host_alpn)?;
        let listener = SessionListener::bind_paired(config, profile, || Ok(paired))?;
        Ok(Self {
            listener,
            endpoint,
            dial: Mutex::new(Some((opening, tls))),
        })
    }

    /// Spend this lab's only opening, including on cancellation or failure.
    pub async fn pair(&self) -> Result<(HostConnection<'_>, ClientConnection), SessionFailure> {
        let (opening, tls) = self
            .dial
            .lock()
            .unwrap()
            .take()
            .ok_or(SessionFailure::Closed)?;
        tokio::try_join!(
            self.listener.accept(),
            ClientConnection::connect_endpoint(
                self.endpoint.clone(),
                memory::HOST,
                opening,
                tls,
                self.listener.control_idle,
            )
        )
    }

    /// Close both transports and wait for bounded endpoint drainage.
    pub async fn shutdown(&self) -> Result<(), SessionFailure> {
        self.dial.lock().unwrap().take();
        self.listener.paired.close(NORMAL_CLOSE.into(), b"shutdown");
        self.endpoint.close(NORMAL_CLOSE.into(), b"shutdown");
        timeout(INITIAL_DRAIN_LIMIT, async {
            tokio::join!(self.listener.paired.wait_idle(), self.endpoint.wait_idle());
        })
        .await
        .map_err(|_| SessionFailure::Timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PeerCertificate;
    use rustls::pki_types::CertificateDer;

    fn peer(link: &Connection, role: Role) -> Fingerprint {
        let chain = link
            .peer_identity()
            .unwrap()
            .downcast::<Vec<CertificateDer<'static>>>()
            .unwrap();
        let [leaf] = chain.as_slice() else {
            panic!("expected one authenticated leaf");
        };
        PeerCertificate::from_der(role, leaf).unwrap().fingerprint()
    }

    #[tokio::test(start_paused = true)]
    async fn authenticated_opening_is_single_use_and_shutdown_revokes_live_session() {
        let lab = InputLab::new().unwrap();
        let other = InputLab::new().unwrap();
        let ((host, client), (other_host, other_client)) =
            tokio::try_join!(lab.pair(), other.pair()).unwrap();
        assert_eq!(host.info(), client.info());
        assert_eq!(client.info().capabilities, CAP_VIDEO | CAP_INPUT);
        assert_eq!(client.info().generation, INITIAL_GENERATION);
        assert_ne!(client.info().session, other_client.info().session);
        assert_ne!(
            peer(&client.link.0, Role::Host),
            peer(&other_client.link.0, Role::Host)
        );
        assert_ne!(
            peer(&host.owner.link.0, Role::Client),
            peer(&other_host.owner.link.0, Role::Client)
        );
        assert!(client.input_scope().is_none());
        assert!(matches!(lab.pair().await, Err(SessionFailure::Closed)));
        lab.shutdown().await.unwrap();
        assert!(client.live_info().is_none());
        assert_eq!(other_client.live_info(), Some(other_host.info()));
        drop((host, other_host));
        client.shutdown().await.unwrap();
        other_client.shutdown().await.unwrap();
        other.shutdown().await.unwrap();
    }

    async fn dial(lab: &InputLab) -> Result<ClientConnection, SessionFailure> {
        let (opening, tls) = lab.dial.lock().unwrap().take().unwrap();
        ClientConnection::connect_endpoint(
            lab.endpoint.clone(),
            memory::HOST,
            opening,
            tls,
            lab.listener.control_idle,
        )
        .await
    }

    #[tokio::test(start_paused = true)]
    async fn lan_first_flight_can_outlast_control_io_without_granting_input() {
        for mode in [ControlIdle::Interactive, ControlIdle::ViewOnly] {
            let lab = InputLab::with_profile(mode).unwrap();
            let (host, client) = tokio::try_join!(
                async {
                    sleep(Duration::from_secs(3)).await;
                    lab.listener.accept().await
                },
                dial(&lab)
            )
            .unwrap();
            assert_eq!(client.info(), host.info());
            assert_eq!(Some(client.info().capabilities), mode.view_capabilities());
            assert!(client.input_scope().is_none());
            drop((host, client));
            lab.shutdown().await.unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn silent_lan_peer_expires_before_admission() {
        let lab = InputLab::new_interactive().unwrap();
        let start = Instant::now();
        assert!(matches!(
            dial(&lab).await,
            Err(SessionFailure::HandshakeTimeout)
        ));
        assert!((Duration::from_secs(9)..Duration::from_secs(11)).contains(&start.elapsed()));
        lab.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn client_cancellation_before_first_response_allows_listener_drain() {
        let lab = InputLab::new_interactive().unwrap();
        // Cancel at the old dial deadline. Unlike a QUIC idle timeout, this
        // sends an application close while the server still has no RTT.
        assert!(timeout(IO_LIMIT, dial(&lab)).await.is_err());
        sleep(Duration::from_secs(1)).await;
        assert!(matches!(
            lab.listener.accept().await,
            Err(SessionFailure::Connection(
                ConnectionError::ConnectionClosed(_)
            ))
        ));
        lab.listener.shutdown().await.unwrap();
        assert!(matches!(
            lab.listener.accept().await,
            Err(SessionFailure::Closed)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn authenticated_peer_silent_after_open_still_hits_control_limit() {
        let lab = InputLab::new_interactive().unwrap();
        let ((), result) = tokio::join!(
            async {
                let connection = lab.listener.paired.accept().await.unwrap().unwrap();
                let (_send, mut receive) = connection.accept_bi().await.unwrap();
                let (_, open) = read_control(&mut receive, ControlIdle::Standard)
                    .await
                    .unwrap();
                assert!(matches!(open, Control::Open { .. }));
                let start = Instant::now();
                connection.closed().await;
                assert!(start.elapsed() <= IO_LIMIT + Duration::from_millis(1));
            },
            dial(&lab)
        );
        assert!(matches!(result, Err(SessionFailure::Timeout)));
        lab.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_opening_spends_admission_and_both_endpoints_drain() {
        let lab = InputLab::new().unwrap();
        tokio::select! {
            biased;
            _ = lab.pair() => panic!("cannot authenticate before endpoint drivers run"),
            _ = std::future::ready(()) => {}
        }
        assert!(matches!(lab.pair().await, Err(SessionFailure::Closed)));
        lab.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_before_opening_retires_admission() {
        let lab = InputLab::new().unwrap();
        lab.shutdown().await.unwrap();
        assert!(matches!(lab.pair().await, Err(SessionFailure::Closed)));
    }
}
