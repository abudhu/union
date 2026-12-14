//! B2 session admission and control. No native effects are performed here.
use std::{
    future::pending,
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::{Mutex, MutexGuard},
    time::Duration,
};

use quinn::{Connection, ConnectionError, Endpoint, RecvStream, SendStream};
use tokio::{
    sync::{Mutex as AsyncMutex, mpsc, watch},
    time::{Instant, sleep_until, timeout},
};
use union_core::{
    lease::{HeldInput, LEASE_TIMEOUT_MS, LeaseError},
    session::{
        ClientOpening, ClientSession, ClientUpdate, GenerationChange, HANDSHAKE_SEQUENCE,
        HostAction, HostSession, OPEN_GENERATION, SessionError, SessionInfo, SessionToken,
    },
    wire::{
        Control, HEADER_LEN, Header, InstanceId, Kind, MAX_CONTROL_BODY, SendSequence, SessionId,
        WireError, decode_control, encode_control,
    },
};

use crate::{
    EnrolledPeer, Identity, ListenerBindError, PairedListener, Role, TlsConfigError, client_config,
    streams::DataStreams,
    tls::{provider, session_transport},
};

pub(crate) const IO_LIMIT: Duration = Duration::from_secs(2);
const CONTROL_IDLE: Duration = Duration::from_secs(15);
const NORMAL_CLOSE: u32 = 0;
const FAILED_CLOSE: u32 = 0x100;
const CONTROL_PRIORITY: i32 = 2;

