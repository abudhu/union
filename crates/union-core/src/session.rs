//! Pure application authority. The caller must complete mutual authentication
//! first and bind each expected instance to the paired peer out of band.

use crate::PROTOCOL_VERSION;
use crate::lease::{HeldInput, Lease, LeaseError};
use crate::wire::{
    CAP_INPUT, Control, Header, InstanceId, Kind, MAX_CONTROL_BODY, ReceiveOrder,
    SESSION_CAPABILITIES, SendSequence, SessionId, WireError,
};

pub const OPEN_GENERATION: u64 = 0;
pub const INITIAL_GENERATION: u64 = 1;
pub const HANDSHAKE_SEQUENCE: u64 = 0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionError {
    Wire(WireError),
    WrongInstance,
    WrongDirection,
    CapabilityDenied,
    AlreadyAdmitted,
    InvalidToken,
    WrongSession,
    InputBusy,
    DeferredControl,
    Lease(LeaseError),
    WrongRequest,
    StaleRequest,
    NoLease,
}

impl From<LeaseError> for SessionError {
    fn from(error: LeaseError) -> Self {
        Self::Lease(error)
    }
}

impl From<WireError> for SessionError {
    fn from(error: WireError) -> Self {
        Self::Wire(error)
    }
}

/// Snapshot for stream framing, not a local authority token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionInfo {
    pub session: SessionId,
    pub generation: u64,
    pub capabilities: u32,
}

impl SessionInfo {
    fn require_input(&self) -> Result<(), SessionError> {
        if self.capabilities & CAP_INPUT == 0 {
            return Err(SessionError::CapabilityDenied);
        }
        Ok(())
    }
}

/// Connection-local handle minted by the host. Never construct from wire data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionToken {
    session: SessionId,
    admission: u64,
}

#[derive(Debug)]
pub struct Admission {
    pub token: SessionToken,
    pub welcome: Control,
}

#[derive(Debug)]
struct PeerConfig {
    local: InstanceId,
    expected: InstanceId,
    capabilities: u32,
}

impl PeerConfig {
    fn new(
        local: InstanceId,
        expected: InstanceId,
        capabilities: u32,
    ) -> Result<Self, SessionError> {
        if local == [0; 16] || expected == [0; 16] || local == expected {
            return Err(SessionError::WrongInstance);
        }
        if capabilities & !SESSION_CAPABILITIES != 0 {
            return Err(SessionError::CapabilityDenied);
        }
        Ok(Self {
            local,
            expected,
            capabilities,
        })
    }

    fn check_peer(&self, instance: InstanceId) -> Result<(), SessionError> {
        if instance != self.expected {
            return Err(SessionError::WrongInstance);
        }
        Ok(())
    }
}

fn check_control_header(header: &Header, generation: u64) -> Result<(), WireError> {
    header.validate()?;
    if header.kind != Kind::Control {
        return Err(WireError::WrongKind);
    }
    if header.generation != generation {
        return Err(WireError::WrongGeneration);
    }
    if header.payload_len as usize > MAX_CONTROL_BODY {
        return Err(WireError::PayloadTooLarge);
    }
    Ok(())
}

fn handshake_order(header: &Header, generation: u64) -> Result<ReceiveOrder, WireError> {
    check_control_header(header, generation)?;
    if header.sequence != HANDSHAKE_SEQUENCE {
        return Err(WireError::StaleSequence);
    }
    let mut order = ReceiveOrder::new(Kind::Control, generation);
    order.accept(header)?;
    Ok(order)
}

