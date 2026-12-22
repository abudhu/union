//! Pure application authority. The caller must complete mutual authentication
//! first and bind each expected instance to the paired peer out of band.

use std::sync::{Arc, Weak};

use crate::PROTOCOL_VERSION;
use crate::lease::{HeldInput, Key, Lease, LeaseError};
use crate::wire::{
    CAP_INPUT, CAP_VIDEO, Control, FULL_VIEW_SECONDS, Header, InputReceipt, InstanceId, Kind,
    MAX_CONTROL_BODY, ReceiveOrder, SESSION_CAPABILITIES, SendSequence, SessionId, ViewFinished,
    WireError,
};

pub const OPEN_GENERATION: u64 = 0;
pub const INITIAL_GENERATION: u64 = 1;
/// Explicit live view allows at most two restarts on the same admission.
pub const LAST_VIEW_GENERATION: u64 = INITIAL_GENERATION + 2;
pub const HANDSHAKE_SEQUENCE: u64 = 0;

/// Capture ceiling, not measured throughput. AUs still carry their own
/// nominal duration and the original compositor timestamp.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub enum ViewRate {
    #[default]
    Hz30 = 30,
    Hz60 = 60,
}

impl From<ViewRate> for u32 {
    fn from(rate: ViewRate) -> Self {
        rate as Self
    }
}

impl TryFrom<u32> for ViewRate {
    type Error = &'static str;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        match value {
            30 => Ok(Self::Hz30),
            60 => Ok(Self::Hz60),
            _ => Err("expected 30 or 60 fps"),
        }
    }
}

impl ViewRate {
    /// Round up so N capture intervals can never be shorter than one second.
    pub fn period(self) -> std::time::Duration {
        std::time::Duration::from_nanos(1_000_000_000u64.div_ceil(self as u64))
    }

    pub const fn duration_us(self) -> u32 {
        (1_000_000 + self as u32 / 2) / self as u32
    }
}

/// The first successor must span at least a second of capture intervals.
/// The host separately verifies the trigger, history and current authority.
pub fn can_rearm_view(generation: u64, published: u64, rate: ViewRate) -> bool {
    generation == INITIAL_GENERATION + 1 && published > rate as u64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionError {
    Wire(WireError),
    WrongInstance,
    WrongDirection,
    CapabilityDenied,
    ViewRecoveryExhausted,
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
        | Control::InputReceipt { session, .. }
        | Control::Acquire { session, .. }
        | Control::AcquireAck { session, .. }
        | Control::Release { session, .. }
        | Control::ReleaseAck { session, .. }
        | Control::Key { session, .. }
        | Control::Button { session, .. }
        | Control::Pointer { session, .. }
        | Control::Text { session, .. }
        | Control::Wheel { session, .. }
        | Control::Pause { session }
        | Control::DesktopPulse { session }
        | Control::Cursor { session, .. }
        | Control::Paste { session, .. }
        | Control::CancelAcquire { session, .. }
        | Control::ClipboardOffer { session, .. }
        | Control::ClipboardAck { session, .. }
        | Control::TransferAuthorize { session, .. }
        | Control::DragState { session, .. }
        | Control::GenerationChanged { session, .. } => session,
        Control::ViewFinished(view) => view.session,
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
    /// Physical V down with an already-held Control key, not a text payload.
    Paste(crate::wire::PasteStamp),
    Up(HeldInput),
    Pointer {
        x: i32,
        y: i32,
    },
    /// A single non-control Unicode scalar.
    Text(char),
    /// Nonzero displacement in 1/120-notch units.
    Wheel {
        dx: i32,
        dy: i32,
    },
}

/// Checked event, not an injection receipt. Use `record_injected` only inline
/// without await or reentry, after a confirmed effect. Dropping the permit
/// does not alter held-input membership.
#[derive(Debug)]
pub struct InputPermit<'a> {
    lease: &'a mut ActiveLease,
    token: SessionToken,
    generation: u64,
    now_ms: u64,
    event: InputEvent,
}

impl InputPermit<'_> {
    pub fn event(&self) -> InputEvent {
        self.event
    }

    pub fn record_injected(self) -> Result<(), LeaseError> {
        match self.event {
            // Only the external interactive ledger can admit a stamped paste.
            InputEvent::Paste(_) => return Err(LeaseError::Dead),
            InputEvent::Down(input) => {
                self.lease.ledger.press(self.lease.id, self.now_ms, input)?;
            }
            InputEvent::Up(input) => {
                self.lease
                    .ledger
                    .release(self.lease.id, self.now_ms, input)?;
            }
            InputEvent::Pointer { .. } | InputEvent::Text(_) | InputEvent::Wheel { .. } => {}
        }
        Ok(())
    }

    /// Detach only a fresh checked down for the caller's single allowed key.
    /// The caller must independently retain custody of pending and confirmed
    /// effects, even if this completion is dropped or rejected.
    pub fn detach_key_down(self, key: Key) -> Option<KeyDownCompletion> {
        if self.event != InputEvent::Down(HeldInput::Key(key))
            || self.lease.ledger.is_held(HeldInput::Key(key))
        {
            return None;
        }
        let marker = Arc::new(());
        let completion = KeyDownCompletion {
            token: self.token,
            generation: self.generation,
            lease_id: self.lease.id,
            interval: Arc::downgrade(&marker),
            key,
        };
        self.lease.key_completion = Some(marker);
        Some(completion)
    }
}