/// The two instance IDs must come from trusted local pairing configuration.
#[derive(Clone, Copy)]
pub struct SessionConfig {
    pub local: InstanceId,
    pub expected_peer: InstanceId,
    pub capabilities: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Reject {
    Version = 0x101,
    Busy = 0x102,
    Instance = 0x103,
}

impl Reject {
    pub const fn code(self) -> u64 {
        self as u64
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SessionFailure {
    #[error("application admission rejected: {0:?}")]
    Rejected(Reject),
    #[error("session authority: {0:?}")]
    Authority(SessionError),
    #[error("control framing: {0:?}")]
    Wire(WireError),
    #[error("control stream ended")]
    EndOfControl,
    #[error("session operation deadline")]
    Timeout,
    #[error("session listener is closed")]
    Closed,
    #[error("another local accept is already in progress")]
    AcceptInProgress,
    #[error("local host command queue is full")]
    CommandPending,
    #[error("localhost IPv4 required")]
    NotLoopback,
    #[error("could not generate session ID")]
    Random,
    #[error(transparent)]
    Bind(#[from] ListenerBindError),
    #[error(transparent)]
    Tls(#[from] TlsConfigError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Connect(#[from] quinn::ConnectError),
    #[error(transparent)]
    Connection(ConnectionError),
    #[error(transparent)]
    Read(quinn::ReadError),
    #[error(transparent)]
    Write(quinn::WriteError),
    #[error(transparent)]
    Stream(#[from] quinn::ClosedStream),
}

impl From<SessionError> for SessionFailure {
    fn from(error: SessionError) -> Self {
        match error {
            SessionError::AlreadyAdmitted => Self::Rejected(Reject::Busy),
            SessionError::WrongInstance => Self::Rejected(Reject::Instance),
            SessionError::Wire(error) => error.into(),
            _ => Self::Authority(error),
        }
    }
}
impl From<WireError> for SessionFailure {
    fn from(error: WireError) -> Self {
        match error {
            WireError::UnsupportedVersion => Self::Rejected(Reject::Version),
            _ => Self::Wire(error),
        }
    }
}
impl From<ConnectionError> for SessionFailure {
    fn from(error: ConnectionError) -> Self {
        if let ConnectionError::ApplicationClosed(close) = &error {
            for rejection in [Reject::Version, Reject::Busy, Reject::Instance] {
                if close.error_code.into_inner() == rejection.code() {
                    return Self::Rejected(rejection);
                }
            }
        }
        Self::Connection(error)
    }
}
impl From<quinn::ReadError> for SessionFailure {
    fn from(error: quinn::ReadError) -> Self {
        match error {
            quinn::ReadError::ConnectionLost(error) => error.into(),
            _ => Self::Read(error),
        }
    }
}
impl From<quinn::WriteError> for SessionFailure {
    fn from(error: quinn::WriteError) -> Self {
        match error {
            quinn::WriteError::ConnectionLost(error) => error.into(),
            _ => Self::Write(error),
        }
    }
}

struct HostState {
    authority: HostSession,
    // B2 never records a native effect. Preserve anything the ledger returns
    // anyway, and refuse a replacement session while cleanup remains owned.
    cleanup: Vec<HeldInput>,
}

/// Owns the sole host arbiter and its private B1 listener.
pub struct SessionListener {
    paired: PairedListener,
    state: Mutex<HostState>,
    accepting: AsyncMutex<()>,
}

impl SessionListener {
    pub fn bind_loopback(
        host: &Identity,
        client: &EnrolledPeer,
        config: SessionConfig,
    ) -> Result<Self, SessionFailure> {
        let authority = HostSession::new(config.local, config.expected_peer, config.capabilities)?;
        Ok(Self {
            paired: PairedListener::bind_session_loopback(host, client)?,
            state: Mutex::new(HostState {
                authority,
                cleanup: Vec::new(),
            }),
            accepting: AsyncMutex::new(()),
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.paired.local_addr()
    }

    fn state(&self) -> MutexGuard<'_, HostState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Transfer custody of any retained cleanup to the local driver. B2
    /// cannot produce native releases; this method never performs them.
    #[must_use = "retain any unhandled releases until applied"]
    pub fn take_cleanup(&mut self) -> Vec<HeldInput> {
        std::mem::take(&mut self.state().cleanup)
    }

    /// Close transport and drain the B1 endpoint driver (bounded). Each
    /// accepted host connection drains its own application state on run exit
    /// or Drop. A closed listener cannot admit further sessions.
    pub async fn shutdown(&self) -> Result<(), SessionFailure> {
        self.paired.close(NORMAL_CLOSE.into(), b"shutdown");
        timeout(IO_LIMIT, self.paired.wait_idle())
            .await
            .map_err(|_| SessionFailure::Timeout)
    }

    /// Wait for one authenticated B1 attempt and perform the application handshake.
    /// No pending connection or unauthenticated endpoint escapes this method.
    pub async fn accept(&self) -> Result<HostConnection<'_>, SessionFailure> {
        let _accepting = self
            .accepting
            .try_lock()
            .map_err(|_| SessionFailure::AcceptInProgress)?;
        let connection = timeout(CONTROL_IDLE, self.paired.accept())
            .await
            .map_err(|_| SessionFailure::Timeout)?
            .ok_or(SessionFailure::Closed)??;
        let mut owner = HostOwner {
            listener: self,
            link: Link(connection),
            token: None,
        };
        let opening = async {
            let (mut send, mut receive) = owner.link.0.accept_bi().await?;
            send.set_priority(CONTROL_PRIORITY)?;
            let (header, open) = read_control(&mut receive).await?;
            let (info, welcome) = {
                let mut state = self.state();
                if !state.cleanup.is_empty() {
                    return Err(SessionFailure::Rejected(Reject::Busy));
                }
                let admission = state.authority.admit(&header, open, fresh_session_id()?)?;
                owner.token = Some(admission.token);
                (state.authority.info(admission.token)?, admission.welcome)
            };
            send.write_all(
                EncodedControl::new(info.generation, HANDSHAKE_SEQUENCE, welcome)?.as_slice(),
            )
            .await?;
            // Catch a peer shutdown already visible when the local write completes.
            if let Some(error) = owner.link.0.close_reason() {
                return Err(error.into());
            }
            Ok((send, receive, info))
        };
        let (send, receive, info) = match timeout(IO_LIMIT, opening)
            .await
            .map_err(|_| SessionFailure::Timeout)
            .and_then(|result| result)
        {
            Ok(streams) => streams,
            Err(error) => {
                owner.link.fail(&error);
                return Err(error);
            }
        };
        let (status, _) = watch::channel(HostStatus {
            info,
            lease_id: None,
            heartbeats: 0,
            last_ignored: None,
        });
        let (advance, commands) = mpsc::channel(1);
        let data = DataStreams::new(&owner.link.0, Role::Host, info);
        Ok(HostConnection {
            owner,
            control: Some(ControlStreams { send, receive }),
            data,
            runtime: HostRuntime {
                status,
                clock: Instant::now(),
                deadline: None,
                sequence: SendSequence::new(1),
            },
            advance,
            commands,
        })
    }
}

fn fresh_session_id() -> Result<SessionId, SessionFailure> {
    let mut id = [0; 16];
    provider()
        .secure_random
        .fill(&mut id)
        .map_err(|_| SessionFailure::Random)?;
    if id == [0; 16] {
        return Err(SessionFailure::Random);
    }
    Ok(id)
}

struct Link(Connection);
impl Link {
    fn fail(&self, failure: &SessionFailure) {
        let code = match failure {
            SessionFailure::Rejected(reject) => *reject as u32,
            _ => FAILED_CLOSE,
        };
        self.0.close(code.into(), b"session rejected or retired");
    }
}
impl Drop for Link {
    fn drop(&mut self) {
        self.0.close(NORMAL_CLOSE.into(), b"session ended");
    }
}

struct HostOwner<'a> {
    listener: &'a SessionListener,
    link: Link,
    token: Option<SessionToken>,
}
impl HostOwner<'_> {
    fn token(&self) -> SessionToken {
        self.token.expect("admitted connection owns its token")
    }

    fn release(&mut self) {
        if let Some(token) = self.token.take() {
            let mut state = self.listener.state();
            let cleanup = state
                .authority
                .disconnect(token)
                .expect("owned admission token");
            state.cleanup.extend(cleanup);
        }
    }
}

impl Drop for HostOwner<'_> {
    fn drop(&mut self) {
        // Also covers a dropped accept future: the incomplete handshake owns
        // its control streams inside the opening future, and has no data owner.
        self.link.0.close(NORMAL_CLOSE.into(), b"session ended");
        self.release();
    }
}

struct ControlStreams {
    send: SendStream,
    receive: RecvStream,
}

#[derive(Clone, Copy, Debug)]
pub struct HostStatus {
    pub info: SessionInfo,
    pub lease_id: Option<u64>,
    /// Counts only successful core heartbeat renewals, not queued/written packets.
    pub heartbeats: u64,
    pub last_ignored: Option<SessionError>,
}

#[derive(Clone)]
pub struct HostControl {
    data: DataStreams,
    advance: mpsc::Sender<()>,
    status: watch::Receiver<HostStatus>,
}
impl HostControl {
    pub fn advance_generation(&self) -> Result<(), SessionFailure> {
        self.data
            .with_live(|| self.advance.try_send(()))
            .ok_or(SessionFailure::Closed)?
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(()) => SessionFailure::CommandPending,
                mpsc::error::TrySendError::Closed(()) => SessionFailure::Closed,
            })
    }
    pub fn status(&self) -> HostObservation {
        HostObservation(self.status.clone())
    }
}

/// One latest status, not a queue. Never holds a watch read lock in caller code.
pub struct HostObservation(watch::Receiver<HostStatus>);
impl HostObservation {
    pub fn snapshot(&mut self) -> HostStatus {
        *self.0.borrow_and_update()
    }