fn validate_scoped(
    header: &Header,
    control: Control,
    expected: SessionInfo,
) -> Result<(), SessionError> {
    check_control_header(header, expected.generation)?;
    control.validate()?;
    let session = match control {
        Control::Hello { .. } | Control::Open { .. } => return Err(SessionError::WrongDirection),
        Control::Welcome { session, .. }
        | Control::Heartbeat { session, .. }
        | Control::Acquire { session, .. }
        | Control::AcquireAck { session, .. }
        | Control::Release { session, .. }
        | Control::Key { session, .. }
        | Control::Button { session, .. }
        | Control::Pointer { session, .. }
        | Control::Pause { session }
        | Control::CancelAcquire { session, .. }
        | Control::ClipboardOffer { session, .. }
        | Control::ClipboardAck { session, .. }
        | Control::TransferAuthorize { session, .. }
        | Control::DragState { session, .. }
        | Control::GenerationChanged { session, .. } => session,
    };
    if session != expected.session {
        return Err(SessionError::WrongSession);
    }
    Ok(())
}

/// Grant only this request, on the connection and display generation on which
/// it was accepted. This is a local value, never a deserialized token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingAcquire {
    token: SessionToken,
    generation: u64,
    request_id: u64,
}

#[derive(Debug)]
#[must_use = "handle pending acquisitions and retain any native releases until applied"]
pub enum HostAction<'a> {
    None,
    Acquire(PendingAcquire),
    Input(InputPermit<'a>),
    Cleanup(Vec<HeldInput>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputEvent {
    Down(HeldInput),
    Up(HeldInput),
    Pointer { x: i32, y: i32 },
}

/// Checked event, not an injection receipt. Use only inline, without an await
/// or reentry, then consume it on successful native injection. Dropping the
/// permit does not alter held-input membership.
#[derive(Debug)]
pub struct InputPermit<'a> {
    lease: &'a mut Lease,
    id: u64,
    now_ms: u64,
    event: InputEvent,
}

impl InputPermit<'_> {
    pub fn event(&self) -> InputEvent {
        self.event
    }

    pub fn record_injected(self) -> Result<(), LeaseError> {
        match self.event {
            InputEvent::Down(input) => {
                self.lease.press(self.id, self.now_ms, input)?;
            }
            InputEvent::Up(input) => {
                self.lease.release(self.id, self.now_ms, input)?;
            }
            InputEvent::Pointer { .. } => {}
        }
        Ok(())
    }
}

#[derive(Debug)]
struct ActiveLease {
    request_id: u64,
    id: u64,
    ledger: Lease,
}

#[derive(Debug)]
enum InputAuthority {
    Idle,
    Pending(u64),
    Active(ActiveLease),
}

#[derive(Debug)]
struct Owner {
    token: SessionToken,
    info: SessionInfo,
    order: ReceiveOrder,
    last_request_id: u64,
    lease_ids: SendSequence,
    // Per admission, independent of input authority and display generation.
    observed_now_ms: u64,
    input: InputAuthority,
}

impl Owner {
    fn observe_time(&mut self, now_ms: u64) -> Result<(), LeaseError> {
        if now_ms < self.observed_now_ms {
            return Err(LeaseError::ClockRegressed);
        }
        self.observed_now_ms = now_ms;
        Ok(())
    }

    // The caller must pass the same timestamp to the ledger immediately. The
    // ledger invalidates on time errors but retains the held inputs for cleanup.
    fn scoped_ledger(&mut self, id: u64, now_ms: u64) -> Result<&mut Lease, SessionError> {
        let InputAuthority::Active(lease) = &mut self.input else {
            return Err(SessionError::NoLease);
        };
        if lease.id != id {
            return Err(LeaseError::WrongId.into());
        }
        self.observed_now_ms = self.observed_now_ms.max(now_ms);
        Ok(&mut lease.ledger)
    }

    fn revoke(&mut self) -> Vec<HeldInput> {
        match std::mem::replace(&mut self.input, InputAuthority::Idle) {
            InputAuthority::Active(mut lease) => lease.ledger.release_all(),
            _ => Vec::new(),
        }
    }

    fn revoke_at(&mut self, now_ms: u64) -> Vec<HeldInput> {
        // A scoped cancellation or pause is safe even if time regressed.
        self.observed_now_ms = self.observed_now_ms.max(now_ms);
        self.revoke()
    }