/// Single-use accounting for a confirmed down; not transferable authority to
/// repeat the effect. Private allocation identity also rejects another arbiter
/// with the same local counters and wire IDs.
#[derive(Debug)]
#[must_use]
pub struct KeyDownCompletion {
    token: SessionToken,
    generation: u64,
    lease_id: u64,
    interval: Weak<()>,
    key: Key,
}

impl KeyDownCompletion {
    pub fn key(&self) -> Key {
        self.key
    }
}

#[derive(Debug)]
struct ActiveLease {
    request_id: u64,
    id: u64,
    ledger: Lease,
    key_completion: Option<Arc<()>>,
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
    fn check_control(&self, header: &Header, control: Control) -> Result<(), SessionError> {
        validate_scoped(header, control, self.info)?;
        match control {
            Control::Acquire { .. }
            | Control::CancelAcquire { .. }
            | Control::Pause { .. }
            | Control::Heartbeat { .. }
            | Control::Release { .. }
            | Control::Key { .. }
            | Control::Paste { .. }
            | Control::Button { .. }
            | Control::Pointer { .. }
            | Control::Text { .. }
            | Control::Wheel { .. } => self.info.require_input()?,
            Control::ClipboardOffer { .. }
            | Control::ClipboardAck { .. }
            | Control::TransferAuthorize { .. }
            | Control::DragState { .. } => return Err(SessionError::DeferredControl),
            _ => return Err(SessionError::WrongDirection),
        }
        Ok(())
    }

    fn check_fresh_request(&self, request_id: u64) -> Result<(), SessionError> {
        if request_id <= self.last_request_id {
            return Err(SessionError::StaleRequest);
        }
        Ok(())
    }

    fn check_acquire_idle(&self) -> Result<(), SessionError> {
        if matches!(self.input, InputAuthority::Active(_)) {
            return Err(SessionError::InputBusy);
        }
        Ok(())
    }

    fn check_time(&self, now_ms: u64) -> Result<(), LeaseError> {
        if now_ms < self.observed_now_ms {
            return Err(LeaseError::ClockRegressed);
        }
        Ok(())
    }

    fn observe_time(&mut self, now_ms: u64) -> Result<(), LeaseError> {
        self.check_time(now_ms)?;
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
        external_ledger: bool,
    ) -> Result<HostAction<'_>, SessionError> {
        let token = self.token;
        let generation = self.info.generation;
        let ledger = self.scoped_ledger(id, now_ms)?;
        ledger.validate(id, now_ms)?;
        if !external_ledger && matches!(event, InputEvent::Up(input) if !ledger.is_held(input)) {
            return Ok(HostAction::None);
        }
        let InputAuthority::Active(lease) = &mut self.input else {
            unreachable!("checked active lease");
        };
        Ok(HostAction::Input(InputPermit {
            lease,
            token,
            generation,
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
        Ok(self.owner(token)?.info)
    }

    fn owner(&self, token: SessionToken) -> Result<&Owner, SessionError> {
        self.owner
            .as_ref()
            .filter(|owner| owner.token == token)
            .ok_or(SessionError::InvalidToken)
    }

    fn owner_mut(&mut self, token: SessionToken) -> Result<&mut Owner, SessionError> {
        self.owner
            .as_mut()
            .filter(|owner| owner.token == token)
            .ok_or(SessionError::InvalidToken)
    }

    /// Read-only acquire admission check, so a local eligibility observation
    /// is only taken for a request that would enter the pending state. This
    /// neither accepts the frame nor approves a grant: use `receive` and
    /// `grant` on the exact connection after any external observation.
    pub fn check_acquire(
        &self,
        token: SessionToken,
        header: &Header,
        control: Control,
        now_ms: u64,
    ) -> Result<(), SessionError> {
        let owner = self.owner(token)?;
        let Control::Acquire { request_id, .. } = control else {
            return Err(SessionError::WrongDirection);
        };
        owner.check_control(header, control)?;
        owner.order.check(header)?;
        owner.check_fresh_request(request_id)?;
        owner.check_acquire_idle()?;
        Ok(owner.check_time(now_ms)?)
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
        self.receive_inner(token, header, control, now_ms, false)
    }

    /// Only the paired desktop driver can echo a pulse. The order check is
    /// shared with input, but this operation never touches lease state.
    pub fn desktop_pulse(
        &mut self,
        token: SessionToken,
        header: &Header,
        session: SessionId,
    ) -> Result<(), SessionError> {
        let owner = self.owner_mut(token)?;
        if owner.info.capabilities != (CAP_VIDEO | CAP_INPUT) {
            return Err(SessionError::CapabilityDenied);
        }
        validate_scoped(header, Control::DesktopPulse { session }, owner.info)?;
        owner.order.accept(header)?;
        Ok(())
    }

    /// For an interactive owner whose synchronous sink is the sole ledger.
    /// The sink must suppress unmatched ups, record actual effects itself
    /// (not via `record_injected`), and drain on every loss of authority.
    /// All session, order, lease and deadline checks are unchanged.
    pub fn receive_interactive(
        &mut self,
        token: SessionToken,
        header: &Header,
        control: Control,
        now_ms: u64,
    ) -> Result<HostAction<'_>, SessionError> {
        self.receive_inner(token, header, control, now_ms, true)
    }

    fn receive_inner(
        &mut self,
        token: SessionToken,
        header: &Header,
        control: Control,
        now_ms: u64,
        external_ledger: bool,
    ) -> Result<HostAction<'_>, SessionError> {
        let owner = self.owner_mut(token)?;
        if (!external_ledger && matches!(control, Control::Paste { .. }))
            || (external_ledger && owner.info.capabilities != (CAP_VIDEO | CAP_INPUT))
        {
            return Err(SessionError::CapabilityDenied);
        }
        owner.check_control(header, control)?;
        owner.order.accept(header)?;
        match control {
            Control::Acquire { request_id, .. } => {
                owner.check_fresh_request(request_id)?;
                owner.last_request_id = request_id;
                owner.check_acquire_idle()?;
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
                if let InputAuthority::Active(lease) = &mut owner.input {
                    // Even equal clock ticks represent a different interval.
                    lease.key_completion = None;
                }
                Ok(HostAction::None)
            }
            Control::Release { lease_id, .. } => {
                owner
                    .scoped_ledger(lease_id, now_ms)?
                    .validate(lease_id, now_ms)?;
                Ok(HostAction::Cleanup(owner.revoke()))
            }
            Control::Paste {
                lease_id, stamp, ..
            } => owner.authorize_input(lease_id, InputEvent::Paste(stamp), now_ms, external_ledger),
            Control::Key {
                lease_id,
                key,
                pressed,
                ..
            } => owner.authorize_input(
                lease_id,
                input_edge(HeldInput::Key(key), pressed),
                now_ms,
                external_ledger,
            ),
            Control::Button {
                lease_id,
                button,
                pressed,
                ..
            } => owner.authorize_input(
                lease_id,
                input_edge(HeldInput::Button(button), pressed),
                now_ms,
                external_ledger,
            ),
            Control::Pointer { lease_id, x, y, .. } => owner.authorize_input(
                lease_id,
                InputEvent::Pointer { x, y },
                now_ms,
                external_ledger,
            ),
            Control::Text {
                lease_id, scalar, ..
            } => {
                let scalar = char::from_u32(scalar).ok_or(WireError::InvalidControl)?;
                owner.authorize_input(lease_id, InputEvent::Text(scalar), now_ms, external_ledger)
            }
            Control::Wheel {
                lease_id, dx, dy, ..
            } => owner.authorize_input(
                lease_id,
                InputEvent::Wheel { dx, dy },
                now_ms,
                external_ledger,
            ),
            _ => Err(SessionError::WrongDirection),
        }
    }