    pub async fn changed(&mut self) -> Result<HostStatus, watch::error::RecvError> {
        self.0.changed().await?;
        Ok(self.snapshot())
    }

    pub async fn wait_for(
        &mut self,
        mut check: impl FnMut(&HostStatus) -> bool,
    ) -> Result<HostStatus, watch::error::RecvError> {
        loop {
            let snapshot = self.snapshot();
            if check(&snapshot) {
                return Ok(snapshot);
            }
            self.0.changed().await?;
        }
    }
}

/// Drive on the caller's task. The control future is scoped to `run`; all
/// data I/O is owned by this connection and synchronously drained on exit or
/// cancellation, before returning its admission token to the listener.
pub struct HostConnection<'a> {
    owner: HostOwner<'a>,
    data: DataStreams,
    control: Option<ControlStreams>,
    runtime: HostRuntime,
    advance: mpsc::Sender<()>,
    commands: mpsc::Receiver<()>,
}
impl Drop for HostConnection<'_> {
    fn drop(&mut self) {
        self.retire(None);
    }
}

impl HostConnection<'_> {
    pub fn info(&self) -> SessionInfo {
        self.runtime.status.borrow().info
    }
    pub fn data(&self) -> DataStreams {
        self.data.clone()
    }
    pub fn control(&self) -> HostControl {
        HostControl {
            data: self.data.clone(),
            advance: self.advance.clone(),
            status: self.runtime.status.subscribe(),
        }
    }

    pub async fn run(mut self) -> Result<(), SessionFailure> {
        let result = match self.drive().await {
            Err(ref failure) if is_normal_end(failure) => Ok(()),
            result => result,
        };
        self.retire(result.as_ref().err());
        result
    }

    fn retire(&mut self, failure: Option<&SessionFailure>) {
        if self.control.is_none() {
            return;
        }
        self.data.retire(|| {
            self.commands.close();
            self.runtime.clear_lease();
        });
        close_link(&self.owner.link, failure);
        drop(self.control.take());
        self.owner.release();
    }

    async fn drive(&mut self) -> Result<(), SessionFailure> {
        let streams = self.control.as_mut().expect("run owns control streams");
        loop {
            // Reuse the identical read across local commands and watchdog ticks:
            // dropping and restarting it would interpret a frame suffix as a header.
            let read = read_control(&mut streams.receive);
            tokio::pin!(read);
            let (header, control) = loop {
                tokio::select! {
                    biased;
                    error = self.owner.link.0.closed() => return Err(error.into()),
                    () = wait_deadline(self.runtime.deadline) => self.runtime.watchdog(&self.owner)?,
                    event = async {
                        // Local requests and peer frames share service fairly;
                        // close and the watchdog retain priority over both.
                        tokio::select! {
                            command = self.commands.recv() => command.map(|()| None).ok_or(SessionFailure::Closed),
                            frame = &mut read => frame.map(Some),
                        }
                    } => match event? {
                        Some(frame) => break frame,
                        None => self.runtime.advance(&self.owner, &self.data, &mut streams.send).await?,
                    },
                }
            };
            if let Some(ack) = self.runtime.receive(&self.owner, header, control)? {
                self.runtime
                    .send(&self.owner, &mut streams.send, header.generation, ack)
                    .await?;
            }
        }
    }
}