    fn authorize_input(
        &mut self,
        id: u64,
        event: InputEvent,
        now_ms: u64,
    ) -> Result<HostAction<'_>, SessionError> {
        let lease = self.scoped_ledger(id, now_ms)?;
        lease.validate(id, now_ms)?;
        if matches!(event, InputEvent::Up(input) if !lease.is_held(input)) {
            return Ok(HostAction::None);
        }
        Ok(HostAction::Input(InputPermit {
            lease,
            id,
            now_ms,
            event,
        }))
    }
}

/// One arbiter per host. Serialize calls with the control worker and always
/// route each connection using its own locally retained token. The caller must
/// handle returned cleanup before injecting any new authorized input; keep
/// native failures for retry, not as entries in a successor lease.
#[derive(Debug)]
pub struct HostSession {
    config: PeerConfig,
    admissions: SendSequence,
    owner: Option<Owner>,
}

impl HostSession {
    pub fn new(
        local: InstanceId,
        expected_client: InstanceId,
        supported: u32,
    ) -> Result<Self, SessionError> {
        Ok(Self {
            config: PeerConfig::new(local, expected_client, supported)?,
            admissions: SendSequence::new(1),
            owner: None,
        })
    }

    /// After B1 authentication, consume the decoded Open frame and a fresh,
    /// unpredictable nonzero ID from the trusted local transport (never peer
    /// data; the caller owns uniqueness). Send Welcome at generation 1, seq 0.
    pub fn admit(
        &mut self,
        header: &Header,
        open: Control,
        fresh: SessionId,
    ) -> Result<Admission, SessionError> {
        if self.owner.is_some() {
            return Err(SessionError::AlreadyAdmitted);
        }
        handshake_order(header, OPEN_GENERATION)?;
        let Control::Open {
            instance,
            capabilities,
            ..
        } = open
        else {
            return Err(SessionError::WrongDirection);
        };
        open.validate()?;
        self.config.check_peer(instance)?;
        let capabilities = capabilities & self.config.capabilities;
        let welcome = Control::Welcome {
            version: PROTOCOL_VERSION,
            instance: self.config.local,
            session: fresh,
            capabilities,
        };
        welcome.validate()?;
        let token = SessionToken {
            session: fresh,
            admission: self.admissions.reserve()?,
        };
        self.owner = Some(Owner {
            token,
            info: SessionInfo {
                session: fresh,
                generation: INITIAL_GENERATION,
                capabilities,
            },
            order: ReceiveOrder::new(Kind::Control, INITIAL_GENERATION),
            last_request_id: 0,
            lease_ids: SendSequence::new(1),
            observed_now_ms: 0,
            input: InputAuthority::Idle,
        });
        Ok(Admission { token, welcome })
    }

    pub fn info(&self, token: SessionToken) -> Result<SessionInfo, SessionError> {
        Ok(self
            .owner
            .as_ref()
            .filter(|owner| owner.token == token)
            .ok_or(SessionError::InvalidToken)?
            .info)
    }

    fn owner_mut(&mut self, token: SessionToken) -> Result<&mut Owner, SessionError> {
        self.owner
            .as_mut()
            .filter(|owner| owner.token == token)
            .ok_or(SessionError::InvalidToken)
    }