    fn pending_owner(&mut self, pending: PendingAcquire) -> Result<&mut Owner, SessionError> {
        let owner = self.owner_mut(pending.token)?;
        if owner.info.generation != pending.generation {
            return Err(WireError::WrongGeneration.into());
        }
        if !matches!(owner.input, InputAuthority::Pending(id) if id == pending.request_id) {
            return Err(SessionError::WrongRequest);
        }
        Ok(owner)
    }

    /// A picture gap consumes the interactive request, not a lease ID.
    pub fn refuse_interactive_acquire(
        &mut self,
        pending: PendingAcquire,
    ) -> Result<Control, SessionError> {
        let owner = self.pending_owner(pending)?;
        if owner.info.capabilities != (CAP_VIDEO | CAP_INPUT) {
            return Err(SessionError::CapabilityDenied);
        }
        owner.input = InputAuthority::Idle;
        Ok(Control::CancelAcquire {
            session: owner.info.session,
            request_id: pending.request_id,
        })
    }

    /// Complete a locally approved acquire. Cancellation, replacement, a
    /// generation change or disconnect makes the pending handle stale. A
    /// current grant with regressed time cancels the request without minting an ID.
    pub fn grant(&mut self, pending: PendingAcquire, now_ms: u64) -> Result<Control, SessionError> {
        let owner = self.pending_owner(pending)?;
        let request_id = pending.request_id;
        owner.input = InputAuthority::Idle;
        owner.observe_time(now_ms)?;
        let lease_id = owner.lease_ids.reserve()?;
        owner.input = InputAuthority::Active(ActiveLease {
            request_id,
            id: lease_id,
            ledger: Lease::new(lease_id, now_ms)?,
            key_completion: None,
        });
        Ok(Control::AcquireAck {
            session: owner.info.session,
            request_id,
            lease_id,
        })
    }

    /// Consume the accounting handle only on the exact original admission,
    /// generation, lease and renewal interval. No order slot or renewal is
    /// allocated on completion. Rejection does not undo a caller's effect.
    pub fn record_key_down(
        &mut self,
        completion: KeyDownCompletion,
        now_ms: u64,
    ) -> Result<(), SessionError> {
        let owner = self.owner_mut(completion.token)?;
        if owner.info.generation != completion.generation {
            return Err(WireError::WrongGeneration.into());
        }
        owner.check_time(now_ms)?;
        let InputAuthority::Active(lease) = &mut owner.input else {
            return Err(SessionError::NoLease);
        };
        if lease.id != completion.lease_id
            || !lease
                .key_completion
                .as_ref()
                .is_some_and(|marker| completion.interval.ptr_eq(&Arc::downgrade(marker)))
        {
            return Err(SessionError::NoLease);
        }
        lease.key_completion = None;
        owner.observed_now_ms = now_ms;
        if lease
            .ledger
            .press(lease.id, now_ms, HeldInput::Key(completion.key))?
        {
            Ok(())
        } else {
            Err(SessionError::InputBusy)
        }
    }