struct HostRuntime {
    status: watch::Sender<HostStatus>,
    clock: Instant,
    deadline: Option<Instant>,
    sequence: SendSequence,
}
impl HostRuntime {
    fn now_ms(&self) -> Result<u64, SessionFailure> {
        self.clock
            .elapsed()
            .as_millis()
            .try_into()
            .map_err(|_| SessionError::Lease(LeaseError::TimeOverflow).into())
    }
    fn renew_at(&mut self, now: u64) -> Result<(), SessionFailure> {
        let ms = now
            .checked_add(LEASE_TIMEOUT_MS)
            .ok_or(SessionError::Lease(LeaseError::TimeOverflow))?;
        self.deadline = Some(
            self.clock
                .checked_add(Duration::from_millis(ms))
                .ok_or(SessionError::Lease(LeaseError::TimeOverflow))?,
        );
        Ok(())
    }
    fn clear_lease(&mut self) {
        self.deadline = None;
        self.status
            .send_if_modified(|status| status.lease_id.take().is_some());
    }
    fn watchdog(&mut self, owner: &HostOwner<'_>) -> Result<(), SessionFailure> {
        let mut state = owner.listener.state();
        let cleanup = state.authority.watchdog(owner.token(), self.now_ms()?)?;
        state.cleanup.extend(cleanup);
        self.clear_lease();
        Ok(())
    }
    fn receive(
        &mut self,
        owner: &HostOwner<'_>,
        header: Header,
        control: Control,
    ) -> Result<Option<Control>, SessionFailure> {
        let now = self.now_ms()?;
        let mut state = owner.listener.state();
        let action = state
            .authority
            .receive(owner.token(), &header, control, now);
        match action {
            Ok(HostAction::Acquire(pending)) => {
                // Advertising CAP_INPUT is local approval for a B2 lease only.
                // This slice does not run any native input callbacks.
                if !state.cleanup.is_empty() {
                    return Err(SessionFailure::Rejected(Reject::Busy));
                }
                let ack = state.authority.grant(pending, now)?;
                let Control::AcquireAck { lease_id, .. } = ack else {
                    unreachable!("grant always returns AcquireAck");
                };
                self.renew_at(now)?;
                self.status
                    .send_modify(|status| status.lease_id = Some(lease_id));
                Ok(Some(ack))
            }
            Ok(HostAction::None) => {
                if matches!(control, Control::Heartbeat { .. }) {
                    self.renew_at(now)?;
                    let count = self
                        .status
                        .borrow()
                        .heartbeats
                        .checked_add(1)
                        .ok_or(WireError::SequenceExhausted)?;
                    self.status.send_modify(|status| status.heartbeats = count);
                }
                Ok(None)
            }
            Ok(HostAction::Input(_permit)) => Ok(None), // no native callback in B2
            Ok(HostAction::Cleanup(cleanup)) => {
                state.cleanup.extend(cleanup);
                self.clear_lease();
                Ok(None)
            }
            Err(error) if ignorable(error) => {
                if matches!(
                    error,
                    SessionError::Lease(LeaseError::Expired | LeaseError::Dead)
                ) {
                    let cleanup = state.authority.watchdog(owner.token(), now)?;
                    state.cleanup.extend(cleanup);
                    self.clear_lease();
                }
                self.status
                    .send_modify(|status| status.last_ignored = Some(error));
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn advance(
        &mut self,
        owner: &HostOwner<'_>,
        data: &DataStreams,
        send: &mut SendStream,
    ) -> Result<(), SessionFailure> {
        // Do not call core's exhausting transition: it would free the owner
        // immediately. The ordinary retirement barrier transfers its cleanup.
        let next = owner
            .listener
            .state()
            .authority
            .info(owner.token())?
            .generation
            .checked_add(1)
            .ok_or(WireError::SequenceExhausted)?;
        data.fence_generation(next);
        let (previous, notice, info) = {
            let mut state = owner.listener.state();
            match state.authority.advance_generation(owner.token())? {
                GenerationChange::Advanced {
                    previous,
                    notice,
                    cleanup,
                } => {
                    state.cleanup.extend(cleanup);
                    (previous, notice, state.authority.info(owner.token())?)
                }
                GenerationChange::Exhausted { .. } => {
                    unreachable!("checked generation before advancing")
                }
            }
        };
        self.clear_lease();
        self.send(owner, send, previous, notice).await?;
        self.sequence = SendSequence::new(0);
        data.publish_generation(info.generation, || {
            self.status.send_modify(|status| status.info = info)
        });
        Ok(())
    }

    async fn send(
        &mut self,
        owner: &HostOwner<'_>,
        send: &mut SendStream,
        generation: u64,
        message: Control,
    ) -> Result<(), SessionFailure> {
        let frame = EncodedControl::new(generation, self.sequence.reserve()?, message)?;
        let write = timeout(IO_LIMIT, send.write_all(frame.as_slice()));
        tokio::pin!(write);
        loop {
            tokio::select! {
                biased;
                () = wait_deadline(self.deadline) => self.watchdog(owner)?,
                result = &mut write => return Ok(result.map_err(|_| SessionFailure::Timeout)??),
            }
        }
    }
}

fn ignorable(error: SessionError) -> bool {
    matches!(
        error,
        SessionError::Wire(WireError::WrongGeneration | WireError::StaleSequence)
            | SessionError::WrongSession
            | SessionError::CapabilityDenied
            | SessionError::WrongDirection
            | SessionError::WrongRequest
            | SessionError::StaleRequest
            | SessionError::NoLease
            | SessionError::InputBusy
            | SessionError::DeferredControl
            | SessionError::Lease(LeaseError::WrongId | LeaseError::Expired | LeaseError::Dead)
    )
}

async fn wait_deadline(deadline: Option<Instant>) {
    let Some(deadline) = deadline else {
        return pending().await;
    };
    let timer = sleep_until(deadline);
    tokio::pin!(timer);
    std::future::poll_fn(|cx| {
        // If another branch wakes us at the deadline, do not depend on a
        // later timer-wheel turn to observe the monotonic expiry.
        if Instant::now() >= deadline {
            std::task::Poll::Ready(())
        } else {
            timer.as_mut().poll(cx)
        }
    })
    .await
}

fn is_normal_end(error: &SessionFailure) -> bool {
    match error {
        SessionFailure::Connection(ConnectionError::ApplicationClosed(close)) => {
            close.error_code.into_inner() == u64::from(NORMAL_CLOSE)
        }
        SessionFailure::Connection(ConnectionError::LocallyClosed) => true,
        _ => false,
    }
}

/// The local driver explicitly orders focus commands, reads updates, and schedules
/// lease heartbeats. No heartbeat can be sent without the current verified lease.
pub struct ClientConnection {
    link: Link,
    endpoint: Endpoint,
    data: DataStreams,
    core: ClientSession,
    control: Option<ControlStreams>,
    sequence: SendSequence,
}
impl ClientConnection {
    pub async fn connect(
        addr: SocketAddr,
        identity: &Identity,
        pin: &EnrolledPeer,
        config: SessionConfig,
    ) -> Result<Self, SessionFailure> {
        let SocketAddr::V4(addr_v4) = addr else {
            return Err(SessionFailure::NotLoopback);
        };
        if *addr_v4.ip() != Ipv4Addr::LOCALHOST {
            return Err(SessionFailure::NotLoopback);
        }
        let opening = ClientOpening::new(config.local, config.expected_peer, config.capabilities)?;
        let mut tls = client_config(identity, pin)?;
        tls.transport_config(session_transport(Role::Client));
        let endpoint = Endpoint::client(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))?;
        let connect = endpoint.connect_with(tls, addr, Role::Host.dns_name())?;
        let link = Link(
            timeout(IO_LIMIT, connect)
                .await
                .map_err(|_| SessionFailure::Timeout)??,
        );
        let (send, receive, core) = timeout(IO_LIMIT, async {
            let (mut send, mut receive) = link.0.open_bi().await?;
            send.set_priority(CONTROL_PRIORITY)?;
            send.write_all(
                EncodedControl::new(OPEN_GENERATION, HANDSHAKE_SEQUENCE, opening.open())?
                    .as_slice(),
            )
            .await?;
            let (header, welcome) = read_control(&mut receive).await?;
            let core = opening.accept(&header, welcome)?;
            Ok::<_, SessionFailure>((send, receive, core))
        })
        .await
        .map_err(|_| SessionFailure::Timeout)??;
        let data = DataStreams::new(&link.0, Role::Client, core.info());
        Ok(Self {
            link,
            endpoint,
            data,
            core,
            control: Some(ControlStreams { send, receive }),
            sequence: SendSequence::new(0),
        })
    }

    pub fn info(&self) -> SessionInfo {
        self.core.info()
    }
    pub fn data(&self) -> DataStreams {
        self.data.clone()
    }
    pub fn lease_id(&self) -> Option<u64> {
        self.data.with_live(|| self.core.lease_id()).flatten()
    }

    pub async fn enter_focus(&mut self) -> Result<(), SessionFailure> {
        self.check_live()?;
        let message = match self.core.enter_focus() {
            Ok(message) => message,
            Err(error) => {
                let failure = error.into();
                if !ignorable(error) {
                    self.retire(Some(&failure));
                }
                return Err(failure);
            }
        };
        self.send(message).await
    }
    pub async fn leave_focus(&mut self) -> Result<(), SessionFailure> {
        self.check_live()?;
        if let Some(message) = self.core.leave_focus() {
            self.send(message).await?;
        }
        Ok(())
    }
    pub async fn heartbeat(&mut self) -> Result<(), SessionFailure> {
        self.check_live()?;
        let lease_id = self.core.lease_id().ok_or(SessionError::NoLease)?;
        self.send(Control::Heartbeat {
            session: self.core.info().session,
            lease_id,
        })
        .await
    }
    fn check_live(&mut self) -> Result<(), SessionFailure> {
        if !self.data.is_live() {
            self.retire(None);
            return Err(SessionFailure::Closed);
        }
        Ok(())
    }

    async fn send(&mut self, message: Control) -> Result<(), SessionFailure> {
        let mut operation = ClientOperation::new(&self.link, &self.data, &mut self.control);
        let bytes = EncodedControl::new(
            self.core.info().generation,
            self.sequence.reserve()?,
            message,
        )?;
        timeout(
            IO_LIMIT,
            operation.control().send.write_all(bytes.as_slice()),
        )
        .await
        .map_err(|_| SessionFailure::Timeout)??;
        operation.complete = true;
        Ok(())
    }

    /// A scheduler may cancel an idle read to perform local work. Once a
    /// frame starts, dropping the read retires the connection; otherwise pin
    /// and resume that same future rather than interpreting a frame suffix.
    pub async fn receive(&mut self) -> Result<ClientUpdate, SessionFailure> {
        self.check_live()?;
        let mut bytes = [0; HEADER_LEN];
        let control = self
            .control
            .as_mut()
            .expect("live client owns control streams");
        if let Err(failure) = read_first(&mut control.receive, &mut bytes[0]).await {
            self.retire(Some(&failure));
            return Err(failure);
        }
        let mut operation = ClientOperation::new(&self.link, &self.data, &mut self.control);
        let (header, message) = read_control_tail(&mut operation.control().receive, bytes).await?;
        let update = match self.core.receive(&header, message) {
            Ok(update) => update,
            Err(error) if ignorable(error) => ClientUpdate::Ignored,
            Err(error) => return Err(error.into()),
        };
        if update == ClientUpdate::GenerationChanged {
            self.sequence = SendSequence::new(0);
            self.data
                .publish_generation(self.core.info().generation, || {});
        }
        operation.complete = true;
        Ok(update)
    }

    pub async fn shutdown(mut self) -> Result<(), SessionFailure> {
        self.retire(None);
        timeout(IO_LIMIT, self.endpoint.wait_idle())
            .await
            .map_err(|_| SessionFailure::Timeout)
    }

    fn retire(&mut self, failure: Option<&SessionFailure>) {
        if self.control.is_some() {
            self.data.retire(|| {});
            close_link(&self.link, failure);
            drop(self.control.take());
        }
    }
}

impl Drop for ClientConnection {
    fn drop(&mut self) {
        self.retire(None);
    }
}

fn close_link(link: &Link, failure: Option<&SessionFailure>) {
    if let Some(failure) = failure {
        link.fail(failure);
    } else {
        link.0.close(NORMAL_CLOSE.into(), b"session ended");
    }
}

struct ClientOperation<'a> {
    link: &'a Link,
    data: &'a DataStreams,
    streams: &'a mut Option<ControlStreams>,
    complete: bool,
}
impl<'a> ClientOperation<'a> {
    fn new(link: &'a Link, data: &'a DataStreams, streams: &'a mut Option<ControlStreams>) -> Self {
        Self {
            link,
            data,
            streams,
            complete: false,
        }
    }