    /// Use the token from this connection, not one looked up by the wire ID.
    /// Call with the decoded frame and trusted monotonic milliseconds. Scope,
    /// direction and capability rejection do not consume an order slot. Once
    /// those gates pass, a current frame consumes its slot even on lease or
    /// request rejection. Poll the watchdog after errors and independently of
    /// incoming traffic; rejection never discards the cleanup ledger. A fresh
    /// acquire that regresses time cancels pending authority but cannot affect
    /// an active lease. B2 Pause revokes only this connection's input.
    pub fn receive(
        &mut self,
        token: SessionToken,
        header: &Header,
        control: Control,
        now_ms: u64,
    ) -> Result<HostAction<'_>, SessionError> {
        let owner = self.owner_mut(token)?;
        validate_scoped(header, control, owner.info)?;
        match control {
            Control::Acquire { .. }
            | Control::CancelAcquire { .. }
            | Control::Pause { .. }
            | Control::Heartbeat { .. }
            | Control::Release { .. }
            | Control::Key { .. }
            | Control::Button { .. }
            | Control::Pointer { .. } => owner.info.require_input()?,
            Control::ClipboardOffer { .. }
            | Control::ClipboardAck { .. }
            | Control::TransferAuthorize { .. }
            | Control::DragState { .. } => return Err(SessionError::DeferredControl),
            _ => return Err(SessionError::WrongDirection),
        }
        owner.order.accept(header)?;
        match control {
            Control::Acquire { request_id, .. } => {
                if request_id <= owner.last_request_id {
                    return Err(SessionError::StaleRequest);
                }
                owner.last_request_id = request_id;
                if matches!(owner.input, InputAuthority::Active(_)) {
                    return Err(SessionError::InputBusy);
                }
                // This new request supersedes any pending one, even if its
                // local clock observation fails. No active ledger is owned here.
                owner.input = InputAuthority::Idle;
                owner.observe_time(now_ms)?;
                owner.input = InputAuthority::Pending(request_id);
                Ok(HostAction::Acquire(PendingAcquire {
                    token,
                    generation: owner.info.generation,
                    request_id,
                }))
            }
            Control::CancelAcquire { request_id, .. } => {
                let current = match &owner.input {
                    InputAuthority::Idle => return Err(SessionError::WrongRequest),
                    InputAuthority::Pending(id) => *id,
                    InputAuthority::Active(lease) => lease.request_id,
                };
                if current != request_id {
                    return Err(SessionError::WrongRequest);
                }
                Ok(HostAction::Cleanup(owner.revoke_at(now_ms)))
            }
            Control::Pause { .. } => Ok(HostAction::Cleanup(owner.revoke_at(now_ms))),
            Control::Heartbeat { lease_id, .. } => {
                owner
                    .scoped_ledger(lease_id, now_ms)?
                    .heartbeat(lease_id, now_ms)?;
                Ok(HostAction::None)
            }
            Control::Release { lease_id, .. } => {
                owner
                    .scoped_ledger(lease_id, now_ms)?
                    .validate(lease_id, now_ms)?;
                Ok(HostAction::Cleanup(owner.revoke()))
            }
            Control::Key {
                lease_id,
                key,
                pressed,
                ..
            } => owner.authorize_input(lease_id, input_edge(HeldInput::Key(key), pressed), now_ms),
            Control::Button {
                lease_id,
                button,
                pressed,
                ..
            } => owner.authorize_input(
                lease_id,
                input_edge(HeldInput::Button(button), pressed),
                now_ms,
            ),
            Control::Pointer { lease_id, x, y, .. } => {
                owner.authorize_input(lease_id, InputEvent::Pointer { x, y }, now_ms)
            }
            _ => Err(SessionError::WrongDirection),
        }
    }

    /// Complete a locally approved acquire. Cancellation, replacement, a
    /// generation change or disconnect makes the pending handle stale. A
    /// current grant with regressed time cancels the request without minting an ID.
    pub fn grant(&mut self, pending: PendingAcquire, now_ms: u64) -> Result<Control, SessionError> {
        let owner = self.owner_mut(pending.token)?;
        if owner.info.generation != pending.generation {
            return Err(WireError::WrongGeneration.into());
        }
        let request_id = pending.request_id;
        if !matches!(owner.input, InputAuthority::Pending(id) if id == request_id) {
            return Err(SessionError::WrongRequest);
        }
        owner.input = InputAuthority::Idle;
        owner.observe_time(now_ms)?;
        let lease_id = owner.lease_ids.reserve()?;
        owner.input = InputAuthority::Active(ActiveLease {
            request_id,
            id: lease_id,
            ledger: Lease::new(lease_id, now_ms)?,
        });
        Ok(Control::AcquireAck {
            session: owner.info.session,
            request_id,
            lease_id,
        })
    }

    /// Observe time even while idle or pending. Clock regression cancels a
    /// pending acquire or transfers the active ledger for cleanup.
    #[must_use = "retain any returned native releases until they are applied"]
    pub fn watchdog(
        &mut self,
        token: SessionToken,
        now_ms: u64,
    ) -> Result<Vec<HeldInput>, SessionError> {
        let owner = self.owner_mut(token)?;
        if owner.observe_time(now_ms).is_err() {
            return Ok(owner.revoke());
        }
        if let InputAuthority::Active(lease) = &mut owner.input
            && lease.ledger.validate(lease.id, now_ms).is_err()
        {
            return Ok(owner.revoke());
        }
        Ok(Vec::new())
    }

    /// Only the local host may advance. Send the notice using the previous
    /// generation/order, then reset send order and start the new generation.
    /// If that announcement cannot be sent, close the connection.
    pub fn advance_generation(
        &mut self,
        token: SessionToken,
    ) -> Result<GenerationChange, SessionError> {
        let owner = self.owner_mut(token)?;
        let previous = owner.info.generation;
        let cleanup = owner.revoke();
        let Some(generation) = previous.checked_add(1) else {
            self.owner = None;
            return Ok(GenerationChange::Exhausted { cleanup });
        };
        owner.info.generation = generation;
        owner.order = ReceiveOrder::new(Kind::Control, generation);
        let notice = Control::GenerationChanged {
            session: owner.info.session,
            generation,
        };
        Ok(GenerationChange::Advanced {
            previous,
            notice,
            cleanup,
        })
    }

    #[must_use = "retain any returned native releases until they are applied"]
    pub fn disconnect(&mut self, token: SessionToken) -> Result<Vec<HeldInput>, SessionError> {
        let cleanup = self.owner_mut(token)?.revoke();
        self.owner = None;
        Ok(cleanup)
    }
}