    /// Local picture loss ends input without changing video generation or
    /// consuming a peer sequence number. It is not an ordered peer release.
    #[must_use = "retain any returned native releases until they are applied"]
    pub fn suspend_interactive_input(
        &mut self,
        token: SessionToken,
        now_ms: u64,
    ) -> Result<Vec<HeldInput>, SessionError> {
        let owner = self.owner_mut(token)?;
        if owner.info.capabilities != (CAP_VIDEO | CAP_INPUT) {
            return Err(SessionError::CapabilityDenied);
        }
        Ok(owner.revoke_at(now_ms))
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
            input_owner: Arc::new(()),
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
            cursor: None,
            release: None,
            view_finished: false,
        })
    }
}

#[derive(Debug)]
pub struct ClientSession {
    input_owner: Arc<()>,
    info: SessionInfo,
    order: ReceiveOrder,
    focus: Focus,
    // Consecutive IDs make (issued_before_generation, issued_through] the
    // exact current-generation issuance range, even after leaving focus.
    issued_through: u64,
    issued_before_generation: u64,
    observed_lease_id: u64,
    cursor: Option<(u64, u64, crate::wire::CursorShape)>,
    release: Option<OrderedRelease>,
    view_finished: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum OrderedRelease {
    Pending(u64),
    // A new Acquire or a cancelled late grant precludes confirmation,
    // but a desktop interruption must still disarm the pending hover.
    Superseded(u64),
    Confirmed(u64),
}

/// Local stamp to carry alongside an event admitted by the focused window.
/// It does not keep the connection alive or replace a fresh window-focus check.
#[derive(Clone, Debug)]
pub struct ClientInputScope {
    owner: Weak<()>,
    generation: u64,
    lease_id: u64,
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
    ViewFinished(ViewFinished),
    InputReceipt(InputReceipt),
}

/// The validated end of the exact pending application Acquire. Holding this
/// borrow precludes a replacement request or generation before activation.
#[must_use]
pub struct ClientAcquireAck<'a> {
    focus: &'a mut Focus,
    lease_id: u64,
}

impl ClientAcquireAck<'_> {
    /// No validation, copying or I/O after the caller's effect-admission check.
    pub fn activate(self) -> ClientUpdate {
        *self.focus = Focus::Active(self.lease_id);
        ClientUpdate::Acquired
    }
}