    fn control(&mut self) -> &mut ControlStreams {
        self.streams
            .as_mut()
            .expect("live client owns control streams")
    }
}

impl Drop for ClientOperation<'_> {
    fn drop(&mut self) {
        if !self.complete {
            self.data.retire(|| {});
            self.link
                .0
                .close(FAILED_CLOSE.into(), b"control frame interrupted");
            drop(self.streams.take());
        }
    }
}

struct EncodedControl {
    bytes: [u8; HEADER_LEN + MAX_CONTROL_BODY],
    len: usize,
}
impl EncodedControl {
    fn new(generation: u64, sequence: u64, control: Control) -> Result<Self, SessionFailure> {
        let mut bytes = [0; HEADER_LEN + MAX_CONTROL_BODY];
        let len = encode_control(&control, &mut bytes[HEADER_LEN..])?.len();
        let header = Header::new(Kind::Control, generation, sequence, len as u32)?;
        bytes[..HEADER_LEN].copy_from_slice(&header.encode()?);
        Ok(Self {
            bytes,
            len: HEADER_LEN + len,
        })
    }
    fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

async fn read_control(stream: &mut RecvStream) -> Result<(Header, Control), SessionFailure> {
    let mut bytes = [0; HEADER_LEN];
    read_first(stream, &mut bytes[0]).await?;
    read_control_tail(stream, bytes).await
}

async fn read_control_tail(
    stream: &mut RecvStream,
    mut bytes: [u8; HEADER_LEN],
) -> Result<(Header, Control), SessionFailure> {
    timeout(IO_LIMIT, async {
        fill(stream, &mut bytes[1..]).await?;
        let header = Header::decode(&bytes)?;
        if header.kind != Kind::Control {
            return Err(WireError::WrongKind.into());
        }
        let len = header.payload_len as usize;
        if len > MAX_CONTROL_BODY {
            return Err(WireError::PayloadTooLarge.into());
        }
        let mut body = [0; MAX_CONTROL_BODY];
        fill(stream, &mut body[..len]).await?;
        Ok((header, decode_control(&header, &body[..len])?))
    })
    .await
    .map_err(|_| SessionFailure::Timeout)?
}
// Quinn's single `read` is cancel-safe before returning a received byte.
async fn read_first(stream: &mut RecvStream, byte: &mut u8) -> Result<(), SessionFailure> {
    match timeout(CONTROL_IDLE, stream.read(std::slice::from_mut(byte))).await {
        Ok(Ok(Some(_))) => Ok(()),
        Ok(Ok(None)) => Err(SessionFailure::EndOfControl),
        Ok(Err(error)) => Err(error.into()),
        Err(_) => Err(SessionFailure::Timeout),
    }
}
async fn fill(stream: &mut RecvStream, bytes: &mut [u8]) -> Result<(), SessionFailure> {
    match stream.read_exact(bytes).await {
        Ok(()) => Ok(()),
        Err(quinn::ReadExactError::FinishedEarly(_)) => Err(SessionFailure::EndOfControl),
        Err(quinn::ReadExactError::ReadError(error)) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DataKind, PeerCertificate, StreamFailure};
    use std::{future::poll_fn, task::Poll};
    use union_core::{
        lease::MouseButton,
        session::InputEvent,
        wire::{CAP_BULK, CAP_INPUT},
    };

    fn pin(id: &Identity) -> EnrolledPeer {
        let cert = id.public_peer();
        PeerCertificate::import(cert.role(), &cert.export())
            .unwrap()
            .confirm(cert.fingerprint())
            .unwrap()
    }

    #[tokio::test]
    async fn watchdog_owns_synthetic_cleanup_at_exact_manually_advanced_deadline() {
        let host_id = Identity::generate(Role::Host).unwrap();
        let client_id = Identity::generate(Role::Client).unwrap();
        let mut listener = SessionListener::bind_loopback(
            &host_id,
            &pin(&client_id),
            SessionConfig {
                local: [1; 16],
                expected_peer: [2; 16],
                capabilities: CAP_INPUT | CAP_BULK,
            },
        )
        .unwrap();
        let host_pin = pin(&host_id);
        // Network setup uses real time; only the idle authority worker runs
        // with paused Tokio time and a synthetic held-input receipt.
        let (host, client) = timeout(Duration::from_secs(5), async {
            tokio::join!(
                listener.accept(),
                ClientConnection::connect(
                    listener.local_addr().unwrap(),
                    &client_id,
                    &host_pin,
                    SessionConfig {
                        local: [2; 16],
                        expected_peer: [1; 16],
                        capabilities: CAP_INPUT | CAP_BULK
                    }
                )
            )
        })
        .await
        .unwrap();
        let mut host = host.unwrap();
        let client = client.unwrap();
        let data = host.data();
        let mut writer = client.data().open(DataKind::Bulk).await.unwrap();
        writer
            .send(b"ordinary data before cancellation")
            .await
            .unwrap();
        let mut reader = data.accept().await.unwrap();
        assert_eq!(
            reader.receive().await.unwrap().unwrap().bytes,
            b"ordinary data before cancellation"
        );
        let read = reader.receive();
        tokio::pin!(read);
        poll_fn(|cx| {
            assert!(read.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        tokio::time::pause();
        let origin = Instant::now();
        host.runtime.clock = origin;
        let session = host.info().session;
        let frame = |sequence, message| {
            let encoded = EncodedControl::new(1, sequence, message).unwrap();
            Header::decode(&encoded.as_slice()[..HEADER_LEN]).unwrap()
        };
        let acquire = Control::Acquire {
            session,
            request_id: 1,
        };
        let ack = host
            .runtime
            .receive(&host.owner, frame(0, acquire), acquire)
            .unwrap()
            .unwrap();
        let Control::AcquireAck { lease_id, .. } = ack else {
            panic!("expected a lease")
        };
        let input = HeldInput::Button(MouseButton::Left);
        let down = Control::Button {
            session,
            lease_id,
            button: MouseButton::Left,
            pressed: true,
        };
        {
            let mut state = listener.state();
            let action = state
                .authority
                .receive(host.owner.token(), &frame(1, down), down, 0)
                .unwrap();
            let HostAction::Input(permit) = action else {
                panic!("expected permit")
            };
            assert_eq!(permit.event(), InputEvent::Down(input));
            // Synthetic test receipt only: no callback/native event. Exercise
            // core's actual permit and ledger so a real cleanup owner is needed.
            permit.record_injected().unwrap();
        }
        let mut status = host.control().status();
        {
            let run = host.run();
            tokio::pin!(run);
            async fn poll_worker(mut run: std::pin::Pin<&mut impl Future>) {
                poll_fn(|cx| {
                    assert!(run.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
            }
            poll_worker(run.as_mut()).await;
            tokio::time::advance(Duration::from_millis(LEASE_TIMEOUT_MS - 1)).await;
            poll_worker(run.as_mut()).await;
            assert_eq!(status.snapshot().lease_id, Some(lease_id));
            assert!(listener.state().cleanup.is_empty());
            tokio::time::advance(Duration::from_millis(1)).await;
            // Let the runtime wake the timer without advancing the clock again.
            tokio::task::yield_now().await;
            poll_worker(run.as_mut()).await;
            assert_eq!(origin.elapsed(), Duration::from_millis(LEASE_TIMEOUT_MS));
            assert_eq!(status.snapshot().lease_id, None);
            assert_eq!(listener.state().cleanup, [input]);
        }
        // The pending application future has not been polled or dropped since
        // entering I/O. Retirement itself destroyed the registered read job.
        assert!(data.is_drained());
        assert!(matches!(read.await, Err(StreamFailure::Closed)));
        assert_eq!(listener.take_cleanup(), [input]);
        assert!(listener.take_cleanup().is_empty());
        assert!(status.changed().await.is_err());
        drop(client);
    }
}