/// Local geometry/encoder change. Retain the cleanup until native releases
/// complete; on exhaustion the connection is retired, never wrapped.
#[must_use = "handle the notice or retirement and retain all native releases"]
#[derive(Debug)]
pub enum GenerationChange {
    Advanced {
        previous: u64,
        notice: Control,
        cleanup: Vec<HeldInput>,
    },
    Exhausted {
        cleanup: Vec<HeldInput>,
    },
}

fn input_edge(input: HeldInput, pressed: bool) -> InputEvent {
    if pressed {
        InputEvent::Down(input)
    } else {
        InputEvent::Up(input)
    }
}

#[derive(Debug)]
pub struct ClientOpening(PeerConfig);

impl ClientOpening {
    pub fn new(
        local: InstanceId,
        expected_host: InstanceId,
        offered: u32,
    ) -> Result<Self, SessionError> {
        Ok(Self(PeerConfig::new(local, expected_host, offered)?))
    }

    /// Send with an Open header (generation 0, seq 0) after B1 authentication.
    pub fn open(&self) -> Control {
        Control::Open {
            version: PROTOCOL_VERSION,
            instance: self.0.local,
            capabilities: self.0.capabilities,
        }
    }

    pub fn accept(self, header: &Header, welcome: Control) -> Result<ClientSession, SessionError> {
        let order = handshake_order(header, INITIAL_GENERATION)?;
        let Control::Welcome {
            instance,
            session,
            capabilities,
            ..
        } = welcome
        else {
            return Err(SessionError::WrongDirection);
        };
        welcome.validate()?;
        self.0.check_peer(instance)?;
        if capabilities & !self.0.capabilities != 0 {
            return Err(SessionError::CapabilityDenied);
        }
        Ok(ClientSession {
            info: SessionInfo {
                session,
                generation: INITIAL_GENERATION,
                capabilities,
            },
            order,
            focus: Focus::Idle,
            issued_through: 0,
            issued_before_generation: 0,
            observed_lease_id: 0,
        })
    }
}