pub enum PreparedClientUpdate<'a> {
    Applied(ClientUpdate),
    AcquireAck(ClientAcquireAck<'a>),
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

    /// Unlike `lease_id`, this remains true after cancellation, release or
    /// generation rollover. A new input driver must not inherit old intent.
    pub fn has_requested_focus(&self) -> bool {
        self.issued_through != 0
    }

    /// Sample only for a new local event, not to re-scope an older one.
    pub fn input_scope(&self) -> Option<ClientInputScope> {
        Some(ClientInputScope {
            lease_id: self.lease_id()?,
            owner: Arc::downgrade(&self.input_owner),
            generation: self.info.generation,
        })
    }

    /// Build a control record only for the original client and active lease.
    /// The caller orders this record on the same connection and generation.
    pub fn input_message(
        &self,
        scope: &ClientInputScope,
        event: InputEvent,
    ) -> Result<Control, SessionError> {
        self.info.require_input()?;
        if !scope.owner.ptr_eq(&Arc::downgrade(&self.input_owner)) {
            return Err(SessionError::InvalidToken);
        }
        if scope.generation != self.info.generation {
            return Err(WireError::WrongGeneration.into());
        }
        let lease_id = self.lease_id().ok_or(SessionError::NoLease)?;
        if scope.lease_id != lease_id {
            return Err(LeaseError::WrongId.into());
        }

        let session = self.info.session;
        let pressed = matches!(event, InputEvent::Down(_));
        let message = match event {
            InputEvent::Paste(stamp) => Control::Paste {
                session,
                lease_id,
                stamp,
            },
            InputEvent::Down(HeldInput::Key(key)) | InputEvent::Up(HeldInput::Key(key)) => {
                Control::Key {
                    session,
                    lease_id,
                    key,
                    pressed,
                }
            }
            InputEvent::Down(HeldInput::Button(button))
            | InputEvent::Up(HeldInput::Button(button)) => Control::Button {
                session,
                lease_id,
                button,
                pressed,
            },
            InputEvent::Pointer { x, y } => Control::Pointer {
                session,
                lease_id,
                x,
                y,
            },
            InputEvent::Text(scalar) => Control::Text {
                session,
                lease_id,
                scalar: scalar.into(),
            },
            InputEvent::Wheel { dx, dy } => Control::Wheel {
                session,
                lease_id,
                dx,
                dy,
            },
        };
        message.validate()?;
        Ok(message)
    }

    pub fn enter_focus(&mut self) -> Result<Control, SessionError> {
        self.info.require_input()?;
        if self.view_finished {
            return Err(SessionError::CapabilityDenied);
        }
        if self.focus != Focus::Idle {
            return Err(SessionError::InputBusy);
        }
        let request_id = self
            .issued_through
            .checked_add(1)
            .ok_or(WireError::SequenceExhausted)?;
        self.issued_through = request_id;
        self.release = match self.release {
            Some(OrderedRelease::Pending(id) | OrderedRelease::Superseded(id)) => {
                Some(OrderedRelease::Superseded(id))
            }
            _ => None,
        };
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
            Focus::Active(lease_id) => {
                self.release = Some(OrderedRelease::Pending(lease_id));
                Some(Control::Release { session, lease_id })
            }
        }
    }

    /// Only on authenticated interactive control. A refusal crossing a local
    /// cancellation consumes its order slot but cannot end a later request.
    pub fn receive_acquire_refusal(
        &mut self,
        header: &Header,
        session: SessionId,
        request_id: u64,
    ) -> Result<ClientUpdate, SessionError> {
        if self.info.capabilities != (CAP_VIDEO | CAP_INPUT) || self.view_finished {
            return Err(SessionError::CapabilityDenied);
        }
        validate_scoped(
            header,
            Control::CancelAcquire {
                session,
                request_id,
            },
            self.info,
        )?;
        self.order.accept(header)?;
        if self.focus != Focus::Pending(request_id) {
            return Ok(ClientUpdate::Ignored);
        }
        self.focus = Focus::Idle;
        Ok(ClientUpdate::InputReceipt(InputReceipt::PictureUnavailable))
    }

    /// Only continuous input profiles admit these host records. A delayed
    /// receipt still occupies its order slot but never reopens an old scope.
    pub fn receive_input_receipt(
        &mut self,
        header: &Header,
        session: SessionId,
        receipt: InputReceipt,
    ) -> Result<ClientUpdate, SessionError> {
        self.info.require_input()?;
        if matches!(
            receipt,
            InputReceipt::DesktopPaused(..) | InputReceipt::DesktopUnavailable(_)
        ) && self.info.capabilities != (CAP_VIDEO | CAP_INPUT)
        {
            return Err(SessionError::CapabilityDenied);
        }
        if self.view_finished {
            return Err(WireError::InvalidControl.into());
        }
        validate_scoped(
            header,
            Control::InputReceipt { session, receipt },
            self.info,
        )?;
        self.order.accept(header)?;
        let (id, ends_lease) = match receipt {
            InputReceipt::PictureUnavailable => unreachable!("not a wire receipt"),
            InputReceipt::Renewed(id) => (id, false),
            InputReceipt::Released(id) | InputReceipt::DesktopPaused(id, _) => (id, true),
            InputReceipt::DesktopUnavailable(_) => {
                // Never revoke a different live grant. A crossed Acquire
                // remains pending so the driver can order CancelAcquire.
                if self.lease_id().is_some() {
                    return Ok(ClientUpdate::Ignored);
                }
                self.release = None;
                return Ok(ClientUpdate::InputReceipt(receipt));
            }
        };
        if ends_lease && self.release == Some(OrderedRelease::Superseded(id)) {
            self.release = None;
            if let InputReceipt::DesktopPaused(_, through) = receipt {
                return Ok(ClientUpdate::InputReceipt(
                    InputReceipt::DesktopUnavailable(through),
                ));
            }
        }
        if ends_lease && self.release == Some(OrderedRelease::Pending(id)) {
            self.release = None;
            // A local picture gap can race a host desktop pause. Surface the
            // stronger fence exactly once, without confirming an ordered leave.
            if matches!(receipt, InputReceipt::DesktopPaused(..)) {
                return Ok(ClientUpdate::InputReceipt(receipt));
            }
        }
        if self.focus != Focus::Active(id) {
            return Ok(ClientUpdate::Ignored);
        }
        if ends_lease {
            self.focus = Focus::Idle;
        }
        Ok(ClientUpdate::InputReceipt(receipt))
    }

    pub fn cursor(&self) -> Option<crate::wire::CursorShape> {
        let (generation, lease, shape) = self.cursor?;
        (generation == self.info.generation && self.lease_id() == Some(lease)).then_some(shape)
    }

    /// Hints consume their ordered slot, but a late hint cannot alter a new
    /// episode, confirm a renewal, or grant focus.
    pub fn receive_cursor(
        &mut self,
        header: &Header,
        session: SessionId,
        lease_id: u64,
        shape: crate::wire::CursorShape,
    ) -> Result<ClientUpdate, SessionError> {
        if self.info.capabilities != (CAP_VIDEO | CAP_INPUT) || self.view_finished {
            return Err(SessionError::CapabilityDenied);
        }
        validate_scoped(
            header,
            Control::Cursor {
                session,
                lease_id,
                shape,
            },
            self.info,
        )?;
        self.order.accept(header)?;
        if self.lease_id() == Some(lease_id) {
            self.cursor = Some((header.generation, lease_id, shape));
        }
        Ok(ClientUpdate::Ignored)
    }

    pub fn receive_desktop_pulse(
        &mut self,
        header: &Header,
        session: SessionId,
    ) -> Result<ClientUpdate, SessionError> {
        if self.info.capabilities != (CAP_VIDEO | CAP_INPUT) || self.view_finished {
            return Err(SessionError::CapabilityDenied);
        }
        validate_scoped(header, Control::DesktopPulse { session }, self.info)?;
        self.order.accept(header)?;
        Ok(ClientUpdate::Ignored)
    }

    /// Only on the authenticated interactive profile. A delayed acknowledgement
    /// cannot attest a later focus episode or a release lost to expiry.
    pub fn receive_release_ack(
        &mut self,
        header: &Header,
        session: SessionId,
        lease_id: u64,
    ) -> Result<ClientUpdate, SessionError> {
        if self.info.capabilities != (CAP_VIDEO | CAP_INPUT) || self.view_finished {
            return Err(SessionError::CapabilityDenied);
        }
        validate_scoped(header, Control::ReleaseAck { session, lease_id }, self.info)?;
        self.order.accept(header)?;
        if self.release == Some(OrderedRelease::Pending(lease_id)) {
            self.release = Some(OrderedRelease::Confirmed(lease_id));
        }
        Ok(ClientUpdate::Ignored)
    }

    pub fn last_ordered_release(&self) -> Option<(SessionInfo, u64)> {
        match self.release {
            Some(OrderedRelease::Confirmed(id)) => Some((self.info, id)),
            _ => None,
        }
    }

    pub fn view_finished(&self) -> bool {
        self.view_finished
    }

    /// Only on the authenticated interactive profile. Revoke any pending or
    /// active focus while keeping presentation authority for the final EOF.
    pub fn receive_interactive_finished(
        &mut self,
        header: &Header,
        view: ViewFinished,
    ) -> Result<ClientUpdate, SessionError> {
        self.finish_view(header, view, CAP_VIDEO | CAP_INPUT)
    }

    /// Only call for the host record on an explicitly view-only authenticated
    /// transport. Ordinary `receive` never recognizes a terminal report.
    pub fn receive_view_finished(
        &mut self,
        header: &Header,
        view: ViewFinished,
    ) -> Result<ClientUpdate, SessionError> {
        if view.requested_seconds > FULL_VIEW_SECONDS {
            return Err(WireError::InvalidControl.into());
        }
        self.finish_view(header, view, CAP_VIDEO)
    }

    fn finish_view(
        &mut self,
        header: &Header,
        view: ViewFinished,
        required: u32,
    ) -> Result<ClientUpdate, SessionError> {
        if self.info.capabilities != required {
            return Err(SessionError::CapabilityDenied);
        }
        if !(INITIAL_GENERATION..=LAST_VIEW_GENERATION).contains(&self.info.generation) {
            return Err(SessionError::ViewRecoveryExhausted);
        }
        validate_scoped(header, Control::ViewFinished(view), self.info)?;
        if self.view_finished {
            return Err(WireError::InvalidControl.into());
        }
        self.order.accept(header)?;
        self.view_finished = true;
        self.focus = Focus::Idle;
        Ok(ClientUpdate::ViewFinished(view))
    }

    /// Accept only a frame decoded from this session's authenticated control stream.
    pub fn receive(
        &mut self,
        header: &Header,
        control: Control,
    ) -> Result<ClientUpdate, SessionError> {
        match self.prepare_receive(header, control, None)? {
            PreparedClientUpdate::Applied(update) => Ok(update),
            PreparedClientUpdate::AcquireAck(ack) => Ok(ack.activate()),
        }
    }

    /// Run ordinary control validation and ordering on a frame decoded from
    /// this exact authenticated control stream. Only the exact trial request
    /// can yield a deferred activation; the transport decides if it is still
    /// timely before consuming the borrow. Dropping it does not activate focus.
    pub fn prepare_shift_trial_control(
        &mut self,
        header: &Header,
        control: Control,
        request: u64,
    ) -> Result<PreparedClientUpdate<'_>, SessionError> {
        self.prepare_receive(header, control, Some(request))
    }

    fn prepare_receive(
        &mut self,
        header: &Header,
        control: Control,
        exact_request: Option<u64>,
    ) -> Result<PreparedClientUpdate<'_>, SessionError> {
        if self.view_finished {
            return Err(WireError::InvalidControl.into());
        }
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
                    return Ok(PreparedClientUpdate::Applied(ClientUpdate::Ignored));
                }
                // An eligible late acknowledgment retires the ID, not focus.
                self.observed_lease_id = lease_id;
                if self.focus != Focus::Pending(request_id)
                    || exact_request.is_some_and(|request| request != request_id)
                {
                    if self.lease_id().is_none()
                        && self.info.capabilities == (CAP_VIDEO | CAP_INPUT)
                    {
                        self.release = Some(OrderedRelease::Superseded(lease_id));
                    }
                    return Ok(PreparedClientUpdate::Applied(ClientUpdate::Ignored));
                }
                self.release = None;
                Ok(PreparedClientUpdate::AcquireAck(ClientAcquireAck {
                    focus: &mut self.focus,
                    lease_id,
                }))
            }
            Control::GenerationChanged { generation, .. } => {
                if self.info.generation.checked_add(1) != Some(generation) {
                    return Err(WireError::WrongGeneration.into());
                }
                self.order.accept(header)?;
                self.info.generation = generation;
                self.order = ReceiveOrder::new(Kind::Control, generation);
                self.issued_before_generation = self.issued_through;
                self.release = None;
                self.focus = Focus::Idle;
                Ok(PreparedClientUpdate::Applied(
                    ClientUpdate::GenerationChanged,
                ))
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
        pair_with(CAP_INPUT)
    }

    fn pair_with(capabilities: u32) -> (HostSession, SessionToken, ClientSession) {
        let mut host = HostSession::new(HOST, CLIENT, capabilities).unwrap();
        let client = ClientOpening::new(CLIENT, HOST, capabilities).unwrap();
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
    fn view_rearm_requires_progress_on_the_first_successor_only() {
        for (rate, hz) in [(ViewRate::Hz30, 30u32), (ViewRate::Hz60, 60)] {
            let second = std::time::Duration::from_secs(1);
            assert!(rate.period() * hz >= second);
            assert!(rate.period() * (hz - 1) < second);
            for published in [0, 1, 30, u64::from(hz)] {
                assert!(!can_rearm_view(2, published, rate));
            }
            for published in [u64::from(hz) + 1, u64::MAX] {
                assert!(can_rearm_view(2, published, rate));
                for generation in [0, 1, 3, 4, u64::MAX] {
                    assert!(!can_rearm_view(generation, published, rate));
                }
            }
        }
    }

    #[test]
    fn view_finished_duration_requires_interactive_profile_beyond_one_minute() {
        let (_, _, mut read_only) = pair_with(CAP_VIDEO);
        for seconds in [61, 300, 600, 720] {
            let view = ViewFinished {
                session: SESSION,
                requested_seconds: seconds,
                capture_elapsed_us: seconds * 1_000_000,
                frames_published: 2,
            };
            let message = Control::ViewFinished(view);
            let header = frame(INITIAL_GENERATION, 1, message);
            let mut body = [0; MAX_CONTROL_BODY];
            let bytes = crate::wire::encode_control(&message, &mut body).unwrap();
            assert_eq!(crate::wire::decode_control(&header, bytes), Ok(message));
            assert_eq!(
                read_only.receive_view_finished(&header, view),
                Err(WireError::InvalidControl.into())
            );
            let (_, _, mut interactive) = pair_with(CAP_VIDEO | CAP_INPUT);
            assert_eq!(
                interactive.receive_interactive_finished(&header, view),
                Ok(ClientUpdate::ViewFinished(view))
            );
        }
        // A rejected duration cannot spend the sequence or finish the session.
        let view = ViewFinished {
            session: SESSION,
            requested_seconds: 60,
            capture_elapsed_us: 60_000_000,
            frames_published: 2,
        };
        assert_eq!(
            read_only.receive_view_finished(&frame(1, 1, Control::ViewFinished(view)), view),
            Ok(ClientUpdate::ViewFinished(view))
        );
    }

    #[test]
    fn view_finished_duration_bounds_and_full_trial_evidence() {
        let view = ViewFinished {
            session: SESSION,
            requested_seconds: 60,
            capture_elapsed_us: u64::MAX,
            frames_published: 2,
        };
        for requested_seconds in [0, 721, u64::MAX] {
            let report = ViewFinished {
                requested_seconds,
                ..view
            };
            assert_eq!(
                Control::ViewFinished(report).validate(),
                Err(WireError::InvalidControl)
            );
            assert!(!report.is_full_trial());
        }
        for requested_seconds in [1, 59, 60, 61, 300, 600, 720] {
            let report = ViewFinished {
                requested_seconds,
                ..view
            };
            assert_eq!(Control::ViewFinished(report).validate(), Ok(()));
            assert_eq!(report.is_full_trial(), requested_seconds >= 60);
            let elapsed = requested_seconds * 1_000_000;
            assert_eq!(
                ViewFinished {
                    capture_elapsed_us: elapsed,
                    ..report
                }
                .is_full_trial(),
                requested_seconds >= 60
            );
            assert!(
                !ViewFinished {
                    capture_elapsed_us: elapsed - 1,
                    ..report
                }
                .is_full_trial()
            );
            assert!(
                !ViewFinished {
                    frames_published: 1,
                    ..report
                }
                .is_full_trial()
            );
        }
    }

    #[test]
    fn view_finished_is_appended_bounded_host_only_and_scoped_once() {
        let (mut host, token, mut client) = pair_with(CAP_VIDEO);
        let view = ViewFinished {
            session: SESSION,
            requested_seconds: 60,
            capture_elapsed_us: u64::MAX,
            frames_published: u64::MAX,
        };
        let message = Control::ViewFinished(view);
        let mut body = [0; MAX_CONTROL_BODY];
        let bytes = crate::wire::encode_control(&message, &mut body).unwrap();
        assert_eq!(bytes[0], 17);
        let header = frame(INITIAL_GENERATION, 1, message);
        assert_eq!(crate::wire::decode_control(&header, bytes), Ok(message));
        assert!(matches!(
            host.receive(token, &header, message, 0),
            Err(SessionError::WrongDirection)
        ));
        assert_eq!(
            client.receive(&header, message),
            Err(SessionError::WrongDirection)
        );
        assert_eq!(
            client.receive_view_finished(&frame(2, 1, message), view),
            Err(WireError::WrongGeneration.into())
        );
        assert_eq!(
            client.receive_view_finished(
                &frame(INITIAL_GENERATION, HANDSHAKE_SEQUENCE, message),
                view
            ),
            Err(WireError::StaleSequence.into())
        );
        assert_eq!(
            client.receive_view_finished(
                &header,
                ViewFinished {
                    session: CLIENT,
                    ..view
                }
            ),
            Err(SessionError::WrongSession)
        );
        assert_eq!(
            client.receive_view_finished(
                &header,
                ViewFinished {
                    frames_published: 0,
                    ..view
                }
            ),
            Err(WireError::InvalidControl.into())
        );
        assert_eq!(
            client.receive_view_finished(&header, view),
            Ok(ClientUpdate::ViewFinished(view))
        );
        assert_eq!(
            client.receive_view_finished(&frame(INITIAL_GENERATION, 2, message), view),
            Err(WireError::InvalidControl.into())
        );
        let after_terminal = Control::GenerationChanged {
            session: SESSION,
            generation: INITIAL_GENERATION + 1,
        };
        assert_eq!(
            client.receive(
                &frame(INITIAL_GENERATION, 2, after_terminal),
                after_terminal
            ),
            Err(WireError::InvalidControl.into())
        );
        assert_eq!(client.info().generation, INITIAL_GENERATION);
    }

    #[test]
    fn recovered_view_terminal_requires_current_scope_and_is_one_shot() {
        let view = ViewFinished {
            session: SESSION,
            requested_seconds: 1,
            capture_elapsed_us: 350_000,
            frames_published: 1,
        };
        let message = Control::ViewFinished(view);
        for recovered in [2, 3, 4] {
            let (mut host, token, mut client) = pair_with(CAP_VIDEO);
            // Generic control can advance past the view-only limit.
            for generation in 2..=recovered {
                let GenerationChange::Advanced {
                    previous, notice, ..
                } = host.advance_generation(token).unwrap()
                else {
                    panic!("unexpected generation exhaustion");
                };
                assert_eq!(previous, generation - 1);
                let sequence = u64::from(previous == INITIAL_GENERATION);
                assert_eq!(
                    client.receive(&frame(previous, sequence, notice), notice),
                    Ok(ClientUpdate::GenerationChanged)
                );
                assert_eq!(client.info(), host.info(token).unwrap());
            }
            let current = frame(recovered, 0, message);
            if recovered == 4 {
                assert_eq!(
                    client.receive_view_finished(&current, view),
                    Err(SessionError::ViewRecoveryExhausted)
                );
                continue;
            }
            assert_eq!(
                client.receive_view_finished(&frame(recovered - 1, 2, message), view),
                Err(WireError::WrongGeneration.into())
            );
            assert_eq!(
                client.receive_view_finished(
                    &current,
                    ViewFinished {
                        session: CLIENT,
                        ..view
                    }
                ),
                Err(SessionError::WrongSession)
            );
            assert_eq!(
                client.receive(&current, message),
                Err(SessionError::WrongDirection)
            );
            assert_eq!(
                client.receive_view_finished(&current, view),
                Ok(ClientUpdate::ViewFinished(view))
            );
            assert_eq!(
                client.receive_view_finished(&frame(recovered, 1, message), view),
                Err(WireError::InvalidControl.into())
            );
            assert_eq!(client.info().generation, recovered);
        }
        let (_, _, mut standard) = pair_with(CAP_VIDEO | CAP_INPUT);
        assert_eq!(
            standard.receive_view_finished(&frame(INITIAL_GENERATION, 1, message), view),
            Err(SessionError::CapabilityDenied)
        );
    }

    #[test]
    fn ordered_release_requires_the_current_lease_and_cannot_outlive_its_generation() {
        let (_, _, mut client) = pair_with(CAP_VIDEO | CAP_INPUT);
        let acquire = |client: &mut ClientSession, sequence, request_id, lease_id| {
            client.enter_focus().unwrap();
            let ack = Control::AcquireAck {
                session: SESSION,
                request_id,
                lease_id,
            };
            assert_eq!(
                client.receive(&frame(1, sequence, ack), ack),
                Ok(ClientUpdate::Acquired)
            );
        };
        let confirm = |client: &mut ClientSession, generation, sequence, lease_id| {
            let ack = Control::ReleaseAck {
                session: SESSION,
                lease_id,
            };
            client.receive_release_ack(&frame(generation, sequence, ack), SESSION, lease_id)
        };
        acquire(&mut client, 1, 1, 4);
        confirm(&mut client, 1, 2, 4).unwrap();
        assert_eq!(client.lease_id(), Some(4));
        assert_eq!(client.last_ordered_release(), None);
        assert!(client.leave_focus().is_some());
        acquire(&mut client, 3, 2, 5);
        assert!(client.leave_focus().is_some());
        confirm(&mut client, 1, 4, 4).unwrap();
        assert_eq!(client.last_ordered_release(), None);
        assert_eq!(
            confirm(&mut client, 1, 4, 5),
            Err(WireError::StaleSequence.into())
        );
        assert_eq!(client.last_ordered_release(), None);
        confirm(&mut client, 1, 5, 5).unwrap();
        assert_eq!(client.last_ordered_release(), Some((client.info(), 5)));
        let next = Control::GenerationChanged {
            session: SESSION,
            generation: 2,
        };
        assert_eq!(
            client.receive(&frame(1, 6, next), next),
            Ok(ClientUpdate::GenerationChanged)
        );
        assert_eq!(
            confirm(&mut client, 1, 7, 5),
            Err(WireError::WrongGeneration.into())
        );
        assert_eq!(client.last_ordered_release(), None);
    }

    #[test]
    fn interactive_terminal_rejects_late_acquire_and_lease_traffic() {
        let (_, _, mut client) = pair_with(CAP_VIDEO | CAP_INPUT);
        client.enter_focus().unwrap();
        let view = ViewFinished {
            session: SESSION,
            requested_seconds: 1,
            capture_elapsed_us: 1_000_000,
            frames_published: 1,
        };
        assert_eq!(
            client.receive_interactive_finished(&frame(1, 1, Control::ViewFinished(view)), view),
            Ok(ClientUpdate::ViewFinished(view))
        );
        let ack = Control::AcquireAck {
            session: SESSION,
            request_id: 1,
            lease_id: 1,
        };
        let header = frame(1, 2, ack);
        assert!(client.receive(&header, ack).is_err());
        assert_eq!(
            client.receive_acquire_refusal(&header, SESSION, 1),
            Err(SessionError::CapabilityDenied)
        );
        assert_eq!(client.lease_id(), None);
        assert_eq!(client.leave_focus(), None);
        assert_eq!(client.enter_focus(), Err(SessionError::CapabilityDenied));
        let receipt = InputReceipt::Renewed(1);
        let control = Control::InputReceipt {
            session: SESSION,
            receipt,
        };
        assert!(
            client
                .receive_input_receipt(&frame(1, 3, control), SESSION, receipt)
                .is_err()
        );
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
                key_completion: None,
            });
        }
        assert!(
            matches!(host.advance_generation(token).unwrap(), GenerationChange::Exhausted { cleanup } if cleanup == [button])
        );
        assert_eq!(host.info(token), Err(SessionError::InvalidToken));
        assert_eq!(host.disconnect(token), Err(SessionError::InvalidToken));
    }
}