#[derive(Debug)]
pub struct ClientSession {
    info: SessionInfo,
    order: ReceiveOrder,
    focus: Focus,
    // Consecutive IDs make (issued_before_generation, issued_through] the
    // exact current-generation issuance range, even after leaving focus.
    issued_through: u64,
    issued_before_generation: u64,
    observed_lease_id: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum Focus {
    Idle,
    Pending(u64),
    Active(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientUpdate {
    Ignored,
    Acquired,
    GenerationChanged,
}

impl ClientSession {
    pub fn info(&self) -> SessionInfo {
        self.info
    }

    pub fn lease_id(&self) -> Option<u64> {
        match self.focus {
            Focus::Active(lease_id) => Some(lease_id),
            Focus::Idle | Focus::Pending(_) => None,
        }
    }

    pub fn enter_focus(&mut self) -> Result<Control, SessionError> {
        self.info.require_input()?;
        if self.focus != Focus::Idle {
            return Err(SessionError::InputBusy);
        }
        let request_id = self
            .issued_through
            .checked_add(1)
            .ok_or(WireError::SequenceExhausted)?;
        self.issued_through = request_id;
        self.focus = Focus::Pending(request_id);
        Ok(Control::Acquire {
            session: self.info.session,
            request_id,
        })
    }

    /// Also used for suspension. Clear local authority before attempting the
    /// send; enqueue the returned operation before any subsequent Acquire.
    #[must_use = "send the revocation on the current generation or close the connection"]
    pub fn leave_focus(&mut self) -> Option<Control> {
        let session = self.info.session;
        match std::mem::replace(&mut self.focus, Focus::Idle) {
            Focus::Idle => None,
            Focus::Pending(request_id) => Some(Control::CancelAcquire {
                session,
                request_id,
            }),
            Focus::Active(lease_id) => Some(Control::Release { session, lease_id }),
        }
    }

    /// Accept only a frame decoded from this session's authenticated control stream.
    pub fn receive(
        &mut self,
        header: &Header,
        control: Control,
    ) -> Result<ClientUpdate, SessionError> {
        validate_scoped(header, control, self.info)?;
        match control {
            Control::AcquireAck {
                request_id,
                lease_id,
                ..
            } => {
                self.info.require_input()?;
                self.order.accept(header)?;
                if request_id <= self.issued_before_generation
                    || request_id > self.issued_through
                    || lease_id <= self.observed_lease_id
                {
                    return Ok(ClientUpdate::Ignored);
                }
                // An eligible late acknowledgment retires the ID, not focus.
                self.observed_lease_id = lease_id;
                if self.focus != Focus::Pending(request_id) {
                    return Ok(ClientUpdate::Ignored);
                }
                self.focus = Focus::Active(lease_id);
                Ok(ClientUpdate::Acquired)
            }
            Control::GenerationChanged { generation, .. } => {
                if self.info.generation.checked_add(1) != Some(generation) {
                    return Err(WireError::WrongGeneration.into());
                }
                self.order.accept(header)?;
                self.info.generation = generation;
                self.order = ReceiveOrder::new(Kind::Control, generation);
                self.issued_before_generation = self.issued_through;
                self.focus = Focus::Idle;
                Ok(ClientUpdate::GenerationChanged)
            }
            Control::ClipboardOffer { .. }
            | Control::ClipboardAck { .. }
            | Control::TransferAuthorize { .. }
            | Control::DragState { .. } => Err(SessionError::DeferredControl),
            _ => Err(SessionError::WrongDirection),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: InstanceId = [1; 16];
    const CLIENT: InstanceId = [2; 16];
    const SESSION: SessionId = [3; 16];

    fn frame(generation: u64, sequence: u64, message: Control) -> Header {
        let mut out = [0; MAX_CONTROL_BODY];
        let len = crate::wire::encode_control(&message, &mut out)
            .unwrap()
            .len();
        Header::new(Kind::Control, generation, sequence, len as u32).unwrap()
    }

    fn pair() -> (HostSession, SessionToken, ClientSession) {
        let mut host = HostSession::new(HOST, CLIENT, CAP_INPUT).unwrap();
        let client = ClientOpening::new(CLIENT, HOST, CAP_INPUT).unwrap();
        let open = client.open();
        let admission = host
            .admit(
                &frame(OPEN_GENERATION, HANDSHAKE_SEQUENCE, open),
                open,
                SESSION,
            )
            .unwrap();
        let header = frame(INITIAL_GENERATION, HANDSHAKE_SEQUENCE, admission.welcome);
        let client = client.accept(&header, admission.welcome).unwrap();
        (host, admission.token, client)
    }

    #[test]
    fn final_request_and_lease_ids_are_used_at_most_once() {
        let (mut host, token, mut client) = pair();
        host.owner_mut(token).unwrap().lease_ids = SendSequence::new(u64::MAX);
        client.issued_through = u64::MAX - 1;
        let acquire = client.enter_focus().unwrap();
        assert_eq!(
            acquire,
            Control::Acquire {
                session: SESSION,
                request_id: u64::MAX
            }
        );
        assert!(client.leave_focus().is_some());
        assert_eq!(
            client.enter_focus(),
            Err(SessionError::Wire(WireError::SequenceExhausted))
        );

        let late = Control::AcquireAck {
            session: SESSION,
            request_id: u64::MAX,
            lease_id: u64::MAX,
        };
        assert_eq!(
            client.receive(&frame(INITIAL_GENERATION, 1, late), late),
            Ok(ClientUpdate::Ignored)
        );
        assert_eq!(client.lease_id(), None);
        assert_eq!(client.observed_lease_id, u64::MAX);

        let mut sequence = 0;
        for (request_id, expected) in [
            (
                1,
                Ok(Control::AcquireAck {
                    session: SESSION,
                    request_id: 1,
                    lease_id: u64::MAX,
                }),
            ),
            (2, Err(SessionError::Wire(WireError::SequenceExhausted))),
        ] {
            let acquire = Control::Acquire {
                session: SESSION,
                request_id,
            };
            let header = frame(INITIAL_GENERATION, sequence, acquire);
            let HostAction::Acquire(pending) = host.receive(token, &header, acquire, 0).unwrap()
            else {
                panic!("expected pending acquire")
            };
            assert_eq!(host.grant(pending, 0), expected);
            let cancel = Control::CancelAcquire {
                session: SESSION,
                request_id,
            };
            sequence += 1;
            if request_id == 1 {
                let header = frame(INITIAL_GENERATION, sequence, cancel);
                assert!(
                    matches!(host.receive(token, &header, cancel, 0).unwrap(), HostAction::Cleanup(ups) if ups.is_empty())
                );
            } else {
                assert_eq!(host.grant(pending, 0), Err(SessionError::WrongRequest));
            }
            sequence += 1;
        }
    }

    #[test]
    fn exhausted_generation_retires_the_owner_without_losing_cleanup() {
        let (mut host, token, _) = pair();
        let button = HeldInput::Button(crate::lease::MouseButton::Left);
        {
            let owner = host.owner_mut(token).unwrap();
            owner.info.generation = u64::MAX;
            let mut ledger = Lease::new(1, 0).unwrap();
            assert!(ledger.press(1, 0, button).unwrap());
            owner.input = InputAuthority::Active(ActiveLease {
                request_id: 1,
                id: 1,
                ledger,
            });
        }
        assert!(
            matches!(host.advance_generation(token).unwrap(), GenerationChange::Exhausted { cleanup } if cleanup == [button])
        );
        assert_eq!(host.info(token), Err(SessionError::InvalidToken));
        assert_eq!(host.disconnect(token), Err(SessionError::InvalidToken));
    }
}
