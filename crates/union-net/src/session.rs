//! B2 session admission and control. Only explicitly attached owners perform effects.
use std::{
    future::{Future, pending, poll_fn},
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    pin::Pin,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, ready},
    time::Duration,
};

use quinn::{Connection, ConnectionError, Endpoint, RecvStream, SendStream};
use tokio::{
    sync::{Mutex as AsyncMutex, mpsc, watch},
    time::{Instant, Sleep, sleep, sleep_until, timeout, timeout_at},
};
use union_core::{
    lease::{HeldInput, Key, LEASE_TIMEOUT_MS, LeaseError},
    session::{
        Admission, ClientInputScope, ClientOpening, ClientSession, ClientUpdate, GenerationChange,
        HANDSHAKE_SEQUENCE, HostAction, HostSession, INITIAL_GENERATION, InputEvent,
        KeyDownCompletion, LAST_VIEW_GENERATION, OPEN_GENERATION, PreparedClientUpdate,
        SessionError, SessionInfo, SessionToken,
    },
    wire::{
        CAP_INPUT, CAP_VIDEO, CONTROL_ADMISSION_SECONDS, Control, FULL_VIEW_SECONDS, HEADER_LEN,
        Header, InstanceId, Kind, MAX_CONTROL_BODY, MAX_CONTROL_SECONDS, SendSequence, SessionId,
        ViewFinished, WireError, decode_control, encode_control,
    },
};

use crate::{
    EnrolledPeer, Fingerprint, Identity, InputReceipt, ListenerBindError, PairedListener, Role,
    TlsConfigError,
    streams::{DataStreams, PresentationAuthority},
    tls::{
        UNION_ALPN, client_config_with_alpn, provider, session_transport, tap_transport,
        view_transport,
    },
};

pub(crate) const IO_LIMIT: Duration = Duration::from_secs(2);
// A first LAN flight can take longer than an established control exchange.
// Never wait past the transport's own silent-peer budget or retry a dial.
const VIEW_HANDSHAKE_LIMIT: Duration = Duration::from_millis(crate::tls::VIEW_IDLE_MS as u64);
// Before the first RTT sample Quinn can drain for three initial PTOs (~3 s).
const INITIAL_DRAIN_LIMIT: Duration = Duration::from_secs(4);
const HOST_INPUT_SAMPLE_INTERVAL: Duration = Duration::from_millis(100);
const CONTROL_IDLE: Duration = Duration::from_secs(15);
// A live video lane can carry the entire trial without any control traffic.
const VIEW_ONLY_CONTROL_IDLE: Duration = Duration::from_secs(FULL_VIEW_SECONDS + 30);
const INTERACTIVE_CONTROL_IDLE: Duration = Duration::from_secs(MAX_CONTROL_SECONDS + 30);
#[derive(Clone, Copy)]
enum ControlIdle {
    Standard,
    InputLab,
    ViewOnly,
    Interactive,
    ShiftTap,
}

impl ControlIdle {
    fn limit(self) -> Duration {
        match self {
            Self::Standard | Self::ShiftTap => CONTROL_IDLE,
            Self::ViewOnly | Self::InputLab => VIEW_ONLY_CONTROL_IDLE,
            Self::Interactive => INTERACTIVE_CONTROL_IDLE,
        }
    }

    fn alpn(self) -> &'static [u8] {
        match self {
            Self::Interactive => crate::tls::INTERACTIVE_ALPN,
            _ => UNION_ALPN,
        }
    }

    fn view_capabilities(self) -> Option<u32> {
        match self {
            Self::ViewOnly => Some(CAP_VIDEO),
            Self::Interactive => Some(CAP_VIDEO | CAP_INPUT),
            _ => None,
        }
    }

    fn continuous_input(self) -> bool {
        matches!(self, Self::InputLab) || self.interactive()
    }

    fn interactive(self) -> bool {
        matches!(self, Self::Interactive)
    }

    fn allows_host_local_stop(self, capabilities: u32) -> bool {
        matches!(self, Self::Standard) && capabilities & CAP_INPUT != 0
    }

    fn next_host_generation(self, live_view: bool, info: SessionInfo) -> Result<u64, SessionError> {
        match (self, live_view) {
            (Self::Standard | Self::InputLab, false) => {}
            (_, true) if self.view_capabilities() == Some(info.capabilities) => {
                if !(INITIAL_GENERATION..LAST_VIEW_GENERATION).contains(&info.generation) {
                    return Err(SessionError::ViewRecoveryExhausted);
                }
            }
            _ => return Err(SessionError::CapabilityDenied),
        }
        Ok(info
            .generation
            .checked_add(1)
            .ok_or(WireError::SequenceExhausted)?)
    }
}

const NORMAL_CLOSE: u32 = 0;
const FAILED_CLOSE: u32 = 0x100;
const CONTROL_PRIORITY: i32 = 2;

mod clipboard;
pub(crate) use clipboard::{ClipboardBidi, Route, TextOwner};
pub use clipboard::{ClipboardLink, PasteCheck, TextError, TextFrame};
mod client_retirement;
use client_retirement::{ClientOperation, client_operation, interrupt_client_control};
mod interactive;
pub use interactive::InteractiveInput;
use interactive::{GuardSource, Suspension};
mod input_lab;
pub use input_lab::InputLab;
mod logical;
pub use logical::{InputObserver, InputSnapshot, LogicalDesktop};

#[path = "shift_tap.rs"]
mod shift_tap;
pub use shift_tap::{
    ShiftTapHost, ShiftTapHostAcquire, ShiftTapListener, ShiftTapPair, ShiftTapTeardown,
};

#[cfg(test)]
#[path = "host_opening_tests.rs"]
mod host_opening_tests;

/// The two instance IDs must come from trusted local pairing configuration.
#[derive(Clone, Copy)]
pub struct SessionConfig {
    pub local: InstanceId,
    pub expected_peer: InstanceId,
    pub capabilities: u32,
}

fn validate_view_only_addresses(
    host: SocketAddrV4,
    client: Ipv4Addr,
) -> Result<(), SessionFailure> {
    if host.port() == 0 || !host.ip().is_private() || !client.is_private() || *host.ip() == client {
        return Err(SessionFailure::InvalidViewOnlyAddress);
    }
    Ok(())
}

fn instance_from_fingerprint(fingerprint: Fingerprint) -> InstanceId {
    let mut id = *fingerprint
        .as_bytes()
        .first_chunk::<16>()
        .expect("SHA-256 is 32 bytes");
    if id == [0; 16] {
        id[15] = 1; // Reserve zero as invalid; authentication still uses the full leaf.
    }
    id
}

fn view_only_config(local: &Identity, peer: &EnrolledPeer) -> SessionConfig {
    SessionConfig {
        local: instance_from_fingerprint(local.public_peer().fingerprint()),
        expected_peer: instance_from_fingerprint(peer.certificate().fingerprint()),
        capabilities: CAP_VIDEO,
    }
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
    #[error("view stopped before orderly confirmed completion")]
    ViewIncomplete,
    #[error("session operation deadline")]
    Timeout,
    #[error("QUIC handshake deadline")]
    HandshakeTimeout,
    #[error("QUIC handshake failed: {0}")]
    Handshake(#[source] ConnectionError),
    #[error("no paired peer attempted admission before its deadline")]
    AdmissionIdle,
    #[error("local input eligibility vetoed the write")]
    LocalInputVeto,
    #[error("local Shift trial cutoff reached (not proof of host lease expiry)")]
    LocalShiftCutoff,
    #[error("Shift trial received {0:?} instead of its matching AcquireAck")]
    ShiftAcquireUnexpected(ClientUpdate),
    #[error("host input eligibility was not confirmed")]
    HostInputIneligible,
    #[error("interactive input delivery failed")]
    InputFailed,
    #[error("interactive input release failed")]
    InputReleaseFailed,
    #[error("session listener is closed")]
    Closed,
    #[error("another local accept is already in progress")]
    AcceptInProgress,
    #[error("local host command queue is full")]
    CommandPending,
    #[error("localhost IPv4 required")]
    NotLoopback,
    #[error("LAN viewing requires two distinct RFC1918 IPv4 addresses and a nonzero host port")]
    InvalidViewOnlyAddress,
    #[error("Shift tap requires explicit distinct private IPv4 sockets with nonzero ports")]
    InvalidShiftTapPair,
    #[error("unexpected control on the one-shot Shift tap route")]
    ShiftTapProtocol,
    #[error("Shift tap ended before the authorized batch completed")]
    ShiftTapIncomplete,
    #[error("Shift tap opening failed ({opening}); endpoint did not become idle")]
    ShiftTapOpeningIdle { opening: Box<SessionFailure> },
    #[error("could not generate session ID")]
    Random,
    #[error(transparent)]
    Identity(#[from] crate::IdentityError),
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

impl SessionFailure {
    pub fn is_transport_timeout(&self) -> bool {
        matches!(self, Self::Connection(ConnectionError::TimedOut))
    }

    /// A remote application close with Union's normal retirement disposition.
    /// This does not attest to host shutdown ordering, delivery, or cleanup.
    pub fn is_peer_normal_close(&self) -> bool {
        let (code, reason) = retirement_close(None);
        matches!(self, Self::Connection(ConnectionError::ApplicationClosed(close))
            if close.error_code.into_inner() == u64::from(code) && close.reason == reason)
    }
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
    // Only attached by run_logical on an in-memory admission. Keep cleanup
    // in this owner so watchdog, rollover, and Drop cannot bypass it.
    logical: Option<InputObserver>,
    interactive_failed: bool,
    cleanup: Vec<HeldInput>,
    // Independent of the core ledger and the driving future. Pending is also
    // the fail-closed state if the effect boundary unwinds before a receipt.
    key_trial: Option<KeyCustody>,
    trial_listener: Option<Arc<TrialListenerIdentity>>,
    bound_trial: Option<BoundKeyTrial>,
}

// Kept alive by the receipt as well as the listener. Moving either owner
// does not change identity, and this allocation cannot be reused while a
// stale receipt could compare against it.
struct TrialListenerIdentity;

struct BoundKeyTrial {
    token: SessionToken,
    record: Arc<KeyTrialRecord>,
    retired: bool,
    claimed: bool,
}

struct KeyCustody {
    key: HeldInput,
    disposition: KeyDisposition,
    retired: bool,
    record: Option<Arc<KeyTrialRecord>>,
}

impl KeyCustody {
    fn matches(&self, expected: &Arc<KeyTrialRecord>) -> bool {
        self.key == HeldInput::Key(expected.key)
            && self
                .record
                .as_ref()
                .is_some_and(|record| Arc::ptr_eq(record, expected))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyDisposition {
    Pending,
    NoEffect,
    Confirmed { recorded: bool },
    ReleaseUnconfirmed,
}

/// A refused or unconfirmed exact release; the listener keeps unresolved custody.
#[derive(Debug, PartialEq, Eq)]
pub enum KeyCleanupError<E> {
    /// The listener or its most recent trial admission does not match.
    WrongTrial,
    /// The request never ran or its exact admission has not retired.
    NotRetired,
    /// This retirement already spent its sole claim, even on a failed up.
    Spent,
    /// Down was attempted without confirmed custody; no up was offered.
    Unresolved,
    /// The owner vetoed the actual up attempt.
    Ineligible,
    UpRefused(E),
    UpUncertain(E),
}

/// Immediate result of the up effect, not evidence of owned-window delivery.
pub enum KeyUpAttempt<E> {
    /// The one up was unequivocally accepted for insertion.
    Accepted,
    /// Owner eligibility failed before invoking the effect.
    Vetoed,
    Refused(E),
    Uncertain(E),
}

/// Accepted insertion alone leaves custody and the admission fence intact.
#[derive(Debug)]
#[must_use]
pub enum KeyReleaseAttempt {
    NoEffectOwed,
    Pending(PendingKeyRelease),
}

/// An opaque, single-use claim on one accepted up for the original listener,
/// trial and retired admission. Dropping it leaves the listener fenced.
#[must_use]
pub struct PendingKeyRelease {
    record: Arc<KeyTrialRecord>,
    token: SessionToken,
}

impl std::fmt::Debug for PendingKeyRelease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingKeyRelease").finish_non_exhaustive()
    }
}

/// One trial's delivery authority, issued only at creation. The creator must
/// keep it with the original window owner, not the driver, listener or collector.
#[must_use]
pub struct KeyReleaseAttestor(Arc<KeyTrialRecord>);

/// The consumed insertion claim sealed by the original trial's delivery authority.
/// Dropping this without settlement leaves custody fenced.
#[must_use]
pub struct KeyReleaseDelivery(PendingKeyRelease);

impl KeyReleaseAttestor {
    /// Call in the same owner turn only after observing matched Down/Up at the
    /// original, still eligible recipient before the original cutoff.
    ///
    /// Rust checks that the two authorities are exact and consumed once. It
    /// cannot certify OS delivery or make the creator of its own trial honest.
    pub fn attest_delivery(
        self,
        pending: PendingKeyRelease,
    ) -> Result<KeyReleaseDelivery, KeyReleaseConfirmError> {
        if !Arc::ptr_eq(&self.0, &pending.record) {
            return Err(KeyReleaseConfirmError::WrongAttestor);
        }
        Ok(KeyReleaseDelivery(pending))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyReleaseConfirmError {
    WrongAttestor,
    WrongClaim,
}

impl HostState {
    fn new(authority: HostSession) -> Self {
        Self {
            authority,
            logical: None,
            interactive_failed: false,
            cleanup: Vec::new(),
            key_trial: None,
            trial_listener: None,
            bound_trial: None,
        }
    }

    fn bind_key_trial(
        &mut self,
        token: SessionToken,
        record: &Arc<KeyTrialRecord>,
    ) -> Result<(), SessionFailure> {
        self.authority.info(token)?;
        debug_assert!(self.bound_trial.is_none(), "one driver per admission");
        let identity = self
            .trial_listener
            .get_or_insert_with(|| Arc::new(TrialListenerIdentity));
        assert!(
            record.listener.set(identity.clone()).is_ok(),
            "single-use trial request"
        );
        self.bound_trial = Some(BoundKeyTrial {
            token,
            record: record.clone(),
            retired: false,
            claimed: false,
        });
        Ok(())
    }

    fn has_debt(&self) -> bool {
        self.interactive_failed || !self.cleanup.is_empty() || self.key_trial.is_some()
    }

    fn retain_cleanup(
        &mut self,
        cleanup: Vec<HeldInput>,
        ordered_release: Option<(SessionInfo, u64)>,
    ) {
        if let Some(receiver) = &self.logical {
            receiver.release(cleanup, ordered_release);
            return;
        }
        let recorded_key = self.key_trial.as_ref().and_then(|trial| {
            (trial.disposition == KeyDisposition::Confirmed { recorded: true }).then_some(trial.key)
        });
        // Both ledgers can describe the same confirmed down. Keep the trial
        // obligation only in the independently owned, non-retrying slot.
        self.cleanup.extend(
            cleanup
                .into_iter()
                .filter(|input| Some(*input) != recorded_key),
        );
    }

    fn admit(
        &mut self,
        header: &Header,
        open: Control,
        fresh_session_id: impl FnOnce() -> Result<SessionId, SessionFailure>,
    ) -> Result<Admission, SessionFailure> {
        if self.has_debt() {
            return Err(SessionFailure::Rejected(Reject::Busy));
        }
        let admission = self.authority.admit(header, open, fresh_session_id()?)?;
        // A successful successor invalidates any unclaimed no-effect receipt.
        self.bound_trial = None;
        Ok(admission)
    }

    // Called with the listener state locked: relinquishing the core admission
    // and taking custody of its release obligations are one transition.
    fn disconnect_owner(&mut self, token: SessionToken) {
        let cleanup = self
            .authority
            .disconnect(token)
            .expect("owned admission token");
        self.retain_cleanup(cleanup, None);
        self.logical = None;
        if let Some(trial) = &mut self.key_trial {
            if trial.disposition == KeyDisposition::NoEffect {
                self.key_trial = None;
            } else {
                trial.retired = true;
            }
        }
        if let Some(bound) = &mut self.bound_trial
            && bound.token == token
        {
            bound.retired = true;
        }
    }

    // The exclusive listener owner calls this after retirement. Claim before
    // offering any effect; an unwind or a lost capability cannot unspend it.
    fn attempt_key_release<E>(
        &mut self,
        receipt: &KeyTrialReceipt,
        up: impl FnOnce(Key) -> KeyUpAttempt<E>,
    ) -> Result<KeyReleaseAttempt, KeyCleanupError<E>> {
        let Some(identity) = receipt.0.listener.get() else {
            return Err(if self.key_trial.is_none() {
                KeyCleanupError::NotRetired
            } else {
                KeyCleanupError::WrongTrial
            });
        };
        if !self
            .trial_listener
            .as_ref()
            .is_some_and(|listener| Arc::ptr_eq(listener, identity))
        {
            return Err(KeyCleanupError::WrongTrial);
        }
        let bound = self
            .bound_trial
            .as_mut()
            .filter(|bound| Arc::ptr_eq(&bound.record, &receipt.0))
            .ok_or(KeyCleanupError::WrongTrial)?;
        if !bound.retired {
            return Err(KeyCleanupError::NotRetired);
        }
        if std::mem::replace(&mut bound.claimed, true) {
            return Err(KeyCleanupError::Spent);
        }
        let Some(trial) = &mut self.key_trial else {
            return match receipt.accounting() {
                None | Some(KeyDownAccounting::NoEffect) => Ok(KeyReleaseAttempt::NoEffectOwed),
                Some(_) => Err(KeyCleanupError::Unresolved),
            };
        };
        if !trial.matches(&receipt.0) {
            return Err(KeyCleanupError::WrongTrial);
        }
        if !trial.retired || !matches!(trial.disposition, KeyDisposition::Confirmed { .. }) {
            return Err(KeyCleanupError::Unresolved);
        }
        trial.disposition = KeyDisposition::ReleaseUnconfirmed;
        let token = bound.token;
        match up(receipt.0.key) {
            KeyUpAttempt::Accepted => Ok(KeyReleaseAttempt::Pending(PendingKeyRelease {
                record: receipt.0.clone(),
                token,
            })),
            KeyUpAttempt::Vetoed => Err(KeyCleanupError::Ineligible),
            KeyUpAttempt::Refused(error) => Err(KeyCleanupError::UpRefused(error)),
            KeyUpAttempt::Uncertain(error) => Err(KeyCleanupError::UpUncertain(error)),
        }
    }

    fn confirm_key_release(
        &mut self,
        KeyReleaseDelivery(pending): KeyReleaseDelivery,
    ) -> Result<(), KeyReleaseConfirmError> {
        // The record also holds the original listener identity alive. Check
        // both identities and the retired token, not an address or key alone.
        let same_listener = self
            .trial_listener
            .as_ref()
            .zip(pending.record.listener.get())
            .is_some_and(|(listener, original)| Arc::ptr_eq(listener, original));
        let same_admission = self.bound_trial.as_ref().is_some_and(|bound| {
            bound.retired
                && bound.claimed
                && bound.token == pending.token
                && Arc::ptr_eq(&bound.record, &pending.record)
        });
        let same_debt = self.key_trial.as_ref().is_some_and(|trial| {
            trial.retired
                && trial.disposition == KeyDisposition::ReleaseUnconfirmed
                && trial.matches(&pending.record)
        });
        if !(same_listener && same_admission && same_debt) {
            return Err(KeyReleaseConfirmError::WrongClaim);
        }
        self.key_trial = None;
        Ok(())
    }

    fn release_cleanup<E>(
        &mut self,
        mut release: impl FnMut(HeldInput) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut first_error = None;
        self.cleanup.retain(|input| match release(*input) {
            Ok(()) => false,
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
                true
            }
        });
        first_error.map_or(Ok(()), Err)
    }

    fn release_cleanup_by_priority<E>(
        &mut self,
        priority: impl Fn(&HeldInput) -> u8,
        release: impl FnMut(HeldInput) -> Result<(), E>,
    ) -> Result<(), E> {
        self.cleanup.sort_by_key(priority);
        self.release_cleanup(release)
    }
}

/// Owns the sole host arbiter and its private B1 listener.
pub struct SessionListener {
    paired: PairedListener,
    control_idle: ControlIdle,
    state: Mutex<HostState>,
    accepting: AsyncMutex<()>,
}

impl SessionListener {
    pub fn bind_loopback(
        host: &Identity,
        client: &EnrolledPeer,
        config: SessionConfig,
    ) -> Result<Self, SessionFailure> {
        Self::bind_paired(config, ControlIdle::Standard, || {
            PairedListener::bind_session_loopback(host, client)
        })
    }

    /// Opt in to view-only service on one explicit RFC1918 IPv4 address and port.
    /// Accept only the enrolled client from `client_ip`, a distinct RFC1918 address.
    /// Call from a Tokio runtime, and only after the user has authorized this LAN listener.
    pub fn bind_view_only(
        bind: SocketAddrV4,
        client_ip: Ipv4Addr,
        host: &Identity,
        client: &EnrolledPeer,
    ) -> Result<Self, SessionFailure> {
        validate_view_only_addresses(bind, client_ip)?;
        Self::bind_paired(
            view_only_config(host, client),
            ControlIdle::ViewOnly,
            || PairedListener::bind_session_view(bind, client_ip, host, client, UNION_ALPN),
        )
    }

    fn bind_paired(
        config: SessionConfig,
        control_idle: ControlIdle,
        bind: impl FnOnce() -> Result<PairedListener, ListenerBindError>,
    ) -> Result<Self, SessionFailure> {
        let authority = HostSession::new(config.local, config.expected_peer, config.capabilities)?;
        Ok(Self {
            paired: bind()?,
            control_idle,
            state: Mutex::new(HostState::new(authority)),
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

    /// After the borrowed [`HostConnection`] is consumed or dropped, attempt
    /// each retained release once in ledger order, without holding the mutex.
    /// `release` must return `Ok(())` only after confirming the release.
    /// Failed releases stay owned by the listener and block admission until
    /// an explicit retry confirms them. Return the first error after attempting
    /// all entries; `Ok(())` means no cleanup remains.
    pub fn release_cleanup<E>(
        &mut self,
        release: impl FnMut(HeldInput) -> Result<(), E>,
    ) -> Result<(), E> {
        self.state
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .release_cleanup(release)
    }

    /// After the borrowed [`HostConnection`] is consumed or dropped, explicitly
    /// order only the retained release obligations by ascending caller-supplied
    /// priority. The selector must be deterministic and side-effect-free;
    /// ties keep their current order. Ordering creates no new events or authority.
    ///
    /// As with [`Self::release_cleanup`], neither callback runs under a mutex
    /// guard. Attempt each owed release once and return the first error in
    /// attempt order. Failed entries stay in that order and block admission
    /// until explicitly confirmed. `Ok(())` means no cleanup remains, based only
    /// on the release callback's confirmations.
    pub fn release_cleanup_by_priority<E>(
        &mut self,
        priority: impl Fn(&HeldInput) -> u8,
        release: impl FnMut(HeldInput) -> Result<(), E>,
    ) -> Result<(), E> {
        self.state
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .release_cleanup_by_priority(priority, release)
    }

    /// Claim this receipt's exact retired admission once (including empty).
    /// Call after consuming the original borrowed connection. `up` runs outside
    /// the mutex under exclusive listener ownership: no pumping or awaiting.
    /// An accepted insertion returns a pending claim, never a confirmed release.
    pub fn attempt_key_trial_release<E>(
        &mut self,
        receipt: &KeyTrialReceipt,
        up: impl FnOnce(Key) -> KeyUpAttempt<E>,
    ) -> Result<KeyReleaseAttempt, KeyCleanupError<E>> {
        self.state
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .attempt_key_release(receipt, up)
    }

    /// Settle the retired admission with one owner-attested delivery, not merely
    /// an accepted insertion. This does not certify native delivery or change
    /// the trial's terminal, Down accounting, or teardown result.
    ///
    /// The public insertion claim alone cannot confirm a release:
    /// ```compile_fail,E0308
    /// use union_net::{KeyReleaseConfirmError, PendingKeyRelease, SessionListener};
    /// const _: fn(&mut SessionListener, PendingKeyRelease) -> Result<(), KeyReleaseConfirmError> =
    ///     SessionListener::confirm_key_trial_release;
    /// ```
    pub fn confirm_key_trial_release(
        &mut self,
        delivery: KeyReleaseDelivery,
    ) -> Result<(), KeyReleaseConfirmError> {
        self.state
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .confirm_key_release(delivery)
    }

    /// No protocol or native guard release debt may survive a foreground
    /// worker replacement, including cancellation of a pending driver.
    pub fn releases_clear(&self) -> bool {
        !self.state().has_debt()
    }

    /// Close transport and drain the B1 endpoint driver (bounded). Each
    /// accepted host connection drains its own application state on run exit
    /// or Drop. A closed listener cannot admit further sessions.
    pub async fn shutdown(&self) -> Result<(), SessionFailure> {
        self.paired.close(NORMAL_CLOSE.into(), b"shutdown");
        let limit = if self.control_idle.view_capabilities().is_some() {
            INITIAL_DRAIN_LIMIT
        } else {
            IO_LIMIT
        };
        timeout(limit, self.paired.wait_idle())
            .await
            .map_err(|_| SessionFailure::Timeout)
    }

    /// Wait for one authenticated B1 attempt and perform the application handshake.
    /// No pending connection or unauthenticated endpoint escapes this method.
    pub async fn accept(&self) -> Result<HostConnection<'_>, SessionFailure> {
        self.accept_inner(None, async {
            Ok(
                paired_accept_timeout(self.control_idle, self.paired.accept())
                    .await
                    .map_err(|_| SessionFailure::Timeout)?
                    .ok_or(SessionFailure::Closed)??,
            )
        })
        .await
    }

    /// No cutoff means the foreground owner can wait indefinitely for the
    /// first eligible source. TLS and OPEN always have finite deadlines.
    pub async fn accept_managed(
        &self,
        cutoff: Option<Instant>,
        attempted: impl FnOnce(),
    ) -> Result<HostConnection<'_>, SessionFailure> {
        self.accept_inner(
            cutoff,
            managed_flight(cutoff, self.paired.next_attempt(), attempted),
        )
        .await
    }

    async fn accept_inner(
        &self,
        cutoff: Option<Instant>,
        flight: impl Future<Output = Result<Connection, SessionFailure>>,
    ) -> Result<HostConnection<'_>, SessionFailure> {
        let _accepting = self
            .accepting
            .try_lock()
            .map_err(|_| SessionFailure::AcceptInProgress)?;
        let connection = flight.await?;
        let mut owner = HostOwner {
            listener: self,
            link: Link(connection),
            token: None,
        };
        let opening = async {
            let (mut send, mut receive) = owner.link.0.accept_bi().await?;
            send.set_priority(CONTROL_PRIORITY)?;
            let (header, open) = read_control(&mut receive, ControlIdle::Standard).await?;
            if let Some(expected) = self.control_idle.view_capabilities()
                && !matches!(open, Control::Open { capabilities, .. } if capabilities == expected)
            {
                return Err(SessionError::CapabilityDenied.into());
            }
            if matches!(self.control_idle, ControlIdle::ShiftTap)
                && (!matches!(
                    open,
                    Control::Open {
                        capabilities: CAP_INPUT,
                        ..
                    }
                ) || !self
                    .paired
                    .matches_tap_source(owner.link.0.remote_address()))
            {
                return Err(SessionFailure::ShiftTapProtocol);
            }
            let info = owner
                .finish_opening(&header, open, fresh_session_id, async |welcome| {
                    send.write_all(welcome.as_slice()).await?;
                    Ok(())
                })
                .await?;
            Ok((send, receive, info))
        };
        let opening_deadline = Instant::now() + IO_LIMIT;
        let (send, receive, info) = match timeout_at(
            cutoff.map_or(opening_deadline, |at| at.min(opening_deadline)),
            opening,
        )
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
        let data = DataStreams::new(&owner.link.0, Role::Host, info, self.control_idle.alpn());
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
            trial_bound: false,
        })
    }
}

// Budget only the wait for PairedListener's authenticated attempt, not OPEN.
fn paired_accept_timeout<F: Future>(mode: ControlIdle, accept: F) -> tokio::time::Timeout<F> {
    let limit = match mode {
        ControlIdle::ShiftTap => Duration::from_secs(120),
        ControlIdle::Interactive => Duration::from_secs(CONTROL_ADMISSION_SECONDS),
        _ => CONTROL_IDLE,
    };
    timeout(limit, accept)
}

async fn managed_flight<T, F: IntoFuture<Output = Result<T, ConnectionError>>>(
    cutoff: Option<Instant>,
    waiting: impl Future<Output = Option<F>>,
    attempted: impl FnOnce(),
) -> Result<T, SessionFailure> {
    let incoming = match cutoff {
        Some(at) => deadline_first(at, waiting)
            .await
            .ok_or(SessionFailure::AdmissionIdle)?,
        None => waiting.await,
    }
    .ok_or(SessionFailure::Closed)?;
    attempted();
    let end = cutoff.unwrap_or_else(|| Instant::now() + VIEW_HANDSHAKE_LIMIT);
    deadline_first(end, incoming.into_future())
        .await
        .ok_or(SessionFailure::Timeout)?
        .map_err(Into::into)
}

async fn deadline_first<F: Future>(cutoff: Instant, future: F) -> Option<F::Output> {
    if Instant::now() >= cutoff {
        return None;
    }
    tokio::select! {
        biased;
        () = sleep_until(cutoff) => None,
        result = future => (Instant::now() < cutoff).then_some(result),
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

struct Link<L: HostOpeningLink = Connection>(L);
impl<L: HostOpeningLink> Link<L> {
    fn fail(&self, failure: &SessionFailure) {
        self.close_failure(failure_close_code(failure));
    }

    fn close_failure(&self, code: u32) {
        self.0.close(code.into(), b"session rejected or retired");
    }
}
impl<L: HostOpeningLink> Drop for Link<L> {
    fn drop(&mut self) {
        self.0.close(NORMAL_CLOSE.into(), b"session ended");
    }
}

// Only application-opening effects are replaceable. The actual accept caller
// obtains its Quinn connection from PairedListener's completed mTLS first.
trait HostOpeningState {
    fn state(&self) -> MutexGuard<'_, HostState>;
}
impl HostOpeningState for SessionListener {
    fn state(&self) -> MutexGuard<'_, HostState> {
        SessionListener::state(self)
    }
}
trait HostOpeningLink {
    fn close_reason(&self) -> Option<ConnectionError>;
    fn close(&self, code: quinn::VarInt, reason: &[u8]);
}
impl HostOpeningLink for Connection {
    fn close_reason(&self) -> Option<ConnectionError> {
        Connection::close_reason(self)
    }
    fn close(&self, code: quinn::VarInt, reason: &[u8]) {
        Connection::close(self, code, reason);
    }
}

struct HostOwner<'a, S: HostOpeningState = SessionListener, L: HostOpeningLink = Connection> {
    listener: &'a S,
    link: Link<L>,
    token: Option<SessionToken>,
}
impl<S: HostOpeningState, L: HostOpeningLink> HostOwner<'_, S, L> {
    // Post-auth application seam, shared by accept and in-process tests. This
    // cannot perform authentication or construct a transport/session runtime.
    async fn finish_opening(
        &mut self,
        header: &Header,
        open: Control,
        fresh: impl FnOnce() -> Result<SessionId, SessionFailure>,
        welcome: impl AsyncFnOnce(EncodedControl) -> Result<(), SessionFailure>,
    ) -> Result<SessionInfo, SessionFailure> {
        let (info, frame) = {
            let mut state = self.listener.state();
            let admission = state.admit(header, open, fresh)?;
            // Own retirement before any encoding failure or Welcome await.
            self.token = Some(admission.token);
            (state.authority.info(admission.token)?, admission.welcome)
        };
        welcome(EncodedControl::new(
            info.generation,
            HANDSHAKE_SEQUENCE,
            frame,
        )?)
        .await?;
        // Catch a peer shutdown already visible when the local write completes.
        if let Some(error) = self.link.0.close_reason() {
            return Err(error.into());
        }
        Ok(info)
    }

    fn token(&self) -> SessionToken {
        self.token.expect("admitted connection owns its token")
    }

    fn release(&mut self) {
        if let Some(token) = self.token.take() {
            self.listener.state().disconnect_owner(token);
        }
    }
}

impl<S: HostOpeningState, L: HostOpeningLink> Drop for HostOwner<'_, S, L> {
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
    /// Queue a host-local request, not an acknowledgment. Observe generation
    /// publication before opening its data lane. In `run_view`, retire the old
    /// video reference chain before each request. A second advance requires
    /// healthy progress on the first successor; no third advance is allowed.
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

/// Result of opting in to the host-local stop driver.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostRunOutcome {
    /// The ordinary control driver ended normally, as in [`HostConnection::run`].
    ControlEnded,
    /// The local stop was observed and the connection retired. The listener
    /// owns any owed releases; this does not confirm that they were performed.
    LocalStop,
}

/// Drive on the caller's task. The control future is scoped to the driver call;
/// all data I/O is owned by this connection and synchronously drained on exit or
/// cancellation, before returning its admission token to the listener.
pub struct HostConnection<'a> {
    owner: HostOwner<'a>,
    data: DataStreams,
    control: Option<ControlStreams>,
    runtime: HostRuntime,
    advance: mpsc::Sender<()>,
    commands: mpsc::Receiver<()>,
    trial_bound: bool,
}
impl Drop for HostConnection<'_> {
    fn drop(&mut self) {
        let incomplete = match self.owner.listener.control_idle {
            ControlIdle::ShiftTap => Some(SessionFailure::ShiftTapIncomplete),
            ControlIdle::Interactive => Some(SessionFailure::ViewIncomplete),
            _ => None,
        };
        self.retire(incomplete.as_ref());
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
        // Never grant a continuous input lease without its receiver attached.
        if self.owner.listener.control_idle.continuous_input() {
            return Err(SessionError::CapabilityDenied.into());
        }
        let result = match self.drive(false, pending()).await {
            Err(ref failure) if is_normal_end(failure) => Ok(()),
            result => result,
        };
        self.retire(result.as_ref().err());
        result
    }

    /// Drive a standard session with negotiated input capability until normal
    /// control completion, an error, or a host-owned local stop.
    ///
    /// `stop` must be nonblocking and resolve only to request retirement. Its
    /// readiness wins over control work on that poll, including when a control
    /// read or write was pending. Before teardown, a stop reports `LocalStop`
    /// only if Quinn has no close reason recorded on this host connection.
    /// This is a conservative host-local observation, not peer acknowledgement
    /// or proof of remote ordering: an undelivered peer close is not knowable.
    /// Work already performed is not undone.
    /// The connection is consumed; retirement and transfer of any owed releases
    /// to the listener precede the result. This does not perform native releases.
    /// A session outside this mode is retired with a capability error, without
    /// polling the stop or driving control.
    pub async fn run_until_local_stop(
        mut self,
        stop: impl Future<Output = ()>,
    ) -> Result<HostRunOutcome, SessionFailure> {
        let result = if self
            .owner
            .listener
            .control_idle
            .allows_host_local_stop(self.info().capabilities)
        {
            // The drive borrows self mutably. Keep a second handle to the
            // exact same Quinn connection for the terminal close observation.
            let connection = self.owner.link.0.clone();
            drive_until_local_stop(stop, self.drive(false, pending()), || {
                connection.close_reason()
            })
            .await
        } else {
            Err(SessionError::CapabilityDenied.into())
        };
        // The scoped drive (including any partial framed I/O) has been dropped.
        // On cancellation, it is also dropped before HostConnection::drop
        // retires this same connection and relinquishes its token.
        self.retire(result.as_ref().err());
        result
    }

    /// As `run_until_local_stop`, with a synchronous host-owned observation
    /// before lease grant, active input and heartbeat, and independently while
    /// a lease is outstanding. A negative or unknown sample retires the exact
    /// connection. It is not a local-stop notification or a native input permit.
    /// The 100 ms cadence is a monotonic scheduler bound, not a native-call
    /// timeout or a guarantee against transitions between samples.
    /// `eligible` must be bounded and must recheck the owner and any stop
    /// observed during the sample. No task is spawned; a non-Send owner can
    /// use this variant without changing the portable drivers' Send bounds.
    pub async fn run_until_local_stop_guarded(
        mut self,
        stop: impl Future<Output = ()>,
        eligible: impl FnMut() -> bool,
    ) -> Result<HostRunOutcome, SessionFailure> {
        let result = if self
            .owner
            .listener
            .control_idle
            .allows_host_local_stop(self.info().capabilities)
        {
            let connection = self.owner.link.0.clone();
            drive_until_guarded_stop(
                stop,
                self.drive_with_guard(false, pending(), Some(HostInputGuard::new(eligible))),
                || connection.close_reason(),
            )
            .await
        } else {
            Err(SessionError::CapabilityDenied.into())
        };
        self.retire(result.as_ref().err());
        result
    }

    /// Drive one already-admitted, consented key trial on this exact Standard
    /// connection with negotiated `CAP_INPUT`. The down callback receives only the checked
    /// physical key. Matching up closes admission and is not replayed inline.
    /// `stop` wakes this driver; `stopped` is its sticky, non-reentrant owner
    /// veto (including loss/deadline). `eligible` separately checks the live
    /// input owner. None of these observations roll back an attempted effect.
    /// Dropping this future retires the connection without polling it again.
    pub async fn run_key_trial(
        mut self,
        request: KeyTrialRun,
        stop: impl Future<Output = ()>,
        stopped: impl Fn() -> bool,
        mut eligible: impl FnMut() -> bool,
        down: impl FnMut(Key) -> KeyDownEffect,
    ) {
        let record = request.0;
        // Keep captures (including the eligible sampler) outside the driving
        // future. No caller-owned destructor runs before retaining its result.
        let mut trial = KeyReceiptTrial {
            key: record.key,
            down,
            stopped,
            accounting: None,
            record: Some(record.clone()),
        };
        let binding = if self
            .owner
            .listener
            .control_idle
            .allows_host_local_stop(self.info().capabilities)
        {
            self.owner
                .listener
                .state()
                .bind_key_trial(self.owner.token(), &record)
        } else {
            Err(SessionError::CapabilityDenied.into())
        };
        self.trial_bound = binding.is_ok();
        // Keep even the stop future outside the drive's disposal, so normal
        // retirement can use the recorded failure before caller-owned Drop.
        tokio::pin!(stop);
        let terminal = match binding {
            Err(error) => record.terminal.get_or_init(|| Err(error)),
            Ok(()) => {
                let connection = self.owner.link.0.clone();
                retain_key_trial_terminal(
                    &record,
                    &mut stop,
                    self.drive_control(
                        false,
                        pending(),
                        Some(HostInputGuard::new(&mut eligible)),
                        Some(&mut trial),
                    ),
                    || connection.close_reason(),
                )
                .await
            }
        };
        self.retire(terminal.as_ref().err());
    }

    /// The caller resolves `finished` only after capture close, encoder drain
    /// and acknowledged FIN of the final video lane. After a host-local restart,
    /// wait for its generation publication; report `frames_published` for that
    /// lane only. Only this authenticated owner can transmit the fixed receipt.
    /// `revoke` closes native admission before data teardown.
    pub async fn run_view(
        mut self,
        finished: impl Future<Output = Option<ViewFinished>>,
        revoke: impl FnOnce(),
    ) -> Result<(), SessionFailure> {
        let result = if matches!(self.owner.listener.control_idle, ControlIdle::ViewOnly)
            && self.info().capabilities == CAP_VIDEO
        {
            match self.drive(true, finished).await {
                Err(ref error) if is_normal_end(error) => Err(SessionFailure::ViewIncomplete),
                result => result,
            }
        } else {
            Err(SessionError::CapabilityDenied.into())
        };
        revoke();
        self.retire(result.as_ref().err());
        result
    }

    fn retire(&mut self, failure: Option<&SessionFailure>) {
        if self.control.is_none() {
            return;
        }
        let trial = self.trial_bound;
        self.data.retire(|| {
            self.commands.close();
            if !trial {
                self.runtime.clear_lease();
            }
        });
        close_link(&self.owner.link, failure);
        drop(self.control.take());
        self.owner.release();
        if trial {
            self.runtime.clear_lease();
        }
    }

    async fn drive(
        &mut self,
        live_view: bool,
        finished: impl Future<Output = Option<ViewFinished>>,
    ) -> Result<(), SessionFailure> {
        self.drive_with_guard(live_view, finished, None::<HostInputGuard<fn() -> bool>>)
            .await
    }

    async fn drive_with_guard<F: GuardSource>(
        &mut self,
        live_view: bool,
        finished: impl Future<Output = Option<ViewFinished>>,
        guard: Option<HostInputGuard<F>>,
    ) -> Result<(), SessionFailure> {
        self.drive_control(
            live_view,
            finished,
            guard,
            None::<&mut KeyReceiptTrial<fn(Key) -> KeyDownEffect, fn() -> bool>>,
        )
        .await
        .map(|end| debug_assert!(end.is_none()))
    }

    // The result describes why driving ended, not whether the trial succeeded.
    // The trial owner retains accounting across this return and exclusive drain.
    async fn drive_control(
        &mut self,
        live_view: bool,
        finished: impl Future<Output = Option<ViewFinished>>,
        mut guard: Option<HostInputGuard<impl GuardSource>>,
        trial: Option<&mut KeyReceiptTrial<impl FnMut(Key) -> KeyDownEffect, impl Fn() -> bool>>,
    ) -> Result<Option<KeyTrialEnd>, SessionFailure> {
        // Only a guarded, standard, input-capable owner can offer a trial.
        let mut trial = trial.filter(|_| {
            guard.is_some()
                && !live_view
                && self
                    .owner
                    .listener
                    .control_idle
                    .allows_host_local_stop(self.info().capabilities)
        });
        let close = || self.owner.link.0.close_reason();
        let receipts = self.owner.listener.control_idle.continuous_input();
        tokio::pin!(finished);
        let mut last_cursor = None;
        let streams = self.control.as_mut().expect("run owns control streams");
        loop {
            // Reuse the identical read across local commands and watchdog ticks:
            // dropping and restarting it would interpret a frame suffix as a header.
            let read = read_control(&mut streams.receive, self.owner.listener.control_idle);
            tokio::pin!(read);
            let (header, control) = loop {
                // Keep the exact pending read. Without a lease there is no
                // watchdog to tell the viewer about capture-side switches.
                let mut idle_sample = None;
                if self.runtime.deadline.is_none()
                    && let Some(guard) = guard.as_mut()
                    && let Some(count) = guard.interruptions()
                {
                    if count != guard.reported {
                        self.data.stop_audio();
                        let info = self.runtime.status.borrow().info;
                        self.runtime
                            .send(
                                &self.owner,
                                &mut streams.send,
                                info.generation,
                                Control::InputReceipt {
                                    session: info.session,
                                    receipt: InputReceipt::DesktopUnavailable(
                                        guard.capture_fence_us(),
                                    ),
                                },
                            )
                            .await?;
                        guard.reported = count;
                    }
                    idle_sample = Some(Instant::now() + HOST_INPUT_SAMPLE_INTERVAL);
                } else if self.runtime.deadline.is_some()
                    && let Some(Control::Cursor { lease_id, .. }) = last_cursor
                    && self.runtime.status.borrow().lease_id == Some(lease_id)
                    && let Some(input) = &guard
                {
                    // The final pointer settles after its message. Observe
                    // changes on the existing guard tick, without replacing
                    // an in-progress control read or renewing the lease.
                    idle_sample = Some(input.next_sample);
                }
                let event = guarded_turn(guard.as_mut(), self.runtime.deadline.is_some(), Some(HostControlTurn::Suspended), async {
                    tokio::select! {
                        biased;
                        error = self.owner.link.0.closed() => Err(error.into()),
                        () = poll_fn(|_| if trial.as_ref().is_some_and(|trial| (trial.stopped)()) {
                            Poll::Ready(())
                        } else {
                            Poll::Pending
                        }), if trial.is_some() => Ok(HostControlTurn::LocalStop),
                        () = wait_deadline(self.runtime.deadline) => Ok(HostControlTurn::Watchdog),
                        () = wait_deadline(idle_sample) => Ok(HostControlTurn::IdleSample),
                        terminal = &mut finished => Ok(HostControlTurn::Finished(terminal)),
                        event = async {
                            // Local requests and peer frames share service fairly;
                            // close and the watchdog retain priority over both.
                            tokio::select! {
                                command = self.commands.recv() => command.map(|()| HostControlTurn::Advance).ok_or(SessionFailure::Closed),
                                frame = &mut read => frame.map(HostControlTurn::Frame),
                            }
                        } => event,
                    }
                }).await;
                if let Some(trial) = trial.as_ref()
                    && matches!(
                        event,
                        Ok(HostControlTurn::LocalStop) | Err(SessionFailure::HostInputIneligible)
                    )
                    && let Some(end) = key_trial_end(&trial.stopped, &close, None)?
                {
                    return Ok(Some(end));
                }
                let event = match event {
                    Err(ref error) if trial.is_some() && is_normal_end(error) => {
                        return Ok(Some(KeyTrialEnd::ControlEnded));
                    }
                    event => event?,
                };
                match event {
                    HostControlTurn::LocalStop => unreachable!("key trial stop is sticky"),
                    HostControlTurn::IdleSample => {
                        let active = *self.runtime.status.borrow();
                        if let Some(Control::Cursor { lease_id, .. }) = last_cursor
                            && active.lease_id == Some(lease_id)
                            && let Some(input) = guard.as_mut()
                            && let Some(hint) = input.cursor_update(active, &mut last_cursor)
                        {
                            self.runtime
                                .send_with_guard(
                                    &self.owner,
                                    &mut streams.send,
                                    active.info.generation,
                                    hint,
                                    Some(input),
                                    None::<TrialAckFence>,
                                )
                                .await?;
                        }
                        continue;
                    }
                    HostControlTurn::Watchdog | HostControlTurn::Suspended => {
                        if trial.is_some() {
                            self.runtime
                                .watchdog(self.owner.listener.state(), self.owner.token())?;
                            return Ok(Some(KeyTrialEnd::Expired));
                        }
                        let previous = receipts.then(|| *self.runtime.status.borrow());
                        let desktop_paused = match guard.as_mut() {
                            Some(guard) => guard.settle_input()?,
                            None => false,
                        };
                        if matches!(event, HostControlTurn::Suspended) {
                            let mut state = self.owner.listener.state();
                            let cleanup = state.authority.suspend_interactive_input(
                                self.owner.token(),
                                self.runtime.now_ms()?,
                            )?;
                            state.retain_cleanup(cleanup, None);
                            drop(state);
                            self.runtime.clear_lease();
                        } else {
                            self.runtime
                                .watchdog(self.owner.listener.state(), self.owner.token())?;
                        }
                        if let Some(HostStatus {
                            info,
                            lease_id: Some(id),
                            ..
                        }) = previous
                        {
                            let receipt = if desktop_paused {
                                guard
                                    .as_mut()
                                    .expect("desktop pause requires interactive guard")
                                    .reporting_pause(id)
                            } else {
                                InputReceipt::Released(id)
                            };
                            self.runtime
                                .send(
                                    &self.owner,
                                    &mut streams.send,
                                    info.generation,
                                    Control::InputReceipt {
                                        session: info.session,
                                        receipt,
                                    },
                                )
                                .await?;
                        }
                    }
                    HostControlTurn::Frame(frame) => break frame,
                    HostControlTurn::Advance => {
                        if trial.is_some() {
                            // A held trial down must retire under the original
                            // admission, not linger across a display rollover.
                            return Ok(Some(KeyTrialEnd::Revoked));
                        }
                        interactive::release(guard.as_mut())?;
                        self.runtime
                            .advance(&self.owner, &self.data, &mut streams.send, live_view)
                            .await?
                    }
                    HostControlTurn::Finished(terminal) => {
                        interactive::release(guard.as_mut())?;
                        self.runtime.clear_lease();
                        let terminal = terminal.ok_or(SessionFailure::ViewIncomplete)?;
                        let info = self
                            .owner
                            .listener
                            .state()
                            .authority
                            .info(self.owner.token())?;
                        if terminal.session != info.session {
                            return Err(SessionError::WrongSession.into());
                        }
                        if matches!(self.owner.listener.control_idle, ControlIdle::ViewOnly)
                            && terminal.requested_seconds > FULL_VIEW_SECONDS
                        {
                            return Err(WireError::InvalidControl.into());
                        }
                        if !(INITIAL_GENERATION..=LAST_VIEW_GENERATION).contains(&info.generation) {
                            return Err(SessionError::ViewRecoveryExhausted.into());
                        }
                        // Completion and a queued rollover cannot both win. Seal
                        // the local queue under the same fence as try_send.
                        let command_pending = self
                            .data
                            .with_live(|| {
                                self.commands.close();
                                self.commands.try_recv().is_ok()
                            })
                            .ok_or(SessionFailure::ViewIncomplete)?;
                        if command_pending {
                            return Err(SessionFailure::ViewIncomplete);
                        }
                        // The viewer retires its text stream on receipt, before
                        // QUIC close. That reset must not look like a live fault.
                        self.data.fence_clipboard();
                        self.data.fence_files();
                        self.runtime
                            .send(
                                &self.owner,
                                &mut streams.send,
                                info.generation,
                                Control::ViewFinished(terminal),
                            )
                            .await?;
                        // A normal peer close before this send is not success.
                        let close = timeout(IO_LIMIT, self.owner.link.0.closed())
                            .await
                            .map_err(|_| SessionFailure::Timeout)?;
                        return match close {
                            ConnectionError::ApplicationClosed(ref close)
                                if close.error_code.into_inner() == u64::from(NORMAL_CLOSE) =>
                            {
                                Ok(None)
                            }
                            error => Err(error.into()),
                        };
                    }
                }
            };
            let ack = if let Control::DesktopPulse { session } = control {
                if !live_view || !self.owner.listener.control_idle.interactive() {
                    return Err(SessionError::CapabilityDenied.into());
                }
                let result = self.owner.listener.state().authority.desktop_pulse(
                    self.owner.token(),
                    &header,
                    session,
                );
                match result {
                    Ok(()) => Some(control),
                    Err(error) if ignorable(error) => None,
                    Err(error) => return Err(error.into()),
                }
            } else if let (Some(trial), Some(guard)) = (trial.as_deref_mut(), guard.as_mut()) {
                match self.runtime.receive_trial_turn(
                    || self.owner.listener.state(),
                    self.owner.token(),
                    (header, control),
                    guard,
                    trial,
                    close,
                )? {
                    HostFrame::Next(ack) => ack,
                    HostFrame::End(end) => return Ok(Some(end)),
                }
            } else {
                let previous = receipts.then(|| *self.runtime.status.borrow());
                let HostFrame::Next(reply) = self.runtime.receive_with_receipt_sink(
                    || self.owner.listener.state(),
                    self.owner.token(),
                    (header, control),
                    guard.as_mut(),
                    None::<&mut KeyReceiptTrial<fn(Key) -> KeyDownEffect, fn() -> bool>>,
                    close,
                )?
                else {
                    unreachable!("no key trial")
                };
                reply.or_else(|| {
                    previous.and_then(|before| {
                        let id = before.lease_id?;
                        let current = self.runtime.status.borrow();
                        let receipt = if current.lease_id.is_none() {
                            if let Some(guard) = guard
                                .as_mut()
                                .filter(|g| g.fence == Some(Suspension::Desktop))
                            {
                                guard.reporting_pause(id)
                            } else {
                                InputReceipt::Released(id)
                            }
                        } else if current.heartbeats != before.heartbeats {
                            InputReceipt::Renewed(id)
                        } else {
                            return None;
                        };
                        Some(Control::InputReceipt {
                            session: before.info.session,
                            receipt,
                        })
                    })
                })
            };
            let ack = ack.or_else(|| {
                let Control::Pointer {
                    session, lease_id, ..
                } = control
                else {
                    return None;
                };
                let active = *self.runtime.status.borrow();
                if active.lease_id != Some(lease_id)
                    || active.info.session != session
                    || active.info.generation != header.generation
                {
                    return None;
                }
                guard.as_mut()?.cursor_update(active, &mut last_cursor)
            });
            if let Some(ack) = ack {
                let ack_fence = trial.as_ref().map(|trial| {
                    let stopped = &trial.stopped;
                    move |cutoff| key_trial_end(stopped, &close, cutoff)
                });
                if let Some(end) = self
                    .runtime
                    .send_with_guard(
                        &self.owner,
                        &mut streams.send,
                        header.generation,
                        ack,
                        guard.as_mut(),
                        ack_fence,
                    )
                    .await?
                {
                    return Ok(Some(end));
                }
            }
        }
    }
}

enum HostControlTurn {
    LocalStop,
    IdleSample,
    Watchdog,
    Suspended,
    Advance,
    Finished(Option<ViewFinished>),
    Frame((Header, Control)),
}

fn stopped_host_outcome(reason: Option<ConnectionError>) -> Result<HostRunOutcome, SessionFailure> {
    match reason.map(SessionFailure::from) {
        None => Ok(HostRunOutcome::LocalStop),
        Some(ref failure) if is_normal_end(failure) => Ok(HostRunOutcome::ControlEnded),
        Some(failure) => Err(failure),
    }
}

async fn drive_until_local_stop(
    stop: impl Future<Output = ()>,
    drive: impl Future<Output = Result<(), SessionFailure>>,
    close_reason: impl FnOnce() -> Option<ConnectionError>,
) -> Result<HostRunOutcome, SessionFailure> {
    // Own both futures in one selection, not one selection per frame or tick.
    // Once stop is observed, the driver is dropped without another poll.
    tokio::select! {
        biased;
        // Observe closure as stop becomes ready, before select drops the
        // drive or retirement closes the transport locally.
        reason = async {
            stop.await;
            close_reason()
        } => stopped_host_outcome(reason),
        result = drive => match result {
            Err(ref failure) if is_normal_end(failure) => Ok(HostRunOutcome::ControlEnded),
            result => result.map(|()| HostRunOutcome::ControlEnded),
        },
    }
}

async fn drive_until_guarded_stop(
    stop: impl Future<Output = ()>,
    drive: impl Future<Output = Result<(), SessionFailure>>,
    close_reason: impl FnOnce() -> Option<ConnectionError>,
) -> Result<HostRunOutcome, SessionFailure> {
    // The bounded owner stop must not miss a ready one-shot because the
    // driver exhausted this poll's Tokio cooperative budget.
    let stop = tokio::task::coop::unconstrained(stop);
    tokio::pin!(stop, drive);
    let mut close_reason = Some(close_reason);
    poll_fn(|cx| {
        let mut stopped = || stopped_host_outcome(close_reason.take().unwrap()());
        if stop.as_mut().poll(cx).is_ready() {
            return Poll::Ready(stopped());
        }
        let result = ready!(drive.as_mut().poll(cx));
        if matches!(result, Err(SessionFailure::HostInputIneligible))
            && stop.as_mut().poll(cx).is_ready()
        {
            // Native observation may have reentered WndProc and delivered an
            // actual stop. Do not repoll control, or treat a veto as a stop.
            return Poll::Ready(stopped());
        }
        Poll::Ready(match result {
            Err(ref failure) if is_normal_end(failure) => Ok(HostRunOutcome::ControlEnded),
            result => result.map(|()| HostRunOutcome::ControlEnded),
        })
    })
    .await
}

struct HostInputGuard<F> {
    eligible: F,
    next_sample: Instant,
    // Preserve the reason through cleanup and any partially written reply.
    // Never interpret further input against the drained ledger on this lease.
    fence: Option<Suspension>,
    reported: u64,
}

impl<F: GuardSource> HostInputGuard<F> {
    fn new(eligible: F) -> Self {
        Self {
            eligible,
            next_sample: Instant::now(),
            fence: None,
            reported: 0,
        }
    }

    fn sample(&mut self) -> Result<(), SessionFailure> {
        if self.fence.is_none() {
            self.fence = self.eligible.sample()?;
        }
        Ok(())
    }

    fn cursor_update(&mut self, status: HostStatus, last: &mut Option<Control>) -> Option<Control> {
        if self.fence.is_some() {
            return None;
        }
        let sink = self.eligible.effects()?;
        if sink.suspended() {
            return None;
        }
        let hint = Control::Cursor {
            session: status.info.session,
            lease_id: status.lease_id?,
            shape: sink.cursor()?,
        };
        if *last == Some(hint) {
            return None;
        }
        *last = Some(hint);
        Some(hint)
    }

    fn interruptions(&mut self) -> Option<u64> {
        self.eligible.effects()?.desktop_interruptions()
    }

    // The watchdog, an ordered Release and even a stalled reply can all
    // win before the next guard sample. Preserve a switch seen at cleanup.
    fn settle_input(&mut self) -> Result<bool, SessionFailure> {
        if let Some(sink) = self.eligible.effects()
            && interactive::suspend(sink)? == Suspension::Desktop
        {
            self.fence = Some(Suspension::Desktop);
        }
        Ok(self.fence == Some(Suspension::Desktop))
    }

    // Only consume the count when committed to writing the notice. A write
    // failure retires this owner. Cleanup alone may have had no lease.
    fn reporting_pause(&mut self, id: u64) -> InputReceipt {
        if let Some(count) = self.interruptions() {
            self.reported = count;
        }
        InputReceipt::DesktopPaused(id, self.capture_fence_us())
    }

    fn capture_fence_us(&mut self) -> u64 {
        self.eligible
            .effects()
            .expect("desktop notice requires interactive owner")
            .capture_fence_us()
    }

    // A timer wake only schedules a poll. The original ACK cutoff and any
    // due desktop observation must pass at the actual write boundary.
    fn check_ack(&mut self, cutoff: Instant) -> Result<(), SessionFailure> {
        let now = Instant::now();
        if now >= cutoff {
            return Err(SessionFailure::Timeout);
        }
        if now >= self.next_sample {
            self.sample()?;
            let now = Instant::now();
            self.next_sample = now + HOST_INPUT_SAMPLE_INTERVAL;
            if now >= cutoff {
                return Err(SessionFailure::Timeout);
            }
        }
        Ok(())
    }

    fn check_frame(
        &mut self,
        leased: bool,
        control: Control,
    ) -> Result<Option<Suspension>, SessionFailure> {
        if matches!(control, Control::Acquire { .. }) {
            if !leased {
                self.fence = None;
                self.next_sample = Instant::now() + HOST_INPUT_SAMPLE_INTERVAL;
            }
            self.sample()?;
            // A fast switch can complete during eligibility inspection.
            // Check after the sink snapshots its epoch, before granting.
            if !leased && self.interruptions().is_some_and(|n| n != self.reported) {
                self.settle_input()?;
                return Ok(Some(Suspension::Desktop));
            }
            return Ok(self.fence);
        } else if leased
            && matches!(
                control,
                Control::Heartbeat { .. }
                    | Control::Key { .. }
                    | Control::Paste { .. }
                    | Control::Button { .. }
                    | Control::Pointer { .. }
                    | Control::Text { .. }
                    | Control::Wheel { .. }
            )
        {
            self.sample()?;
            return Ok(self.fence);
        }
        Ok(None)
    }
}

// Use this same biased turn for control reads and writes. The ordinary future
// is not recreated, even on a positive timer sample after partial framed I/O.
// A negative sample returns before polling it again; its owning connection
// then retires through the same data/stream and release-custody path.
async fn guarded_control_turn<F: GuardSource, T>(
    guard: Option<&mut HostInputGuard<F>>,
    leased: bool,
    work: impl Future<Output = Result<T, SessionFailure>>,
) -> Result<T, SessionFailure> {
    // Do not interrupt a partially written record. The next read turn
    // delivers any pending release before polling the peer again.
    guarded_turn(guard, leased, None, work).await
}

async fn guarded_turn<F: GuardSource, T>(
    guard: Option<&mut HostInputGuard<F>>,
    leased: bool,
    suspension: Option<T>,
    work: impl Future<Output = Result<T, SessionFailure>>,
) -> Result<T, SessionFailure> {
    let Some(guard) = guard.filter(|_| leased) else {
        return work.await;
    };
    tokio::pin!(work);
    loop {
        if guard.fence.is_some()
            && let Some(event) = suspension
        {
            return Ok(event);
        }
        tokio::select! {
            biased;
            () = wait_deadline(Some(guard.next_sample)) => {
                guard.sample()?;
                guard.next_sample = Instant::now() + HOST_INPUT_SAMPLE_INTERVAL;
            }
            result = &mut work => return result,
        }
    }
}

// The stop observation is a non-reentrant latch. The effect can reenter.
// None of these checks make an OS operation atomic with a lifecycle change.
struct KeyReceiptTrial<D, S> {
    key: Key,
    down: D,
    stopped: S,
    // The driver only borrows the trial. A terminal return (including a
    // typed error) and a successful exclusive drain cannot erase this result.
    accounting: Option<KeyDownAccounting>,
    record: Option<Arc<KeyTrialRecord>>,
}

/// Caller-held evidence for one explicitly consented, configured physical key.
/// The request is single use. Terminal, accounting and release do not attest
/// one another. Keep the receipt and original listener through owner teardown.
#[must_use]
pub struct KeyTrialReceipt(Arc<KeyTrialRecord>);

/// The run half of a one-key trial; not a session or capability constructor.
#[must_use]
pub struct KeyTrialRun(Arc<KeyTrialRecord>);

struct KeyTrialRecord {
    key: Key,
    listener: OnceLock<Arc<TrialListenerIdentity>>,
    attempted_down: AtomicBool,
    accounting: OnceLock<KeyDownAccounting>,
    terminal: OnceLock<Result<KeyTrialEnd, SessionFailure>>,
}

impl KeyTrialRun {
    /// Create a fresh trial with a read-only receipt and separate owner authority.
    /// The attestor cannot be recovered from the receipt, run, listener or claim.
    pub fn for_owned_key(key: Key) -> (KeyTrialReceipt, Self, KeyReleaseAttestor) {
        let record = Arc::new(KeyTrialRecord {
            key,
            listener: OnceLock::new(),
            attempted_down: AtomicBool::new(false),
            accounting: OnceLock::new(),
            terminal: OnceLock::new(),
        });
        (
            KeyTrialReceipt(record.clone()),
            Self(record.clone()),
            KeyReleaseAttestor(record),
        )
    }
}

impl KeyTrialReceipt {
    /// An attempted effect with no returned disposition cannot authorize up.
    pub fn accounting(&self) -> Option<&KeyDownAccounting> {
        self.0.accounting.get().or_else(|| {
            self.0
                .attempted_down
                .load(Ordering::Acquire)
                .then_some(&KeyDownAccounting::EffectInterrupted)
        })
    }

    /// None means the driver did not return a terminal result (e.g. dropped).
    pub fn terminal(&self) -> Option<&Result<KeyTrialEnd, SessionFailure>> {
        self.0.terminal.get()
    }
}

// This variant owns the exact same one-shot that sets the caller's sticky
// observation. Register its waker even while control/ACK I/O is suspended.
async fn drive_until_key_trial_stop(
    stop: impl Future<Output = ()>,
    drive: impl Future<Output = TrialTerminal>,
    close: impl Fn() -> Option<ConnectionError>,
) -> Result<KeyTrialEnd, SessionFailure> {
    let stop = tokio::task::coop::unconstrained(stop);
    tokio::pin!(stop, drive);
    poll_fn(|cx| {
        if stop.as_mut().poll(cx).is_ready() {
            return Poll::Ready(
                key_trial_end(&|| true, &close, None).map(|end| end.expect("observed stop")),
            );
        }
        // The inner turn uses the sticky latch at synchronous/reentrant
        // boundaries, including ACK reservation and each actual write poll.
        Poll::Ready(ready!(drive.as_mut().poll(cx)).map(|end| end.expect("configured trial")))
    })
    .await
}

// Retain the selected result while all caller-owned futures are still alive.
async fn retain_key_trial_terminal(
    record: &KeyTrialRecord,
    stop: impl Future<Output = ()>,
    drive: impl Future<Output = TrialTerminal>,
    close: impl Fn() -> Option<ConnectionError>,
) -> &Result<KeyTrialEnd, SessionFailure> {
    tokio::pin!(stop, drive);
    let terminal = drive_until_key_trial_stop(&mut stop, &mut drive, &close).await;
    record.terminal.get_or_init(|| terminal)
}

/// Disposition of exactly one owner-provided down effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyDownEffect {
    Inserted,
    NoEffect,
    Uncertain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyTrialEnd {
    MatchingUp,
    OrderedRelease,
    Revoked,
    Expired,
    LocalStop,
    ControlEnded,
    DownNotRecorded,
}

/// Result of accounting for down, independent of terminal and release.
#[derive(Debug)]
pub enum KeyDownAccounting {
    EffectInterrupted,
    Recorded,
    NoEffect,
    Uncertain,
    CompletionRejected(SessionError),
    Failed(SessionFailure),
}

type TrialTerminal = Result<Option<KeyTrialEnd>, SessionFailure>;
type TrialAckFence = fn(Option<Instant>) -> TrialTerminal;

enum AckFenceExit {
    Terminal(KeyTrialEnd),
    Failure(SessionFailure),
}

impl From<SessionFailure> for AckFenceExit {
    fn from(error: SessionFailure) -> Self {
        Self::Failure(error)
    }
}

impl AckFenceExit {
    fn outcome(self) -> TrialTerminal {
        match self {
            Self::Terminal(end) => Ok(Some(end)),
            Self::Failure(error) => Err(error),
        }
    }
}

enum HostFrame {
    Next(Option<Control>),
    End(KeyTrialEnd),
}

// Type the end without polling ordinary control or confusing the recorded
// reason with the close generated later by retirement.
fn key_trial_end(
    stopped: &impl Fn() -> bool,
    close: &impl Fn() -> Option<ConnectionError>,
    cutoff: Option<Instant>,
) -> Result<Option<KeyTrialEnd>, SessionFailure> {
    let stopped = stopped();
    if let Some(reason) = close() {
        let error = SessionFailure::from(reason);
        if is_normal_end(&error) {
            Ok(Some(KeyTrialEnd::ControlEnded))
        } else {
            Err(error)
        }
    } else if stopped {
        Ok(Some(KeyTrialEnd::LocalStop))
    } else if cutoff.is_some_and(|cutoff| Instant::now() >= cutoff) {
        Ok(Some(KeyTrialEnd::Expired))
    } else {
        Ok(None)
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
    fn watchdog(
        &mut self,
        mut state: MutexGuard<'_, HostState>,
        token: SessionToken,
    ) -> Result<(), SessionFailure> {
        self.retain_expiry(&mut state, token)?;
        drop(state);
        self.clear_lease();
        Ok(())
    }
    fn retain_expiry(
        &self,
        state: &mut HostState,
        token: SessionToken,
    ) -> Result<(), SessionFailure> {
        let cleanup = state.authority.watchdog(token, self.now_ms()?)?;
        state.retain_cleanup(cleanup, None);
        Ok(())
    }
    #[cfg(test)]
    fn receive<'a, F: GuardSource>(
        &mut self,
        lock_state: impl Fn() -> MutexGuard<'a, HostState>,
        token: SessionToken,
        header: Header,
        control: Control,
        guard: Option<&mut HostInputGuard<F>>,
    ) -> Result<Option<Control>, SessionFailure> {
        match self.receive_with_receipt_sink(
            lock_state,
            token,
            (header, control),
            guard,
            None::<&mut KeyReceiptTrial<fn(Key) -> KeyDownEffect, fn() -> bool>>,
            || None,
        )? {
            HostFrame::Next(ack) => Ok(ack),
            HostFrame::End(_) => unreachable!("no opted-in key trial"),
        }
    }

    fn receive_trial_turn<'a>(
        &mut self,
        lock_state: impl Fn() -> MutexGuard<'a, HostState>,
        token: SessionToken,
        frame: (Header, Control),
        guard: &mut HostInputGuard<impl GuardSource>,
        trial: &mut KeyReceiptTrial<impl FnMut(Key) -> KeyDownEffect, impl Fn() -> bool>,
        close: impl Fn() -> Option<ConnectionError>,
    ) -> Result<HostFrame, SessionFailure> {
        let cutoff = self.deadline;
        if let Some(end) = key_trial_end(&trial.stopped, &close, cutoff)? {
            return Ok(HostFrame::End(end));
        }
        let result = self.receive_with_receipt_sink(
            lock_state,
            token,
            frame,
            Some(guard),
            Some(trial),
            &close,
        );
        if matches!(result, Err(SessionFailure::HostInputIneligible))
            && let Some(end) = key_trial_end(&trial.stopped, &close, None)?
        {
            return Ok(HostFrame::End(end));
        }
        result
    }

    fn receive_with_receipt_sink<'a>(
        &mut self,
        lock_state: impl Fn() -> MutexGuard<'a, HostState>,
        token: SessionToken,
        (header, control): (Header, Control),
        mut guard: Option<&mut HostInputGuard<impl GuardSource>>,
        trial: Option<&mut KeyReceiptTrial<impl FnMut(Key) -> KeyDownEffect, impl Fn() -> bool>>,
        close: impl Fn() -> Option<ConnectionError>,
    ) -> Result<HostFrame, SessionFailure> {
        let cutoff = self.deadline;
        // Even a pre-lease Acquire or ignored frame belongs to the opted-in
        // driver. Publishing this runtime's result may call a subscriber's
        // waker synchronously; keep only the ordinary path's original lock.
        let key_trial = trial.is_some();
        let mut trial = trial.filter(|_| guard.is_some() && cutoff.is_some());
        let mut refuse_acquire = false;
        let (mut state, now) = match guard.as_deref_mut() {
            Some(guard) if matches!(control, Control::Acquire { .. }) => {
                let now = self.now_ms()?;
                let state = lock_state();
                if state
                    .authority
                    .check_acquire(token, &header, control, now)
                    .is_err()
                    || state.has_debt()
                {
                    // Use ordinary receive with the same state and time. Some
                    // ignored requests still consume an order/request slot.
                    (state, now)
                } else {
                    // Revalidate after native observation, even for a refusal:
                    // only an admitted request can consume its ID and get a reply.
                    drop(state);
                    match guard.check_frame(cutoff.is_some(), control)? {
                        // The desktop notice carries the stronger capture fence.
                        Some(Suspension::Desktop) => return Ok(HostFrame::Next(None)),
                        Some(Suspension::Media) => refuse_acquire = true,
                        None => {}
                    }
                    let state = lock_state();
                    (state, self.now_ms()?)
                }
            }
            guard => {
                if let Some(guard) = guard
                    && guard.check_frame(cutoff.is_some(), control)?.is_some()
                {
                    return Ok(HostFrame::Next(None));
                }
                // Waiting for the mutex can cross the original cutoff.
                let state = lock_state();
                (state, self.now_ms()?)
            }
        };
        let sink = guard
            .as_deref_mut()
            .and_then(|guard| guard.eligible.effects());
        let ordinary = !key_trial && sink.is_none();
        let may_start = !state.has_debt();
        let trial_held = state.key_trial.as_ref().and_then(|trial| {
            matches!(
                trial.disposition,
                KeyDisposition::Confirmed { recorded: true }
            )
            .then_some(trial.key)
        });
        let HostState {
            authority, logical, ..
        } = &mut *state;
        let action = if sink.is_some() {
            authority.receive_interactive(token, &header, control, now)
        } else {
            if logical.is_none() && matches!(control, Control::Text { .. } | Control::Wheel { .. })
            {
                return Err(SessionError::CapabilityDenied.into());
            }
            authority.receive(token, &header, control, now)
        };
        let end = match action {
            Ok(HostAction::Acquire(pending)) => {
                if state.has_debt() {
                    return Err(SessionFailure::Rejected(Reject::Busy));
                }
                if refuse_acquire {
                    let reply = state.authority.refuse_interactive_acquire(pending)?;
                    return Ok(HostFrame::Next(Some(reply)));
                }
                let ack = state.authority.grant(pending, now)?;
                let Control::AcquireAck { lease_id, .. } = ack else {
                    unreachable!("grant always returns AcquireAck");
                };
                self.renew_at(now)?;
                let _ordinary_lock = ordinary.then_some(state);
                self.status
                    .send_modify(|status| status.lease_id = Some(lease_id));
                return Ok(HostFrame::Next(Some(ack)));
            }
            Ok(HostAction::None) => {
                let _ordinary_lock = ordinary.then_some(state);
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
                None
            }
            Ok(HostAction::Input(permit)) => {
                if let Some(sink) = sink {
                    let event = permit.event();
                    drop(state);
                    let cutoff = cutoff.ok_or(SessionError::NoLease)?;
                    if let Some(reason) = close() {
                        return Err(reason.into());
                    }
                    if Instant::now() >= cutoff {
                        return Err(SessionFailure::Timeout);
                    }
                    if !sink.apply(event, cutoff) {
                        return Err(SessionFailure::InputFailed);
                    }
                    // An effect can observe a cut after the frame check. Latch
                    // it before another eligibility sample or ordered leave.
                    if sink.suspended() || sink.desktop_paused() {
                        let reason = interactive::suspend(sink)?;
                        guard.expect("interactive sink has a guard").fence = Some(reason);
                    }
                    return Ok(HostFrame::Next(None));
                }
                if let Some(receiver) = logical {
                    receiver.apply(permit)?;
                    return Ok(HostFrame::Next(None));
                }
                let Some(trial) = trial.as_deref_mut() else {
                    return Ok(HostFrame::Next(None));
                };
                if matches!(permit.event(), InputEvent::Up(input) if Some(input) == trial_held && input == HeldInput::Key(trial.key))
                {
                    drop(state);
                    Some(KeyTrialEnd::MatchingUp)
                } else if may_start
                    && trial.accounting.is_none()
                    && trial
                        .record
                        .as_ref()
                        .is_none_or(|record| !record.attempted_down.load(Ordering::Acquire))
                    && let Some(completion) = permit.detach_key_down(trial.key)
                {
                    state.key_trial = Some(KeyCustody {
                        key: HeldInput::Key(completion.key()),
                        disposition: KeyDisposition::Pending,
                        retired: false,
                        record: trial.record.clone(),
                    });
                    // The exact owner/generation/lease and time were checked
                    // under this lock. The private stop/close observations do
                    // not reenter authority. Drop the lock before the double.
                    drop(state);
                    let cutoff = cutoff.expect("trial has a lease deadline");
                    let boundary = key_trial_end(&trial.stopped, &close, Some(cutoff));
                    if !matches!(boundary, Ok(None)) {
                        // No effect was attempted; clear no unrelated debt.
                        lock_state().key_trial = None;
                        return boundary.map(|end| HostFrame::End(end.expect("terminal boundary")));
                    }
                    if let Some(record) = &trial.record {
                        record.attempted_down.store(true, Ordering::Release);
                    }
                    let receipt = (trial.down)(completion.key());
                    let accounted = self.account_key_down(lock_state(), completion, receipt);
                    let recorded = matches!(accounted, KeyDownAccounting::Recorded);
                    if let Some(record) = &trial.record {
                        let _ = record.accounting.set(accounted);
                    } else {
                        trial.accounting = Some(accounted);
                    }
                    // A synchronous double can observe stop, close or cutoff.
                    // Publish accounting before even a typed terminal error can return.
                    let terminal = key_trial_end(&trial.stopped, &close, Some(cutoff))?;
                    return Ok(terminal
                        .or((!recorded).then_some(KeyTrialEnd::DownNotRecorded))
                        .map_or(HostFrame::Next(None), HostFrame::End));
                } else {
                    drop(state);
                    None
                }
            }
            Ok(HostAction::Cleanup(cleanup)) => {
                let ordered_release = match control {
                    Control::Release { lease_id, .. } => {
                        Some((state.authority.info(token)?, lease_id))
                    }
                    _ => None,
                };
                state.retain_cleanup(cleanup, ordered_release);
                let _ordinary_lock = ordinary.then_some(state);
                if sink.is_some() {
                    let paused = guard
                        .expect("interactive sink has a guard")
                        .settle_input()?;
                    self.clear_lease();
                    // The common receipt path handles desktop loss for both
                    // voluntary and involuntary releases of this lease.
                    return Ok(HostFrame::Next(ordered_release.filter(|_| !paused).map(
                        |(info, lease_id)| Control::ReleaseAck {
                            session: info.session,
                            lease_id,
                        },
                    )));
                }
                self.clear_lease();
                trial.as_ref().map(|_| {
                    if ordered_release.is_some() {
                        KeyTrialEnd::OrderedRelease
                    } else {
                        KeyTrialEnd::Revoked
                    }
                })
            }
            Err(error) if ignorable(error) => {
                let expired = matches!(
                    error,
                    SessionError::Lease(LeaseError::Expired | LeaseError::Dead)
                );
                if expired {
                    let cleanup = state.authority.watchdog(token, now)?;
                    state.retain_cleanup(cleanup, None);
                }
                let _ordinary_lock = ordinary.then_some(state);
                if expired {
                    if sink.is_some() {
                        guard
                            .expect("interactive sink has a guard")
                            .settle_input()?;
                    }
                    self.clear_lease();
                }
                self.status
                    .send_modify(|status| status.last_ignored = Some(error));
                (expired && trial.is_some()).then_some(KeyTrialEnd::Expired)
            }
            Err(error) => return Err(error.into()),
        };
        if let Some(trial) = trial
            && let Some(end) = key_trial_end(&trial.stopped, &close, cutoff)?.or(end)
        {
            return Ok(HostFrame::End(end));
        }
        Ok(end.map_or(HostFrame::Next(None), HostFrame::End))
    }

    fn account_key_down(
        &self,
        mut state: MutexGuard<'_, HostState>,
        completion: KeyDownCompletion,
        receipt: KeyDownEffect,
    ) -> KeyDownAccounting {
        let custody = state.key_trial.as_mut().expect("pending key custody");
        match receipt {
            KeyDownEffect::NoEffect => {
                custody.disposition = KeyDisposition::NoEffect;
                KeyDownAccounting::NoEffect
            }
            KeyDownEffect::Uncertain => KeyDownAccounting::Uncertain,
            KeyDownEffect::Inserted => {
                custody.disposition = KeyDisposition::Confirmed { recorded: false };
                let now = match self.now_ms() {
                    Ok(now) => now,
                    Err(error) => return KeyDownAccounting::Failed(error),
                };
                match state.authority.record_key_down(completion, now) {
                    Ok(()) => {
                        state.key_trial.as_mut().unwrap().disposition =
                            KeyDisposition::Confirmed { recorded: true };
                        KeyDownAccounting::Recorded
                    }
                    Err(error) => KeyDownAccounting::CompletionRejected(error),
                }
            }
        }
    }

    async fn advance(
        &mut self,
        owner: &HostOwner<'_>,
        data: &DataStreams,
        send: &mut SendStream,
        live_view: bool,
    ) -> Result<(), SessionFailure> {
        // Decide against the owned core state, not the enqueuer's snapshot,
        // before fencing data or changing authority. Do not call core's
        // exhausting transition: the usual retirement barrier owns cleanup.
        let info = owner.listener.state().authority.info(owner.token())?;
        let next = owner
            .listener
            .control_idle
            .next_host_generation(live_view, info)?;
        data.fence_generation(next);
        let (previous, notice, info) = {
            let mut state = owner.listener.state();
            match state.authority.advance_generation(owner.token())? {
                GenerationChange::Advanced {
                    previous,
                    notice,
                    cleanup,
                } => {
                    state.retain_cleanup(cleanup, None);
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
        self.send_with_guard(
            owner,
            send,
            generation,
            message,
            None::<&mut HostInputGuard<fn() -> bool>>,
            None::<TrialAckFence>,
        )
        .await
        .map(|end| debug_assert!(end.is_none()))
    }

    async fn send_with_guard<F: GuardSource>(
        &mut self,
        owner: &HostOwner<'_>,
        send: &mut SendStream,
        generation: u64,
        message: Control,
        guard: Option<&mut HostInputGuard<F>>,
        trial_ack: Option<impl Fn(Option<Instant>) -> TrialTerminal>,
    ) -> TrialTerminal {
        self.send_control(
            generation,
            message,
            guard,
            trial_ack,
            |cx, bytes| Pin::new(&mut *send).poll_write(cx, bytes),
            |runtime| runtime.watchdog(owner.listener.state(), owner.token()),
        )
        .await
    }

    async fn send_control<F: GuardSource>(
        &mut self,
        generation: u64,
        message: Control,
        mut guard: Option<&mut HostInputGuard<F>>,
        trial_ack: Option<impl Fn(Option<Instant>) -> TrialTerminal>,
        mut poll_write: impl FnMut(&mut Context<'_>, &[u8]) -> Poll<Result<usize, quinn::WriteError>>,
        mut watchdog: impl FnMut(&mut Self) -> Result<(), SessionFailure>,
    ) -> TrialTerminal {
        if let (
            Some(guard),
            Control::AcquireAck {
                session, lease_id, ..
            }
            | Control::InputReceipt {
                session,
                receipt: InputReceipt::Renewed(lease_id),
            },
        ) = (guard.as_deref_mut(), message)
        {
            // The receive and this reservation run on the same exact owner,
            // with no intervening await. This exclusive runtime borrow does
            // not run the lease watchdog or admit a renewal/replacement while
            // the ACK is in flight. On failure the owner retires; any accepted
            // prefix is not rolled back or replayed.
            let status = *self.status.borrow();
            let deadline = self.deadline.ok_or(SessionError::NoLease)?;
            if status.info.session != session
                || status.info.generation != generation
                || status.lease_id != Some(lease_id)
            {
                return Err(SessionError::NoLease.into());
            }
            let cutoff = deadline.min(Instant::now() + IO_LIMIT);
            let observe = || -> Result<(), AckFenceExit> {
                if let Some(fence) = &trial_ack
                    && let Some(end) = fence((deadline == cutoff).then_some(deadline))?
                {
                    return Err(AckFenceExit::Terminal(end));
                }
                Ok(())
            };
            let check = |guard: &mut HostInputGuard<F>| -> Result<(), AckFenceExit> {
                observe()?;
                let eligible = guard.check_ack(cutoff);
                // The sample can latch stop or record close even if it votes
                // yes, and neither a veto nor expiry can hide a known close.
                observe()?;
                eligible?;
                // The fence just checked a lease-limited cutoff. When I/O
                // limits instead, recheck its own deadline after observation.
                if trial_ack.is_some() && cutoff < deadline && Instant::now() >= cutoff {
                    return Err(SessionFailure::Timeout.into());
                }
                Ok(())
            };
            if let Err(exit) = check(guard) {
                return exit.outcome();
            }
            let frame = EncodedControl::new(generation, self.sequence.reserve()?, message)?;
            let mut remaining = frame.as_slice();
            let sample = sleep_until(guard.next_sample);
            tokio::pin!(sample);
            return match timeout_at(
                cutoff,
                poll_fn(|cx| {
                    let result =
                        poll_control_frame(cx, &mut remaining, || check(guard), &mut poll_write);
                    if result.is_pending() {
                        let elapsed = Instant::now() >= cutoff;
                        observe()?;
                        if elapsed {
                            return Poll::Ready(Err(SessionFailure::Timeout.into()));
                        }
                        if sample.deadline() != guard.next_sample {
                            sample.as_mut().reset(guard.next_sample);
                        }
                        if sample.as_mut().poll(cx).is_ready() {
                            cx.waker().wake_by_ref();
                        }
                    }
                    result
                }),
            )
            .await
            {
                Ok(Ok(())) => Ok(None),
                Ok(Err(exit)) => exit.outcome(), // Preserve an already observed writer error.
                Err(_) => match observe() {
                    Ok(()) => Err(SessionFailure::Timeout),
                    Err(exit) => exit.outcome(),
                },
            };
        }

        // Ordinary sends retain the watchdog's revoke-and-continue behavior.
        // Quinn's write_all loops over the same single-write operation.
        let frame = EncodedControl::new(generation, self.sequence.reserve()?, message)?;
        let mut remaining = frame.as_slice();
        let write = timeout(
            IO_LIMIT,
            poll_fn(|cx| {
                while !remaining.is_empty() {
                    let written = ready!(poll_write(cx, remaining))?;
                    remaining = &remaining[written..];
                }
                Poll::Ready(Ok::<_, quinn::WriteError>(()))
            }),
        );
        tokio::pin!(write);
        loop {
            let sent = guarded_control_turn(guard.as_deref_mut(), self.deadline.is_some(), async {
                tokio::select! {
                    biased;
                    () = wait_deadline(self.deadline) => Ok(false),
                    result = &mut write => { result.map_err(|_| SessionFailure::Timeout)??; Ok(true) },
                }
            }).await?;
            if sent {
                return Ok(None);
            }
            if let Some(guard) = guard.as_mut()
                && guard.eligible.effects().is_some()
            {
                // A pulse or cursor reply may already be partially written.
                // Drain now, retaining the deadline and reason until the
                // next read turn sends the release before accepting input.
                guard.settle_input()?;
                write.await.map_err(|_| SessionFailure::Timeout)??;
                return Ok(None);
            }
            watchdog(self)?;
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

/// The local result of leaving focus on the client control stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FocusLeaveOutcome {
    /// The liveness check passed, but there was no pending or active focus.
    /// No cleanup was written; this is not an ordered handoff.
    NoChange,
    /// The ordered control send completed one local `CancelAcquire` or `Release` write.
    /// This does not confirm peer receipt or even that the connection is still live.
    Ordered,
}

/// The local driver explicitly orders focus commands, reads updates, and schedules
/// lease heartbeats. No heartbeat can be sent without the current verified lease.
pub struct ClientConnection {
    link: Link,
    endpoint: Endpoint,
    data: DataStreams,
    core: ClientSession,
    control: Option<ClientControl>,
    sequence: SendSequence,
    tap: Option<shift_tap::ClientTurn>,
}

struct ClientControl<S = SendStream, R = RecvStream> {
    send: S,
    receive: R,
    read: ControlRead,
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
        Self::connect_paired(
            addr_v4,
            Ipv4Addr::LOCALHOST,
            identity,
            pin,
            config,
            ControlIdle::Standard,
        )
        .await
    }

    /// Opt in to a view-only session with the enrolled host on an explicit RFC1918
    /// IPv4 address and port, binding a distinct RFC1918 source address and ephemeral port.
    pub async fn connect_view_only(
        host_addr: SocketAddrV4,
        local_ip: Ipv4Addr,
        identity: &Identity,
        host: &EnrolledPeer,
    ) -> Result<Self, SessionFailure> {
        validate_view_only_addresses(host_addr, local_ip)?;
        Self::connect_paired(
            host_addr,
            local_ip,
            identity,
            host,
            view_only_config(identity, host),
            ControlIdle::ViewOnly,
        )
        .await
    }

    async fn connect_paired(
        addr: SocketAddrV4,
        local_ip: Ipv4Addr,
        identity: &Identity,
        pin: &EnrolledPeer,
        config: SessionConfig,
        control_idle: ControlIdle,
    ) -> Result<Self, SessionFailure> {
        Self::connect_bound(
            addr,
            SocketAddrV4::new(local_ip, 0),
            identity,
            pin,
            config,
            control_idle,
        )
        .await
    }

    async fn connect_bound(
        addr: SocketAddrV4,
        bind: SocketAddrV4,
        identity: &Identity,
        pin: &EnrolledPeer,
        config: SessionConfig,
        control_idle: ControlIdle,
    ) -> Result<Self, SessionFailure> {
        Self::connect_profile(
            addr,
            bind,
            identity,
            pin,
            config,
            control_idle,
            control_idle.alpn(),
        )
        .await
    }

    async fn connect_profile(
        addr: SocketAddrV4,
        bind: SocketAddrV4,
        identity: &Identity,
        pin: &EnrolledPeer,
        config: SessionConfig,
        control_idle: ControlIdle,
        profile: &[u8],
    ) -> Result<Self, SessionFailure> {
        let opening = ClientOpening::new(config.local, config.expected_peer, config.capabilities)?;
        let mut tls = client_config_with_alpn(identity, pin, profile)?;
        tls.transport_config(match control_idle {
            ControlIdle::Standard => session_transport(Role::Client),
            ControlIdle::ViewOnly | ControlIdle::InputLab | ControlIdle::Interactive => {
                view_transport(Role::Client, profile)
            }
            ControlIdle::ShiftTap => tap_transport(Role::Client),
        });
        let endpoint = Endpoint::client(bind.into())?;
        Self::connect_endpoint(endpoint, addr, opening, tls, control_idle).await
    }

    async fn connect_endpoint(
        endpoint: Endpoint,
        addr: SocketAddrV4,
        opening: ClientOpening,
        tls: quinn::ClientConfig,
        control_idle: ControlIdle,
    ) -> Result<Self, SessionFailure> {
        let tap = matches!(control_idle, ControlIdle::ShiftTap);
        let establish = async {
            let connect = endpoint.connect_with(tls, addr.into(), Role::Host.dns_name())?;
            let link = Link(if control_idle.view_capabilities().is_some() {
                match timeout(VIEW_HANDSHAKE_LIMIT, connect).await {
                    Ok(Ok(connection)) => connection,
                    Err(_) | Ok(Err(ConnectionError::TimedOut)) => {
                        return Err(SessionFailure::HandshakeTimeout);
                    }
                    Ok(Err(error)) => return Err(SessionFailure::Handshake(error)),
                }
            } else {
                timeout(IO_LIMIT, connect)
                    .await
                    .map_err(|_| SessionFailure::Timeout)??
            });
            let (send, receive, core, before_open) = timeout(IO_LIMIT, async {
                let (mut send, mut receive) = link.0.open_bi().await?;
                send.set_priority(CONTROL_PRIORITY)?;
                // The host's playback epoch cannot precede receipt of OPEN.
                // Using this earliest causal bound makes an unmeasured offset
                // count toward age instead of making stale PCM look newer.
                let before_open = std::time::Instant::now();
                send.write_all(
                    EncodedControl::new(OPEN_GENERATION, HANDSHAKE_SEQUENCE, opening.open())?
                        .as_slice(),
                )
                .await?;
                let (header, welcome) = read_control(&mut receive, ControlIdle::Standard).await?;
                let core = opening.accept(&header, welcome)?;
                if let Some(expected) = control_idle.view_capabilities()
                    && core.info().capabilities != expected
                {
                    return Err(SessionError::CapabilityDenied.into());
                }
                Ok::<_, SessionFailure>((send, receive, core, before_open))
            })
            .await
            .map_err(|_| SessionFailure::Timeout)??;
            if tap
                && (core.info().capabilities != CAP_INPUT
                    || core.info().generation != INITIAL_GENERATION
                    || link.0.remote_address() != SocketAddr::V4(addr))
            {
                link.fail(&SessionFailure::ShiftTapProtocol);
                return Err(SessionFailure::ShiftTapProtocol);
            }
            Ok::<_, SessionFailure>((link, send, receive, core, before_open))
        }
        .await;
        let (link, send, receive, core, before_open) = match establish {
            Ok(open) => open,
            Err(opening) if tap => {
                endpoint.close(FAILED_CLOSE.into(), b"shift tap opening failed");
                return if timeout(IO_LIMIT, endpoint.wait_idle()).await.is_err() {
                    Err(SessionFailure::ShiftTapOpeningIdle {
                        opening: Box::new(opening),
                    })
                } else {
                    Err(opening)
                };
            }
            Err(error) => return Err(error),
        };
        let data = DataStreams::new_with_audio_epoch(
            &link.0,
            Role::Client,
            core.info(),
            control_idle.alpn(),
            before_open,
        );
        Ok(Self {
            link,
            endpoint,
            data,
            core,
            control: Some(ClientControl {
                send,
                receive,
                read: ControlRead::new(control_idle),
            }),
            sequence: SendSequence::new(0),
            tap: tap.then(|| shift_tap::ClientTurn::new(addr)),
        })
    }

    pub fn is_fresh_input_lab(&self) -> bool {
        !self.core.has_requested_focus()
            && self
                .control
                .as_ref()
                .is_some_and(|c| matches!(c.read.idle, ControlIdle::InputLab))
    }

    pub fn is_shift_tap(&self) -> bool {
        self.tap.is_some()
    }

    fn require_ordinary(&self) -> Result<(), SessionFailure> {
        if self.tap.is_some() {
            return Err(SessionFailure::ShiftTapProtocol);
        }
        Ok(())
    }

    pub fn info(&self) -> SessionInfo {
        self.core.info()
    }

    /// Current smoothed QUIC round trip; not one-way video or input latency.
    pub fn transport_rtt(&self) -> Duration {
        self.link.0.rtt()
    }

    /// Snapshot verified authority only while the local control owner and
    /// connection are live. Remote closure takes effect once observed locally.
    pub fn live_info(&self) -> Option<SessionInfo> {
        self.control.as_ref()?;
        self.data.with_live(|| self.info())
    }
    pub fn data(&self) -> DataStreams {
        self.data.clone()
    }
    /// Read-only handle for this exact control owner. Obtain it before pinning
    /// a control receive; it does not borrow the receive or require polling it.
    pub fn presentation_authority(&self) -> PresentationAuthority {
        self.data.presentation_authority()
    }

    pub fn lease_id(&self) -> Option<u64> {
        self.data.with_live(|| self.core.lease_id()).flatten()
    }

    /// Carry this snapshot with the event admitted by the focused local view.
    /// A snapshot is not proof of current AppKit focus or of host liveness.
    pub fn input_scope(&self) -> Option<ClientInputScope> {
        self.control.as_ref()?;
        self.data.with_live(|| self.core.input_scope()).flatten()
    }

    /// Write one already-admitted local event on the existing control stream.
    /// Do not re-stamp queued events. Drive this on the event's serialized local
    /// owner, which must latch loss of focus or uncertainty for that exact focus
    /// episode and arrange repolls of a pending send on revocation.
    /// `eligible` only reads that latched local state synchronously: no blocking,
    /// async work, client borrowing, reentry or AppKit event pumping. Observe
    /// native state outside transport locks; callbacks latch, not drive sends.
    ///
    /// An initial [`SessionFailure::LocalInputVeto`] leaves a live owner and its
    /// sequence untouched. Once reserved, any failure or abandoned write retires
    /// that owner; use [`Self::live_info`] to distinguish the two veto cases. Do
    /// not retry an interrupted event. A veto cannot undo accepted bytes, and
    /// success means only local byte acceptance, not host receipt or application.
    pub async fn send_input(
        &mut self,
        scope: &ClientInputScope,
        event: InputEvent,
        mut eligible: impl FnMut() -> bool,
    ) -> Result<(), SessionFailure> {
        self.require_ordinary()?;
        self.check_live()?;
        if matches!(event, InputEvent::Paste(_))
            && !self
                .control
                .as_ref()
                .is_some_and(|c| c.read.idle.interactive())
        {
            return Err(SessionError::CapabilityDenied.into());
        }
        if matches!(event, InputEvent::Text(_) | InputEvent::Wheel { .. })
            && !self
                .control
                .as_ref()
                .is_some_and(|c| c.read.idle.continuous_input())
        {
            return Err(SessionError::CapabilityDenied.into());
        }
        let message = self.core.input_message(scope, event)?;
        let (mut operation, frame) = begin_input_frame(
            &mut eligible,
            || client_operation(&self.link, &self.data, &mut self.control),
            &mut self.sequence,
            self.core.info().generation,
            message,
        )?;
        let send = &mut operation.control().send;
        write_input_frame(
            &frame,
            eligible,
            Instant::now() + IO_LIMIT,
            Instant::now,
            |cx, remaining| Pin::new(&mut *send).poll_write(cx, remaining),
        )
        .await?;
        operation.complete();
        Ok(())
    }

    /// Arm one bounded client-side Left Shift trial on this admitted owner.
    /// The cutoff is fixed now, even if the returned future is first polled
    /// later. The optional owning scheduler stop can only shorten it.
    /// After minting Acquire, any unsuccessful or abandoned operation retires
    /// this owner, without sending Release or claiming the peer did not grant.
    #[doc(hidden)]
    pub fn acquire_shift_trial(
        &mut self,
        owning_stop: Option<std::time::Instant>,
    ) -> impl Future<Output = Result<ClientShiftLease, SessionFailure>> + '_ {
        self.acquire_shift_trial_with_trace(owning_stop, None)
    }

    /// Optional failure evidence for a fresh isolated button attempt only.
    #[doc(hidden)]
    pub fn acquire_shift_trial_with_trace<'a>(
        &'a mut self,
        owning_stop: Option<std::time::Instant>,
        trace: Option<&'a mut ShiftTapClientAcquire>,
    ) -> impl Future<Output = Result<ClientShiftLease, SessionFailure>> + 'a {
        let cutoff = ShiftCutoff::from_anchor(Instant::now(), owning_stop.map(Instant::from_std));
        async move {
            self.check_live()?;
            if let Some(tap) = &mut self.tap {
                if let Some(err) = self.link.0.close_reason() {
                    return Err(err.into());
                }
                tap.take_acquire(self.link.0.remote_address())?;
            }
            let retire = |streams: &mut Option<ClientControl>| {
                interrupt_client_control(&self.link, &self.data, streams);
            };
            ClientShiftControl {
                core: &mut self.core,
                streams: &mut self.control,
                sequence: &mut self.sequence,
            }
            .acquire(cutoff, Instant::now, trace, retire, |generation| {
                self.data.publish_generation(generation, || {});
            })
            .await
        }
    }

    /// Write one physical Left Shift edge under the original trial lease and
    /// cutoff. As with ordinary input, `eligible` is a pure synchronous veto;
    /// never dispatch native work or block here. No deadline can be supplied
    /// by the caller. A late/error/drop after reservation retires the owner;
    /// earlier accepted bytes are not undone, and the edge must not be retried.
    #[doc(hidden)]
    pub async fn send_shift_trial_edge(
        &mut self,
        lease: &ClientShiftLease,
        pressed: bool,
        eligible: impl FnMut() -> bool,
    ) -> Result<(), SessionFailure> {
        self.check_live()?;
        if let Some(tap) = &mut self.tap {
            if let Some(err) = self.link.0.close_reason() {
                return Err(err.into());
            }
            if self
                .control
                .as_ref()
                .is_some_and(|control| control.read.used != 0)
            {
                return Err(SessionFailure::ShiftTapProtocol);
            }
            tap.take_down(pressed, self.link.0.remote_address())?;
        }
        let retire = |streams: &mut Option<ClientControl>| {
            interrupt_client_control(&self.link, &self.data, streams);
        };
        ClientShiftControl {
            core: &mut self.core,
            streams: &mut self.control,
            sequence: &mut self.sequence,
        }
        .write(lease, pressed, eligible, Instant::now, retire)
        .await
    }

    pub async fn enter_focus(&mut self) -> Result<(), SessionFailure> {
        self.require_ordinary()?;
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
    /// Leave focus, discarding the distinction between no change and an ordered write.
    pub async fn leave_focus(&mut self) -> Result<(), SessionFailure> {
        self.leave_focus_with_outcome().await.map(|_| ())
    }

    /// Clear local focus and, if needed, write its cleanup to the ordered control stream.
    /// Neither outcome grants permission to restore focus. The caller must match the
    /// exact connection and generation and verify any retirement separately.
    pub async fn leave_focus_with_outcome(&mut self) -> Result<FocusLeaveOutcome, SessionFailure> {
        self.require_ordinary()?;
        self.check_live()?;
        send_focus_leave(self.core.leave_focus(), move |message| self.send(message)).await
    }
    pub async fn heartbeat(&mut self) -> Result<(), SessionFailure> {
        self.require_ordinary()?;
        self.check_live()?;
        let lease_id = self.core.lease_id().ok_or(SessionError::NoLease)?;
        self.send(Control::Heartbeat {
            session: self.core.info().session,
            lease_id,
        })
        .await
    }
    pub fn transport_timed_out(&self) -> bool {
        matches!(self.link.0.close_reason(), Some(ConnectionError::TimedOut))
    }

    fn check_live(&mut self) -> Result<(), SessionFailure> {
        if !self.data.is_live() {
            self.retire(None);
            return Err(SessionFailure::Closed);
        }
        Ok(())
    }

    async fn send(&mut self, message: Control) -> Result<(), SessionFailure> {
        let mut operation = client_operation(&self.link, &self.data, &mut self.control);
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
        operation.complete();
        Ok(())
    }

    /// Poll one control update on the owning scheduler. `Pending` retains
    /// the in-flight bytes and deadline in this connection, not in the
    /// caller. Use the same scheduler to poll again (with its task waker) and
    /// to perform synchronous local work between polls. A ready update has
    /// already passed validation and updated local authority, and an error
    /// has already retired it. Poll control before servicing presentation on
    /// that same owner. No control borrow spans scheduler ticks.
    pub fn poll_receive(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<ClientUpdate, SessionFailure>> {
        self.poll_client_control(cx, None)
    }

    /// Poll the exact Shift trial owner without a presentation permit, even
    /// after the local input lease expires. Use the original owning stop,
    /// not the lease deadline. The persistent cursor is shared with
    /// [`Self::poll_receive`]. A terminal error retires this owner. The
    /// scheduler must arrange a wake at its owning stop; the cursor's timer
    /// is for control I/O, not that cutoff.
    ///
    /// Before reads and before returning a decoded frame for application,
    /// this path samples Quinn's already-recorded close reason. This fences
    /// an observed close, not arrival on the wire or a close racing after
    /// the sample. An actual read or framing error is not reclassified.
    #[doc(hidden)]
    pub fn poll_receive_shift_trial(
        &mut self,
        cx: &mut Context<'_>,
        owning_stop: std::time::Instant,
    ) -> Poll<Result<ClientUpdate, SessionFailure>> {
        self.poll_client_control(cx, Some(Instant::from_std(owning_stop)))
    }

    fn poll_client_control(
        &mut self,
        cx: &mut Context<'_>,
        shift_stop: Option<Instant>,
    ) -> Poll<Result<ClientUpdate, SessionFailure>> {
        if shift_stop.is_none()
            && self
                .control
                .as_ref()
                .is_some_and(|c| c.read.deadline.is_none())
        {
            self.check_live()?;
        }
        // No diagnostic sampling after local control retirement. The live
        // cursor and the link are owned and retired together by this client.
        let control = self.control.as_mut().ok_or(SessionFailure::Closed)?;
        let read = |cx: &mut Context<'_>, bytes: &mut [u8]| control.receive.poll_read(cx, bytes);
        let frame = ready!(match shift_stop {
            None => control.read.poll(cx, read),
            Some(stop) => control.read.poll_observing_close(cx, read, || {
                if Instant::now() >= stop {
                    return Err(SessionFailure::Timeout);
                }
                if let Some(cause) = self.link.0.close_reason() {
                    return Err(cause.into());
                }
                // The reason snapshot takes Quinn's lock. Recheck the
                // owning cutoff after that sample before allowing a read.
                if Instant::now() >= stop {
                    return Err(SessionFailure::Timeout);
                }
                Ok(())
            }),
        });
        let started = frame.is_ok() || control.read.used != 0;
        let result = frame.and_then(|(header, message)| self.apply_control(header, message));
        if let Err(error) = &result {
            if started {
                interrupt_client_control(&self.link, &self.data, &mut self.control);
            } else {
                self.retire(Some(error));
            }
        }
        Poll::Ready(result)
    }

    fn apply_control(
        &mut self,
        header: Header,
        message: Control,
    ) -> Result<ClientUpdate, SessionFailure> {
        let idle = self
            .control
            .as_ref()
            .ok_or(SessionFailure::Closed)?
            .read
            .idle;
        if matches!(idle, ControlIdle::ShiftTap) {
            return Err(SessionFailure::ShiftTapProtocol);
        }
        let update = receive_client_control(&mut self.core, idle, &header, message)?;
        if update == ClientUpdate::GenerationChanged {
            self.sequence = SendSequence::new(0);
            self.data
                .publish_generation(self.core.info().generation, || {});
        } else if matches!(update, ClientUpdate::ViewFinished(_)) {
            self.data.stop_clipboard();
            self.data.fence_files();
        }
        if matches!(
            update,
            ClientUpdate::ViewFinished(_)
                | ClientUpdate::InputReceipt(
                    InputReceipt::DesktopPaused(..) | InputReceipt::DesktopUnavailable(..)
                )
        ) {
            self.data.stop_audio();
        }
        Ok(update)
    }
}

/// A locally applied ACK on the exact trial Acquire. This is not a host
/// expiry, delivery, or native focus receipt. Its stored cutoff cannot be
/// replaced for an edge, and its scope cannot name a different client/lease.
#[must_use]
pub struct ClientShiftLease {
    scope: ClientInputScope,
    lease_id: u64,
    attempt: ShiftAcquireAttempt,
}

impl ClientShiftLease {
    pub fn deadline(&self) -> std::time::Instant {
        self.attempt.cutoff.0.into_std()
    }

    pub fn lease_id(&self) -> u64 {
        self.lease_id
    }

    pub fn input_scope(&self) -> &ClientInputScope {
        &self.scope
    }
}

/// Positive local milestones only; neither proves native viewer confirmation.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ShiftTapClientAcquire {
    #[default]
    NotObserved,
    WriteComplete,
    AckActivated,
}

struct ShiftAcquireAttempt {
    request: u64,
    cutoff: ShiftCutoff,
}

#[derive(Clone, Copy)]
struct ShiftCutoff(Instant);

impl ShiftCutoff {
    fn from_anchor(anchor: Instant, owning_stop: Option<Instant>) -> Self {
        // As in the focus probe, the host floors its lease timestamp to whole
        // milliseconds. An anchor before Acquire can only underestimate the
        // expiry time of a matching grant; it is not proof of host Expired.
        let floor = anchor + Duration::from_millis(LEASE_TIMEOUT_MS - 1);
        Self(owning_stop.map_or(floor, |stop| stop.min(floor)))
    }

    fn check(self, now: Instant) -> Result<(), SessionFailure> {
        if now >= self.0 {
            return Err(SessionFailure::LocalShiftCutoff);
        }
        Ok(())
    }
}

trait TrialRead {
    fn poll_trial_read(
        &mut self,
        cx: &mut Context<'_>,
        bytes: &mut [u8],
    ) -> Poll<Result<usize, quinn::ReadError>>;
}

impl TrialRead for RecvStream {
    fn poll_trial_read(
        &mut self,
        cx: &mut Context<'_>,
        bytes: &mut [u8],
    ) -> Poll<Result<usize, quinn::ReadError>> {
        self.poll_read(cx, bytes)
    }
}

trait TrialWrite {
    fn poll_trial_write(
        &mut self,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<Result<usize, quinn::WriteError>>;
}

impl TrialWrite for SendStream {
    fn poll_trial_write(
        &mut self,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<Result<usize, quinn::WriteError>> {
        Pin::new(self).poll_write(cx, bytes)
    }
}

struct ClientShiftControl<'a, S, R> {
    core: &'a mut ClientSession,
    streams: &'a mut Option<ClientControl<S, R>>,
    sequence: &'a mut SendSequence,
}

impl<S: TrialWrite, R: TrialRead> ClientShiftControl<'_, S, R> {
    async fn acquire(
        self,
        cutoff: ShiftCutoff,
        now: impl Fn() -> Instant,
        trace: Option<&mut ShiftTapClientAcquire>,
        interrupt: impl FnOnce(&mut Option<ClientControl<S, R>>),
        publish_generation: impl FnOnce(u64),
    ) -> Result<ClientShiftLease, SessionFailure> {
        let control = self.streams.as_ref().ok_or(SessionFailure::Closed)?;
        let tap = matches!(control.read.idle, ControlIdle::ShiftTap);
        let mut trace = trace.filter(|_| tap);
        if !matches!(
            control.read.idle,
            ControlIdle::Standard | ControlIdle::ShiftTap
        ) {
            return Err(SessionError::CapabilityDenied.into());
        }
        cutoff.check(now())?;
        let message = match self.core.enter_focus() {
            Ok(message) => message,
            Err(error) => {
                if !ignorable(error) {
                    interrupt(self.streams);
                }
                return Err(error.into());
            }
        };
        let Control::Acquire { request_id, .. } = message else {
            unreachable!("enter_focus only issues Acquire");
        };
        let attempt = ShiftAcquireAttempt {
            request: request_id,
            cutoff,
        };
        // From minting the request, every exit except one matching, activated
        // ACK interrupts this owner. An idle reader is not an idle acquisition.
        let mut operation = ClientOperation::new(self.streams, interrupt);
        cutoff.check(now())?;
        let generation = self.core.info().generation;
        let frame = EncodedControl::new(generation, self.sequence.reserve()?, message)?;
        write_shift_frame(&mut operation.control().send, &frame, cutoff, &now, || true).await?;
        if let Some(trace) = trace.as_deref_mut() {
            *trace = ShiftTapClientAcquire::WriteComplete;
        }
        let control = operation.control();
        let (header, message) = timeout_at(
            cutoff.0,
            poll_fn(|cx| {
                control.read.poll_guarded(
                    cx,
                    |cx, bytes| control.receive.poll_trial_read(cx, bytes),
                    |_| cutoff.check(now()),
                )
            }),
        )
        .await
        .map_err(|_| SessionFailure::LocalShiftCutoff)??;
        if tap && (!matches!(message, Control::AcquireAck { .. }) || header.sequence != 1) {
            return Err(SessionFailure::ShiftTapProtocol);
        }
        let update = match self
            .core
            .prepare_shift_trial_control(&header, message, attempt.request)
        {
            Ok(PreparedClientUpdate::AcquireAck(ack)) => {
                // The exact frame has been read, decoded and validated. Nothing
                // but the assignment to Focus::Active follows this time check.
                cutoff.check(now())?;
                let update = ack.activate();
                if let Some(trace) = trace {
                    *trace = ShiftTapClientAcquire::AckActivated;
                }
                update
            }
            Ok(PreparedClientUpdate::Applied(update)) => update,
            Err(error) if ignorable(error) => ClientUpdate::Ignored,
            Err(error) => return Err(error.into()),
        };
        if update == ClientUpdate::GenerationChanged {
            *self.sequence = SendSequence::new(0);
            publish_generation(self.core.info().generation);
        }
        if update != ClientUpdate::Acquired {
            return Err(SessionFailure::ShiftAcquireUnexpected(update));
        }
        let lease = ClientShiftLease {
            scope: self
                .core
                .input_scope()
                .expect("only a matching active ACK succeeds"),
            lease_id: self
                .core
                .lease_id()
                .expect("matching ACK activates exactly one lease"),
            attempt,
        };
        operation.complete();
        Ok(lease)
    }

    async fn write(
        self,
        lease: &ClientShiftLease,
        pressed: bool,
        mut eligible: impl FnMut() -> bool,
        now: impl Fn() -> Instant,
        interrupt: impl FnOnce(&mut Option<ClientControl<S, R>>),
    ) -> Result<(), SessionFailure> {
        self.streams.as_ref().ok_or(SessionFailure::Closed)?;
        let cutoff = lease.attempt.cutoff;
        let key = HeldInput::Key(Key {
            scan: 0x2a,
            extended: false,
        });
        let event = if pressed {
            InputEvent::Down(key)
        } else {
            InputEvent::Up(key)
        };
        let message = self.core.input_message(&lease.scope, event)?;
        let generation = self.core.info().generation;
        if !eligible() {
            return Err(SessionFailure::LocalInputVeto);
        }
        cutoff.check(now())?;
        let mut operation = ClientOperation::new(self.streams, interrupt);
        let frame = EncodedControl::new(generation, self.sequence.reserve()?, message)?;
        let io_deadline = write_shift_frame(
            &mut operation.control().send,
            &frame,
            cutoff,
            &now,
            eligible,
        )
        .await?;
        check_shift_write_deadline(cutoff, io_deadline, now())?;
        operation.complete();
        Ok(())
    }
}

async fn write_shift_frame(
    send: &mut impl TrialWrite,
    frame: &EncodedControl,
    cutoff: ShiftCutoff,
    now: impl Fn() -> Instant,
    mut eligible: impl FnMut() -> bool,
) -> Result<Instant, SessionFailure> {
    let io_deadline = now() + IO_LIMIT;
    let wake = cutoff.0.min(io_deadline);
    let mut remaining = frame.as_slice();
    timeout_at(
        wake,
        poll_fn(|cx| {
            let result = poll_control_frame(
                cx,
                &mut remaining,
                || {
                    if !eligible() {
                        return Err(SessionFailure::LocalInputVeto);
                    }
                    check_shift_write_deadline(cutoff, io_deadline, now())
                },
                &mut |cx, bytes| send.poll_trial_write(cx, bytes),
            );
            if result.is_pending() {
                check_shift_write_deadline(cutoff, io_deadline, now())?;
            }
            result
        }),
    )
    .await
    .map_err(|_| {
        if io_deadline < cutoff.0 {
            SessionFailure::Timeout
        } else {
            SessionFailure::LocalShiftCutoff
        }
    })??;
    Ok(io_deadline)
}

fn check_shift_write_deadline(
    cutoff: ShiftCutoff,
    io_deadline: Instant,
    now: Instant,
) -> Result<(), SessionFailure> {
    if io_deadline < cutoff.0 && now >= io_deadline {
        return Err(SessionFailure::Timeout);
    }
    cutoff.check(now)
}

async fn send_focus_leave<F: Future<Output = Result<(), SessionFailure>>>(
    message: Option<Control>,
    send: impl FnOnce(Control) -> F,
) -> Result<FocusLeaveOutcome, SessionFailure> {
    let Some(message) = message else {
        return Ok(FocusLeaveOutcome::NoChange);
    };
    send(message).await?;
    Ok(FocusLeaveOutcome::Ordered)
}

fn begin_input_frame<T>(
    eligible: &mut impl FnMut() -> bool,
    begin: impl FnOnce() -> T,
    sequence: &mut SendSequence,
    generation: u64,
    message: Control,
) -> Result<(T, EncodedControl), SessionFailure> {
    if !eligible() {
        return Err(SessionFailure::LocalInputVeto);
    }
    let operation = begin();
    let frame = EncodedControl::new(generation, sequence.reserve()?, message)?;
    Ok((operation, frame))
}

async fn write_input_frame(
    frame: &EncodedControl,
    mut eligible: impl FnMut() -> bool,
    deadline: Instant,
    mut now: impl FnMut() -> Instant,
    mut poll_write: impl FnMut(&mut Context<'_>, &[u8]) -> Poll<Result<usize, quinn::WriteError>>,
) -> Result<(), SessionFailure> {
    let mut remaining = frame.as_slice();
    // The timer wakes a stalled write. The exclusive cutoff and eligibility
    // must pass again before each Quinn poll and after the final prefix.
    timeout_at(
        deadline,
        poll_fn(|cx| {
            poll_control_frame(
                cx,
                &mut remaining,
                || {
                    if !eligible() {
                        return Err(SessionFailure::LocalInputVeto);
                    }
                    if now() >= deadline {
                        return Err(SessionFailure::Timeout);
                    }
                    Ok(())
                },
                &mut poll_write,
            )
        }),
    )
    .await
    .map_err(|_| SessionFailure::Timeout)?
}

fn poll_control_frame<E: From<SessionFailure>>(
    cx: &mut Context<'_>,
    remaining: &mut &[u8],
    mut check: impl FnMut() -> Result<(), E>,
    poll_write: &mut impl FnMut(&mut Context<'_>, &[u8]) -> Poll<Result<usize, quinn::WriteError>>,
) -> Poll<Result<(), E>> {
    loop {
        check()?;
        if remaining.is_empty() {
            return Poll::Ready(Ok(()));
        }
        let written = ready!(poll_write(cx, remaining)).map_err(SessionFailure::from)?;
        if written == 0 {
            return Poll::Ready(Err(SessionFailure::from(io::Error::from(
                io::ErrorKind::WriteZero,
            ))
            .into()));
        }
        *remaining = &remaining[written..];
    }
}

fn receive_client_control(
    core: &mut ClientSession,
    idle: ControlIdle,
    header: &Header,
    message: Control,
) -> Result<ClientUpdate, SessionFailure> {
    if let Control::CancelAcquire {
        session,
        request_id,
    } = message
        && idle.interactive()
    {
        return Ok(core.receive_acquire_refusal(header, session, request_id)?);
    }
    if let Control::InputReceipt { session, receipt } = message {
        if !idle.continuous_input()
            || (matches!(
                receipt,
                InputReceipt::DesktopPaused(..) | InputReceipt::DesktopUnavailable(_)
            ) && !idle.interactive())
        {
            return Err(SessionError::WrongDirection.into());
        }
        return Ok(core.receive_input_receipt(header, session, receipt)?);
    }
    if let Control::Cursor {
        session,
        lease_id,
        shape,
    } = message
    {
        if !idle.interactive() {
            return Err(SessionError::WrongDirection.into());
        }
        return Ok(core.receive_cursor(header, session, lease_id, shape)?);
    }
    if let Control::DesktopPulse { session } = message {
        if !idle.interactive() {
            return Err(SessionError::WrongDirection.into());
        }
        return Ok(core.receive_desktop_pulse(header, session)?);
    }
    if let Control::ReleaseAck { session, lease_id } = message {
        if !idle.interactive() {
            return Err(SessionError::WrongDirection.into());
        }
        return Ok(core.receive_release_ack(header, session, lease_id)?);
    }
    if let Some(expected) = idle.view_capabilities() {
        match message {
            Control::ViewFinished(view) if idle.interactive() => {
                return Ok(core.receive_interactive_finished(header, view)?);
            }
            Control::ViewFinished(view) => return Ok(core.receive_view_finished(header, view)?),
            Control::GenerationChanged { generation, .. } => {
                if core.info().capabilities != expected {
                    return Err(SessionError::CapabilityDenied.into());
                }
                if generation > LAST_VIEW_GENERATION {
                    return Err(SessionError::ViewRecoveryExhausted.into());
                }
                // A skipped successor can now fall inside the budget. Fail
                // closed on scope/order errors rather than ignoring the notice.
                return Ok(core.receive(header, message)?);
            }
            _ => {}
        }
    }
    match core.receive(header, message) {
        Ok(update) => Ok(update),
        Err(error) if ignorable(error) => Ok(ClientUpdate::Ignored),
        Err(error) => Err(error.into()),
    }
}

fn failure_close_code(failure: &SessionFailure) -> u32 {
    match failure {
        SessionFailure::Rejected(reject) => *reject as u32,
        _ => FAILED_CLOSE,
    }
}

fn retirement_close(failure: Option<&SessionFailure>) -> (u32, &'static [u8]) {
    match failure {
        Some(failure) => (failure_close_code(failure), b"session rejected or retired"),
        None => (NORMAL_CLOSE, b"session ended"),
    }
}

fn close_link(link: &Link, failure: Option<&SessionFailure>) {
    let (code, reason) = retirement_close(failure);
    link.0.close(code.into(), reason);
}

struct ControlRead {
    idle: ControlIdle,
    bytes: [u8; HEADER_LEN + MAX_CONTROL_BODY],
    used: usize,
    header: Option<Header>,
    deadline: Option<Pin<Box<Sleep>>>,
}

impl ControlRead {
    fn new(idle: ControlIdle) -> Self {
        Self {
            idle,
            bytes: [0; HEADER_LEN + MAX_CONTROL_BODY],
            used: 0,
            header: None,
            deadline: None,
        }
    }
    fn poll(
        &mut self,
        cx: &mut Context<'_>,
        poll_read: impl FnMut(&mut Context<'_>, &mut [u8]) -> Poll<Result<usize, quinn::ReadError>>,
    ) -> Poll<Result<(Header, Control), SessionFailure>> {
        self.poll_guarded(cx, poll_read, |_| Ok(()))
    }

    fn poll_observing_close(
        &mut self,
        cx: &mut Context<'_>,
        poll_read: impl FnMut(&mut Context<'_>, &mut [u8]) -> Poll<Result<usize, quinn::ReadError>>,
        observe: impl Fn() -> Result<(), SessionFailure>,
    ) -> Poll<Result<(Header, Control), SessionFailure>> {
        // Preserve a reason already recorded with either an idle or an
        // in-flight cursor. Guard every sub-read, including a same-poll retry.
        observe()?;
        let result = self.poll_guarded(cx, poll_read, |cursor_deadline| {
            observe()?;
            // An open observation can block on Quinn's lock. Recheck the
            // cursor's own budget after it returns, without masking a close.
            if Instant::now() >= cursor_deadline {
                return Err(SessionFailure::Timeout);
            }
            Ok(())
        });
        if matches!(result, Poll::Ready(Ok(_))) {
            // Do not publish buffered control after observing a close, but
            // never query again to replace an already observed error or FIN.
            observe()?;
        }
        result
    }

    fn poll_guarded(
        &mut self,
        cx: &mut Context<'_>,
        mut poll_read: impl FnMut(&mut Context<'_>, &mut [u8]) -> Poll<Result<usize, quinn::ReadError>>,
        check: impl Fn(Instant) -> Result<(), SessionFailure>,
    ) -> Poll<Result<(Header, Control), SessionFailure>> {
        let deadline = self
            .deadline
            .get_or_insert_with(|| Box::pin(sleep(self.idle.limit())));
        loop {
            // A scheduler tick may bring us back after expiry with bytes
            // already readable. Don't rely on the timer-wheel wake order.
            if Instant::now() >= deadline.deadline() {
                return Poll::Ready(Err(SessionFailure::Timeout));
            }
            let end = match self.header {
                Some(header) => HEADER_LEN + header.payload_len as usize,
                None if self.used == 0 => 1, // separate first-byte idle budget
                None => HEADER_LEN,
            };
            check(deadline.deadline())?;
            let n = match poll_read(cx, &mut self.bytes[self.used..end]) {
                Poll::Pending => {
                    let waited = deadline
                        .as_mut()
                        .poll(cx)
                        .map(|()| Err(SessionFailure::Timeout));
                    if waited.is_pending() {
                        check(deadline.deadline())?;
                    }
                    return waited;
                }
                Poll::Ready(result) => result?,
            };
            if n == 0 {
                return Poll::Ready(Err(SessionFailure::EndOfControl));
            }
            let now = Instant::now();
            if now >= deadline.deadline() {
                return Poll::Ready(Err(SessionFailure::Timeout));
            }
            if self.used == 0 {
                deadline.as_mut().reset(now + IO_LIMIT);
            }
            self.used += n;
            if self.used == end {
                if let Some(header) = self.header {
                    let control = decode_control(&header, &self.bytes[HEADER_LEN..end])?;
                    self.used = 0;
                    self.header = None;
                    self.deadline = None;
                    return Poll::Ready(Ok((header, control)));
                }
                if end == HEADER_LEN {
                    self.header = Some(checked_control_header(&self.bytes[..HEADER_LEN])?);
                }
            }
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

async fn read_control(
    stream: &mut RecvStream,
    idle: ControlIdle,
) -> Result<(Header, Control), SessionFailure> {
    let mut bytes = [0; HEADER_LEN];
    read_first(idle, stream.read(&mut bytes[..1])).await?;
    read_control_tail(stream, bytes).await
}

async fn read_control_tail(
    stream: &mut RecvStream,
    mut bytes: [u8; HEADER_LEN],
) -> Result<(Header, Control), SessionFailure> {
    timeout(IO_LIMIT, async {
        fill(stream, &mut bytes[1..]).await?;
        let header = checked_control_header(&bytes)?;
        let len = header.payload_len as usize;
        let mut body = [0; MAX_CONTROL_BODY];
        fill(stream, &mut body[..len]).await?;
        Ok((header, decode_control(&header, &body[..len])?))
    })
    .await
    .map_err(|_| SessionFailure::Timeout)?
}

fn checked_control_header(bytes: &[u8]) -> Result<Header, SessionFailure> {
    let header = Header::decode(bytes)?;
    if header.kind != Kind::Control {
        return Err(WireError::WrongKind.into());
    }
    if header.payload_len as usize > MAX_CONTROL_BODY {
        return Err(WireError::PayloadTooLarge.into());
    }
    Ok(header)
}
// Quinn's single `read` is cancel-safe before returning a received byte.
async fn read_first(
    idle: ControlIdle,
    read: impl Future<Output = Result<Option<usize>, quinn::ReadError>>,
) -> Result<(), SessionFailure> {
    match timeout(idle.limit(), read).await {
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
    use std::{cell::Cell, task::Waker};
    use union_core::{lease::MouseButton, session::InputEvent, wire::CAP_BULK};

    #[tokio::test(start_paused = true)]
    async fn paired_accept_shift_tap_allows_attempt_at_119s() {
        let result = paired_accept_timeout(ControlIdle::ShiftTap, sleep(Duration::from_secs(119)));
        assert!(result.await.is_ok(), "a tap attempt at 119s must complete");
    }

    async fn assert_pending_expires_at(mode: ControlIdle, seconds: u64) {
        let start = Instant::now();
        assert!(paired_accept_timeout(mode, pending::<()>()).await.is_err());
        let elapsed = start.elapsed();
        let limit = Duration::from_secs(seconds);
        // Tokio's timer rounds a deadline up to the next millisecond tick.
        assert!(
            (limit..=limit + Duration::from_millis(1)).contains(&elapsed),
            "pending accept expired after {elapsed:?}, expected {limit:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn paired_accept_shift_tap_pending_expires_at_120s() {
        assert_pending_expires_at(ControlIdle::ShiftTap, 120).await;
    }

    #[tokio::test(start_paused = true)]
    async fn foreground_admission_distinguishes_idle_from_a_timed_out_tls_flight() {
        for attempted in [false, true] {
            let cutoff = Instant::now() + Duration::from_secs(120);
            let mut observed = false;
            let waiting = async {
                if !attempted {
                    pending::<()>().await;
                }
                sleep_until(cutoff - Duration::from_secs(1)).await;
                Some(pending::<Result<(), ConnectionError>>())
            };
            let result = managed_flight(Some(cutoff), waiting, || observed = true).await;
            assert_eq!(observed, attempted);
            if attempted {
                assert!(matches!(result, Err(SessionFailure::Timeout)));
            } else {
                assert!(matches!(result, Err(SessionFailure::AdmissionIdle)));
            }
            assert!(Instant::now() >= cutoff);
        }
        let rejected = async { Some(async { Err::<(), _>(ConnectionError::LocallyClosed) }) };
        assert!(matches!(
            managed_flight(None, rejected, || {}).await,
            Err(SessionFailure::Connection(ConnectionError::LocallyClosed))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn foreground_admission_waits_all_day_but_not_for_a_stuck_handshake() {
        for idle in [120, 8 * 3600, 24 * 3600] {
            let at = Instant::now() + Duration::from_secs(idle);
            let waiting = async {
                sleep_until(at).await;
                Some(async { Ok::<_, ConnectionError>(42) })
            };
            let mut attempt = None;
            let result = managed_flight(None, waiting, || attempt = Some(Instant::now())).await;
            assert_eq!(result.unwrap(), 42);
            assert_eq!(attempt, Some(at));
        }
        let start = Instant::now();
        let stalled = async { Some(pending::<Result<(), ConnectionError>>()) };
        assert!(matches!(
            managed_flight(None, stalled, || {}).await,
            Err(SessionFailure::Timeout)
        ));
        assert_eq!(start.elapsed(), VIEW_HANDSHAKE_LIMIT);
    }

    #[tokio::test(start_paused = true)]
    async fn paired_accept_interactive_allows_a_late_attempt_and_expires_at_120s() {
        let attempt = sleep(Duration::from_secs(119));
        assert!(
            paired_accept_timeout(ControlIdle::Interactive, attempt)
                .await
                .is_ok()
        );
        assert_pending_expires_at(ControlIdle::Interactive, 120).await;
        assert_pending_expires_at(ControlIdle::InputLab, 15).await;
    }

    #[tokio::test(start_paused = true)]
    async fn paired_accept_standard_and_view_only_pending_expire_at_15s() {
        assert_pending_expires_at(ControlIdle::Standard, 15).await;
        assert_pending_expires_at(ControlIdle::ViewOnly, 15).await;
    }

    #[tokio::test(start_paused = true)]
    async fn paired_accept_preserves_ready_attempt_priority_at_timeout() {
        let result = paired_accept_timeout(ControlIdle::Standard, sleep(Duration::from_secs(15)));
        assert!(result.await.is_ok());
    }

    #[test]
    fn paired_accept_does_not_change_open_cap_or_shift_tap_control_idle() {
        assert_eq!(IO_LIMIT, Duration::from_secs(2));
        assert_eq!(ControlIdle::ShiftTap.limit(), Duration::from_secs(15));
    }

    fn pin(id: &Identity) -> EnrolledPeer {
        let cert = id.public_peer();
        PeerCertificate::import(cert.role(), &cert.export())
            .unwrap()
            .confirm(cert.fingerprint())
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn playback_audio_reader_epoch_precedes_host_admission_over_delayed_welcome() {
        use crate::tls::{PLAYBACK_AUDIO_ALPN, memory};
        let (host_id, host_pin) = memory::identity(Role::Host).unwrap();
        let (client_id, client_pin) = memory::identity(Role::Client).unwrap();
        let (inbound, outbound) = memory::endpoints_with_alpn(
            &host_id,
            &client_pin,
            Duration::from_millis(100),
            PLAYBACK_AUDIO_ALPN,
        )
        .unwrap();
        let listener = SessionListener::bind_paired(
            interactive::config(&host_id, &client_pin),
            ControlIdle::Interactive,
            || Ok(inbound),
        )
        .unwrap();
        let config = interactive::config(&client_id, &host_pin);
        let opening =
            ClientOpening::new(config.local, config.expected_peer, config.capabilities).unwrap();
        let mut transport =
            client_config_with_alpn(&client_id, &host_pin, PLAYBACK_AUDIO_ALPN).unwrap();
        transport.transport_config(view_transport(Role::Client, PLAYBACK_AUDIO_ALPN));
        let (admitted, client) = tokio::try_join!(
            async {
                let host = listener.accept().await?;
                Ok::<_, SessionFailure>((std::time::Instant::now(), host))
            },
            ClientConnection::connect_endpoint(
                outbound,
                memory::HOST,
                opening,
                transport,
                ControlIdle::Interactive
            )
        )
        .unwrap();
        let (host_observed, host) = admitted;
        assert_eq!(host.info(), client.info());
        let viewer = client.data().playback_reader().unwrap();
        assert!(
            viewer.epoch() <= host_observed,
            "sample the viewer epoch before OPEN, not after delayed WELCOME"
        );
    }

    #[tokio::test]
    async fn live_terminal_requires_explicit_view_and_rejects_early_close() {
        for idle in [ControlIdle::Standard, ControlIdle::ViewOnly] {
            let host_id = Identity::generate(Role::Host).unwrap();
            let client_id = Identity::generate(Role::Client).unwrap();
            let client_pin = pin(&client_id);
            let host_pin = pin(&host_id);
            let listener =
                SessionListener::bind_paired(view_only_config(&host_id, &client_pin), idle, || {
                    PairedListener::bind_session_loopback(&host_id, &client_pin)
                })
                .unwrap();
            let SocketAddr::V4(addr) = listener.local_addr().unwrap() else {
                unreachable!()
            };
            let (host, client) = tokio::try_join!(
                listener.accept(),
                ClientConnection::connect_paired(
                    addr,
                    Ipv4Addr::LOCALHOST,
                    &client_id,
                    &host_pin,
                    view_only_config(&client_id, &host_pin),
                    idle,
                )
            )
            .unwrap();
            assert_eq!(host.info().capabilities, CAP_VIDEO);
            let report = ViewFinished {
                session: host.info().session,
                requested_seconds: 60,
                capture_elapsed_us: 60_000_000,
                frames_published: 2,
            };
            if matches!(idle, ControlIdle::Standard) {
                assert!(matches!(
                    host.run_view(async { Some(report) }, || {}).await,
                    Err(SessionFailure::Authority(SessionError::CapabilityDenied))
                ));
                client.shutdown().await.unwrap();
            } else {
                let (host_end, client_end) =
                    tokio::join!(host.run_view(pending(), || {}), client.shutdown(),);
                assert!(matches!(host_end, Err(SessionFailure::ViewIncomplete)));
                client_end.unwrap();
            }
            listener.shutdown().await.unwrap();
        }
    }

    // Real paired localhost sessions using the same view-only B2 driver as
    // the LAN entry points, without invoking LAN binding or credential stores.
    struct LiveViewFixture {
        listener: SessionListener,
        client: Identity,
        host_pin: EnrolledPeer,
    }

    impl LiveViewFixture {
        fn new() -> Self {
            let host = Identity::generate(Role::Host).unwrap();
            let client = Identity::generate(Role::Client).unwrap();
            let client_pin = pin(&client);
            let listener = SessionListener::bind_paired(
                view_only_config(&host, &client_pin),
                ControlIdle::ViewOnly,
                || {
                    PairedListener::bind_session_view(
                        SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
                        Ipv4Addr::LOCALHOST,
                        &host,
                        &client_pin,
                        UNION_ALPN,
                    )
                },
            )
            .unwrap();
            Self {
                listener,
                client,
                host_pin: pin(&host),
            }
        }

        async fn connect(&self) -> (HostConnection<'_>, ClientConnection) {
            let SocketAddr::V4(addr) = self.listener.local_addr().unwrap() else {
                unreachable!()
            };
            assert_eq!(*addr.ip(), Ipv4Addr::LOCALHOST);
            tokio::try_join!(
                self.listener.accept(),
                ClientConnection::connect_paired(
                    addr,
                    Ipv4Addr::LOCALHOST,
                    &self.client,
                    &self.host_pin,
                    view_only_config(&self.client, &self.host_pin),
                    ControlIdle::ViewOnly,
                )
            )
            .unwrap()
        }
    }

    #[tokio::test]
    async fn live_terminal_after_acknowledged_typed_fin_keeps_control_open_for_eof() {
        use crate::VideoClock;
        use tokio::sync::oneshot;
        use union_core::video::{
            AccessUnit, AuMeta, CodecConfig, ColorMatrix, ColorRange, ConfigMeta, Record,
            VideoReceiver, VideoSender,
        };

        timeout(Duration::from_secs(5), async {
            let fixture = LiveViewFixture::new();
            let (host, mut client) = fixture.connect().await;
            let outbound = host.data();
            let inbound = client.data();
            let session = host.info().session;
            let (saw_pending, wait_pending) = oneshot::channel();
            let revoked = std::cell::Cell::new(false);
            let terminal = async {
                let clock = VideoClock::new();
                let mut writer = outbound
                    .open(DataKind::Video)
                    .await
                    .unwrap()
                    .into_video(clock)
                    .unwrap();
                let scope = writer.scope();
                let mut sender: VideoSender<()> = VideoSender::new(scope).unwrap();
                let config = CodecConfig::new(
                    ConfigMeta {
                        generation: scope.video_generation,
                        config_id: 1,
                        width: 640,
                        height: 360,
                        range: ColorRange::Limited,
                        matrix: ColorMatrix::Bt709,
                    },
                    &[0x67, 1, 2, 3],
                    &[0x68, 4],
                )
                .unwrap();
                writer.send_config(&mut sender, config).await.unwrap();
                let capture_us = clock.now_us().unwrap();
                sender.offer(scope, capture_us, ()).unwrap();
                let (ticket, ()) = sender.submit(scope, capture_us).unwrap().unwrap();
                let au = AccessUnit::new(
                    AuMeta {
                        generation: scope.video_generation,
                        sequence: 0,
                        config_id: 1,
                        capture_us,
                        duration_us: 16_667,
                        keyframe: true,
                    },
                    &[0, 0, 0, 2, 0x65, 0x80],
                )
                .unwrap();
                writer.send_au(&mut sender, ticket, au).await.unwrap();
                writer.finish().await.unwrap();
                // Force the test's app scheduler to observe EOF and a still
                // pending control read before the receipt, never via sleep.
                wait_pending.await.unwrap();
                Some(ViewFinished {
                    session,
                    requested_seconds: 1,
                    capture_elapsed_us: 1_000_000,
                    frames_published: 1,
                })
            };
            let view = async {
                let mut reader = inbound.accept().await.unwrap().into_video().unwrap();
                let mut receiver = VideoReceiver::new(reader.scope()).unwrap();
                let config = reader.receive().await.unwrap().unwrap();
                let Record::Config(config_body) = config.record() else {
                    panic!("expected config")
                };
                receiver
                    .install_config(config.scope(), config_body)
                    .unwrap();
                let record = reader.receive().await.unwrap().unwrap();
                let Record::AccessUnit(au) = record.record() else {
                    panic!("expected AU")
                };
                receiver.accept(record.scope(), au).unwrap();
                assert!(reader.receive().await.unwrap().is_none());
                poll_fn(|cx| {
                    assert!(client.poll_receive(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                assert!(client.live_info().is_some());
                saw_pending.send(()).unwrap();
                let ClientUpdate::ViewFinished(view) = client.receive().await.unwrap() else {
                    panic!("expected host terminal")
                };
                assert_eq!((view.session, view.frames_published), (session, 1));
                assert!(!view.is_full_trial());
                assert!(client.live_info().is_some());
                client.shutdown().await.unwrap();
            };
            let (ended, ()) = tokio::join!(host.run_view(terminal, || revoked.set(true)), view);
            ended.unwrap();
            assert!(revoked.get());
            assert!(outbound.is_drained());
            fixture.listener.shutdown().await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn live_view_recovers_once_after_a_pending_frame_ages_out() {
        use crate::{MAX_DATA_BODY, VideoClock, VideoFailure};
        use quinn::{ReadError, ReadExactError};
        use tokio::sync::oneshot;
        use union_core::video::{
            AccessUnit, AuMeta, CodecConfig, ColorMatrix, ColorRange, ConfigMeta,
            FRAME_AGE_LIMIT_US, Record, Submission, VideoError, VideoReceiver, VideoScope,
            VideoSender,
        };

        fn config(scope: VideoScope) -> CodecConfig<'static> {
            let (sps, pps) = if scope.video_generation == INITIAL_GENERATION {
                (&[0x67, 1, 2, 3], &[0x68, 4])
            } else {
                (&[0x67, 5, 6, 7], &[0x68, 8])
            };
            CodecConfig::new(
                ConfigMeta {
                    generation: scope.video_generation,
                    config_id: scope.video_generation,
                    width: 640,
                    height: 360,
                    range: ColorRange::Limited,
                    matrix: ColorMatrix::Bt709,
                },
                sps,
                pps,
            )
            .unwrap()
        }
        fn submit(
            sender: &mut VideoSender<()>,
            scope: VideoScope,
            clock: VideoClock,
        ) -> Submission {
            let capture_us = clock.now_us().unwrap();
            sender.offer(scope, capture_us, ()).unwrap();
            let (ticket, ()) = sender.submit(scope, capture_us).unwrap().unwrap();
            ticket
        }
        fn au(ticket: Submission, keyframe: bool, bytes: &[u8]) -> AccessUnit<'_> {
            let generation = ticket.scope().video_generation;
            AccessUnit::new(
                AuMeta {
                    generation,
                    sequence: ticket.sequence(),
                    config_id: generation,
                    capture_us: ticket.capture_us(),
                    duration_us: 16_667,
                    keyframe,
                },
                bytes,
            )
            .unwrap()
        }
        async fn bootstrap(
            reader: &mut crate::VideoReader,
            receiver: &mut VideoReceiver,
            expected: &[u8],
        ) {
            let cfg = reader.receive().await.unwrap().expect("fresh config");
            let Record::Config(body) = cfg.record() else {
                panic!("expected config before the first AU");
            };
            let expected_config = config(reader.scope());
            assert_eq!(cfg.scope(), reader.scope());
            assert_eq!(body.meta(), expected_config.meta());
            assert_eq!(body.sps(), expected_config.sps());
            assert_eq!(body.pps(), expected_config.pps());
            receiver.install_config(cfg.scope(), body).unwrap();
            let record = reader.receive().await.unwrap().expect("fresh IDR");
            let Record::AccessUnit(body) = record.record() else {
                panic!("expected IDR after config");
            };
            assert_eq!(record.scope(), reader.scope());
            assert_eq!(body.meta().sequence, 0);
            assert!(body.meta().keyframe);
            assert_eq!(body.avcc(), expected);
            receiver.accept(record.scope(), body).unwrap();
        }

        timeout(Duration::from_secs(5), async {
            let fixture = LiveViewFixture::new();
            let (host, mut client) = fixture.connect().await;
            let command = host.control();
            let mut observed = command.status();
            let mut host_before_notice = command.status();
            let outgoing = host.data();
            let incoming = client.data();
            let authority = client.presentation_authority();
            let initial = host.info();
            assert_eq!(initial, client.info());
            assert_eq!(initial.capabilities, CAP_VIDEO);
            let old = authority.current_scope().unwrap();
            let next = VideoScope {
                control_generation: INITIAL_GENERATION + 1,
                video_generation: INITIAL_GENERATION + 1,
                ..old
            };
            let old_idr = &[0, 0, 0, 2, 0x65, 0x80];
            let fresh_idr = &[0, 0, 0, 2, 0x65, 0x81];
            let (read_bootstrap, withhold_read) = oneshot::channel();
            let (expired, release_read) = oneshot::channel();
            let (saw_reset, allow_command) = oneshot::channel();
            let (acked_fin, try_before_notice) = oneshot::channel();
            let (saw_eof, finish_view) = oneshot::channel();
            let revoked = std::cell::Cell::new(false);
            let terminal = async {
                let clock = VideoClock::new();
                let mut writer = outgoing
                    .open(DataKind::Video)
                    .await
                    .unwrap()
                    .into_video(clock)
                    .unwrap();
                assert_eq!(writer.scope(), old);
                let mut sender = VideoSender::new(old).unwrap();
                writer.send_config(&mut sender, config(old)).await.unwrap();
                let first = submit(&mut sender, old, clock);
                writer
                    .send_au(&mut sender, first, au(first, true, old_idr))
                    .await
                    .unwrap();
                withhold_read.await.unwrap();

                // Withhold reads and exceed the view grant, not just the
                // smaller wire fragment. No peer read can add credit.
                let mut bytes = vec![0x80; crate::tls::VIEW_STREAM_WINDOW as usize + MAX_DATA_BODY];
                let nal_len = (bytes.len() - 4) as u32;
                bytes[..4].copy_from_slice(&nal_len.to_be_bytes());
                bytes[4] = 0x41;
                let head = submit(&mut sender, old, clock);
                let tail = submit(&mut sender, old, clock);
                assert_eq!((head.sequence(), tail.sequence()), (1, 2));
                let body = au(head, false, &bytes);
                let failure = {
                    let watchdog_at = Instant::now() + Duration::from_secs(1);
                    let watchdog = sleep_until(watchdog_at);
                    let publish = writer.send_au(&mut sender, head, body);
                    tokio::pin!(watchdog, publish);
                    let mut was_pending = false;
                    let result = poll_fn(|cx| {
                        // A watchdog wake must never manufacture a work repoll.
                        assert!(
                            watchdog.as_mut().poll(cx).is_pending() && Instant::now() < watchdog_at,
                            "pending publish did not wake at the frame-age deadline"
                        );
                        match publish.as_mut().poll(cx) {
                            Poll::Pending => {
                                was_pending = true;
                                Poll::Pending
                            }
                            Poll::Ready(result) => Poll::Ready(result),
                        }
                    })
                    .await;
                    assert!(was_pending, "following AU never entered a pending publish");
                    result
                };
                assert!(clock.now_us().unwrap() - head.capture_us() > FRAME_AGE_LIMIT_US);
                assert!(
                    matches!(
                        failure,
                        Err(VideoFailure::Codec(VideoError::Retired) | VideoFailure::FrameAge)
                    ),
                    "{failure:?}"
                );
                // No retry. Release only after the actual work returned and
                // the typed writer retired its lane; no native work here.
                assert_eq!(sender.advance(next), Err(VideoError::Outstanding));
                assert_eq!(
                    sender.finish_delivered(head, clock.now_us().unwrap()),
                    Err(VideoError::Retired)
                );
                assert_eq!(sender.release_retired(tail), Err(VideoError::WrongSequence));
                sender.release_retired(head).unwrap();
                sender.release_retired(tail).unwrap();
                assert!(matches!(
                    outgoing.open(DataKind::Video).await,
                    Err(StreamFailure::Capacity)
                ));
                assert_eq!(observed.snapshot().info, initial);
                expired.send(()).unwrap();
                allow_command.await.unwrap();
                command.advance_generation().unwrap();
                let host_status = observed
                    .wait_for(|snap| snap.info.generation != initial.generation)
                    .await
                    .unwrap();
                assert_eq!(
                    host_status.info,
                    SessionInfo {
                        generation: next.control_generation,
                        ..initial
                    }
                );
                assert!(host_status.lease_id.is_none());
                let mut writer = outgoing
                    .open(DataKind::Video)
                    .await
                    .unwrap()
                    .into_video(clock)
                    .unwrap();
                assert_eq!(writer.scope(), next);
                sender.advance(next).unwrap();
                writer.send_config(&mut sender, config(next)).await.unwrap();
                let ticket = submit(&mut sender, next, clock);
                assert_eq!(ticket.sequence(), 0);
                writer
                    .send_au(&mut sender, ticket, au(ticket, true, fresh_idr))
                    .await
                    .unwrap();
                // Confirm arrival at the QUIC peer without an app read. This
                // also proves a real FIN ACK, not just a local finish call.
                writer.finish().await.unwrap();
                acked_fin.send(()).unwrap();
                finish_view.await.unwrap();
                Some(ViewFinished {
                    session: initial.session,
                    requested_seconds: 1,
                    capture_elapsed_us: 350_000,
                    frames_published: 1, // final lane only, not both IDRs
                })
            };
            let view = async {
                let mut reader = incoming.accept().await.unwrap().into_video().unwrap();
                assert_eq!(reader.scope(), old);
                assert!(reader.presentation_authority() == authority);
                let mut receiver = VideoReceiver::new(old).unwrap();
                bootstrap(&mut reader, &mut receiver, old_idr).await;
                read_bootstrap.send(()).unwrap();
                release_read.await.unwrap();
                let error = reader.receive().await.unwrap_err();
                assert!(
                    matches!(error,
                    VideoFailure::Stream(StreamFailure::Read(ReadError::Reset(code)) |
                        StreamFailure::Truncated(ReadExactError::ReadError(ReadError::Reset(code))))
                        if code.into_inner() == 0x110),
                    "expected retired-lane reset, got {error:?}"
                );
                receiver.retire(old).unwrap();
                assert_eq!(authority.current_scope(), Some(old));
                assert_eq!(client.live_info(), Some(initial));
                assert_eq!(host_before_notice.snapshot().info, initial);
                poll_fn(|cx| {
                    assert!(client.poll_receive(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                // The host's command is withheld until the app sees Reset.
                saw_reset.send(()).unwrap();
                try_before_notice.await.unwrap();
                let accept = incoming.accept();
                tokio::pin!(accept);
                poll_fn(|cx| {
                    assert!(
                        accept.as_mut().poll(cx).is_pending(),
                        "successor exposed before verified control"
                    );
                    Poll::Ready(())
                })
                .await;
                assert_eq!(client.live_info(), Some(initial));
                assert_eq!(authority.current_scope(), Some(old));
                assert_eq!(
                    client.receive().await.unwrap(),
                    ClientUpdate::GenerationChanged
                );
                let recovered = SessionInfo {
                    generation: next.control_generation,
                    ..initial
                };
                assert_eq!(client.live_info(), Some(recovered));
                assert_eq!(authority.current_scope(), Some(next));
                let mut reader = accept.await.unwrap().into_video().unwrap();
                assert_eq!(reader.scope(), next);
                assert!(reader.presentation_authority() == authority);
                receiver.advance(next).unwrap();
                bootstrap(&mut reader, &mut receiver, fresh_idr).await;
                assert!(reader.receive().await.unwrap().is_none());
                assert_eq!(client.live_info(), Some(recovered));
                poll_fn(|cx| {
                    assert!(client.poll_receive(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                saw_eof.send(()).unwrap();
                let ClientUpdate::ViewFinished(view) = client.receive().await.unwrap() else {
                    panic!("expected current-generation terminal");
                };
                assert_eq!((view.session, view.frames_published), (initial.session, 1));
                assert!(!view.is_full_trial());
                assert_eq!(client.live_info(), Some(recovered));
                client.shutdown().await
            };
            tokio::try_join!(host.run_view(terminal, || revoked.set(true)), view)
                .expect("view-only driver must accept one host-local recovery");
            assert!(revoked.get());
            assert!(outgoing.is_drained());
            assert!(incoming.is_drained());
            assert!(authority.current_scope().is_none());
            fixture.listener.shutdown().await.unwrap();
        })
        .await
        .unwrap();
    }

    #[test]
    fn host_view_advance_requires_explicit_video_only_driver_and_stops_at_three() {
        let initial = SessionInfo {
            session: [3; 16],
            generation: INITIAL_GENERATION,
            capabilities: CAP_VIDEO,
        };
        for generation in [1, 2] {
            let info = SessionInfo {
                generation,
                ..initial
            };
            assert_eq!(
                ControlIdle::ViewOnly.next_host_generation(true, info),
                Ok(generation + 1)
            );
            assert_eq!(
                ControlIdle::ViewOnly.next_host_generation(false, info),
                Err(SessionError::CapabilityDenied)
            );
            for idle in [ControlIdle::Standard, ControlIdle::ShiftTap] {
                assert_eq!(
                    idle.next_host_generation(true, info),
                    Err(SessionError::CapabilityDenied)
                );
            }
            for capabilities in [CAP_VIDEO | CAP_INPUT, CAP_INPUT, 0] {
                let unsupported = SessionInfo {
                    capabilities,
                    ..info
                };
                assert_eq!(
                    ControlIdle::ViewOnly.next_host_generation(true, unsupported),
                    Err(SessionError::CapabilityDenied)
                );
            }
        }
        for generation in [OPEN_GENERATION, 3, u64::MAX] {
            let info = SessionInfo {
                generation,
                ..initial
            };
            assert_eq!(
                ControlIdle::ViewOnly.next_host_generation(true, info),
                Err(SessionError::ViewRecoveryExhausted)
            );
        }
        let third = SessionInfo {
            generation: 3,
            ..initial
        };
        assert_eq!(
            ControlIdle::Standard.next_host_generation(false, third),
            Ok(4)
        );
    }

    fn test_control_header(generation: u64, sequence: u64, message: Control) -> Header {
        let encoded = EncodedControl::new(generation, sequence, message).unwrap();
        Header::decode(&encoded.as_slice()[..HEADER_LEN]).unwrap()
    }

    #[test]
    fn host_local_stop_requires_standard_negotiated_input() {
        assert!(ControlIdle::Standard.allows_host_local_stop(CAP_INPUT));
        assert!(ControlIdle::Standard.allows_host_local_stop(CAP_INPUT | CAP_VIDEO));
        assert!(!ControlIdle::Standard.allows_host_local_stop(CAP_VIDEO));
        assert!(!ControlIdle::Standard.allows_host_local_stop(0));
        assert!(!ControlIdle::ViewOnly.allows_host_local_stop(CAP_INPUT));
        assert!(!ControlIdle::ViewOnly.allows_host_local_stop(CAP_VIDEO));
    }

    #[tokio::test]
    async fn host_local_stop_ready_never_polls_ready_control() {
        let polls = Cell::new(0);
        let drive = poll_fn(|_| {
            polls.set(polls.get() + 1);
            Poll::Ready(Ok(()))
        });
        let outcome = drive_until_local_stop(std::future::ready(()), drive, || None).await;
        assert_eq!(
            polls.get(),
            0,
            "ready stop must prevent the first control poll"
        );
        assert!(matches!(outcome, Ok(HostRunOutcome::LocalStop)));
    }

    fn stop_with_late_close(
        reason: ConnectionError,
    ) -> Poll<Result<HostRunOutcome, SessionFailure>> {
        let (stop, signal) = tokio::sync::oneshot::channel();
        let recorded_close = Cell::new(None);
        let stop_ready = Cell::new(false);
        let control_ready = Cell::new(false);
        let polls = Cell::new(0);
        let dropped = Cell::new(false);
        let stop_future = async {
            signal.await.unwrap();
            stop_ready.set(true);
        };
        let drive = async {
            let _in_flight = MarkDrop(&dropped);
            poll_fn(|_| {
                polls.set(polls.get() + 1);
                if control_ready.get() {
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Pending
                }
            })
            .await
        };
        let mut run = std::pin::pin!(drive_until_local_stop(stop_future, drive, || {
            assert!(stop_ready.get(), "sample only once the stop has resolved");
            assert!(!dropped.get(), "sample before disposing the pending drive");
            recorded_close.take()
        }));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(run.as_mut().poll(&mut cx).is_pending());
        assert_eq!(polls.get(), 1);

        // The exact connection records a terminal reason after the driver
        // was last polled. Stop and ordinary control are now both ready.
        recorded_close.set(Some(reason));
        control_ready.set(true);
        stop.send(()).unwrap();
        let outcome = run.as_mut().poll(&mut cx);
        assert_eq!(polls.get(), 1, "stop must not repoll ordinary control");
        assert!(dropped.get(), "the pending drive drops before returning");
        outcome
    }

    #[test]
    fn host_local_stop_does_not_mask_recorded_quic_timeout() {
        let outcome = stop_with_late_close(ConnectionError::TimedOut);
        assert!(
            matches!(
                outcome,
                Poll::Ready(Err(SessionFailure::Connection(ConnectionError::TimedOut)))
            ),
            "expected the exact recorded transport timeout, got {outcome:?}"
        );
    }

    #[test]
    fn host_local_stop_does_not_mask_recorded_normal_peer_close() {
        let outcome = stop_with_late_close(ConnectionError::ApplicationClosed(
            quinn::ApplicationClose {
                error_code: NORMAL_CLOSE.into(),
                reason: Default::default(),
            },
        ));
        assert!(
            matches!(outcome, Poll::Ready(Ok(HostRunOutcome::ControlEnded))),
            "expected normal control end, got {outcome:?}"
        );
    }

    struct MarkDrop<'a>(&'a Cell<bool>);

    impl Drop for MarkDrop<'_> {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    #[test]
    fn host_local_stop_pending_drops_control_before_settling_without_repoll() {
        let (stop, signal) = tokio::sync::oneshot::channel();
        let polls = Cell::new(0);
        let dropped = Cell::new(false);
        let runnable = Cell::new(false);
        let drive = async {
            let _in_flight = MarkDrop(&dropped);
            poll_fn(|_| {
                polls.set(polls.get() + 1);
                if runnable.get() {
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Pending
                }
            })
            .await
        };
        let stop_future = async { signal.await.unwrap() };
        let mut run = std::pin::pin!(drive_until_local_stop(stop_future, drive, || None));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(run.as_mut().poll(&mut cx).is_pending());
        assert_eq!(polls.get(), 1);
        assert!(!dropped.get());
        // An ordinary wake keeps the same in-flight operation alive.
        assert!(run.as_mut().poll(&mut cx).is_pending());
        assert_eq!(polls.get(), 2);
        assert!(!dropped.get());

        runnable.set(true);
        stop.send(()).unwrap();
        let outcome = run.as_mut().poll(&mut cx);
        assert_eq!(
            polls.get(),
            2,
            "observed stop must prevent a later control poll"
        );
        assert!(
            dropped.get(),
            "in-flight control must drop before stop settles"
        );
        assert!(matches!(
            outcome,
            Poll::Ready(Ok(HostRunOutcome::LocalStop))
        ));
    }

    #[test]
    fn host_local_stop_cancel_drops_pending_stop_and_control() {
        let stop_dropped = Cell::new(false);
        let drive_dropped = Cell::new(false);
        {
            let stop = async {
                let _signal = MarkDrop(&stop_dropped);
                pending::<()>().await;
            };
            let drive = async {
                let _in_flight = MarkDrop(&drive_dropped);
                pending::<Result<(), SessionFailure>>().await
            };
            let mut run = std::pin::pin!(drive_until_local_stop(stop, drive, || panic!(
                "cancelled stop must not sample close reason"
            )));
            assert!(
                run.as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
            assert!(!stop_dropped.get() && !drive_dropped.get());
        }
        assert!(stop_dropped.get() && drive_dropped.get());
    }

    #[tokio::test]
    async fn host_local_stop_unstopped_completion_and_failure_remain_distinct() {
        let unexpected_close_sample = || panic!("pending stop must not sample close reason");
        for completion in [Ok(()), Err(ConnectionError::LocallyClosed.into())] {
            let outcome = drive_until_local_stop(
                pending(),
                std::future::ready(completion),
                unexpected_close_sample,
            )
            .await;
            assert!(matches!(outcome, Ok(HostRunOutcome::ControlEnded)));
        }
        let failure = std::future::ready(Err(SessionFailure::Timeout));
        assert!(matches!(
            drive_until_local_stop(pending(), failure, unexpected_close_sample).await,
            Err(SessionFailure::Timeout)
        ));
    }

    fn host_local_stop_release_fixture() -> (HostState, Header, Control, SessionToken) {
        let owed = LOCAL_STOP_RELEASES;
        let capabilities = CAP_INPUT | CAP_VIDEO;
        let mut state = HostState::new(HostSession::new([1; 16], [2; 16], capabilities).unwrap());
        let open = Control::Open {
            instance: [2; 16],
            capabilities,
            version: union_core::PROTOCOL_VERSION,
        };
        let header = test_control_header(OPEN_GENERATION, HANDSHAKE_SEQUENCE, open);
        let session = [3; 16];
        let token = state.admit(&header, open, || Ok(session)).unwrap().token;
        let acquire = Control::Acquire {
            session,
            request_id: 1,
        };
        let HostAction::Acquire(request) = state
            .authority
            .receive(
                token,
                &test_control_header(INITIAL_GENERATION, 0, acquire),
                acquire,
                0,
            )
            .unwrap()
        else {
            panic!("expected a valid acquire")
        };
        let Control::AcquireAck { lease_id, .. } = state.authority.grant(request, 0).unwrap()
        else {
            panic!("expected a granted lease")
        };
        for (sequence, input) in (1..).zip(owed.into_iter().rev()) {
            let down = match input {
                HeldInput::Key(key) => Control::Key {
                    session,
                    lease_id,
                    key,
                    pressed: true,
                },
                HeldInput::Button(button) => Control::Button {
                    session,
                    lease_id,
                    button,
                    pressed: true,
                },
            };
            let HostAction::Input(permit) = state
                .authority
                .receive(
                    token,
                    &test_control_header(INITIAL_GENERATION, sequence, down),
                    down,
                    0,
                )
                .unwrap()
            else {
                panic!("expected a valid input permit")
            };
            assert_eq!(permit.event(), InputEvent::Down(input));
            // Inject nothing; record only the synthetic receipt in the real ledger.
            permit.record_injected().unwrap();
        }
        assert!(state.cleanup.is_empty());
        assert!(matches!(
            state.admit(&header, open, || Ok([4; 16])),
            Err(SessionFailure::Rejected(Reject::Busy))
        ));

        state.disconnect_owner(token);
        assert!(matches!(
            state.authority.info(token),
            Err(SessionError::InvalidToken)
        ));
        assert_eq!(
            state.cleanup, owed,
            "retirement must preserve the exact release obligations in ledger order"
        );
        (state, header, open, token)
    }

    // Test values only: no platform classification in transport.
    const LOCAL_STOP_RELEASES: [HeldInput; 3] = [
        HeldInput::Key(union_core::lease::Key {
            scan: 0x2a,
            extended: false,
        }),
        HeldInput::Key(union_core::lease::Key {
            scan: 0x30,
            extended: false,
        }),
        HeldInput::Button(MouseButton::Left),
    ];

    #[test]
    fn host_local_stop_retirement_preserves_exact_release_and_fences_replacement() {
        let owed = LOCAL_STOP_RELEASES;
        let (mut state, header, open, token) = host_local_stop_release_fixture();
        let mut attempted = Vec::new();
        assert_eq!(
            state.release_cleanup(|input| {
                attempted.push(input);
                Err("unconfirmed")
            }),
            Err("unconfirmed")
        );
        assert_eq!(attempted, owed);
        assert!(matches!(
            state.admit(&header, open, || panic!(
                "unconfirmed release must deny allocation"
            )),
            Err(SessionFailure::Rejected(Reject::Busy))
        ));
        let mut confirmed = Vec::new();
        state
            .release_cleanup(|input| {
                confirmed.push(input);
                Ok::<_, ()>(())
            })
            .unwrap();
        assert_eq!(confirmed, owed);
        assert!(state.cleanup.is_empty());
        let replacement = state.admit(&header, open, || Ok([4; 16])).unwrap();
        assert_eq!(
            state.authority.info(replacement.token).unwrap().session,
            [4; 16]
        );
        assert!(matches!(
            state.authority.info(token),
            Err(SessionError::InvalidToken)
        ));
    }

    #[test]
    fn host_local_stop_priority_cleanup_preserves_exact_failed_debt_and_fences_replacement() {
        let [modifier, key, button] = LOCAL_STOP_RELEASES;
        let (mut state, header, open, _) = host_local_stop_release_fixture();
        let priority = |input: &HeldInput| u8::from(*input == modifier);
        let mut attempted = Vec::new();
        let result = state.release_cleanup_by_priority(priority, |input| {
            attempted.push(input);
            if input == key {
                Err("ordinary release refused")
            } else if input == modifier {
                Err("modifier release refused")
            } else {
                Ok(())
            }
        });
        assert_eq!(
            (attempted.as_slice(), result),
            (
                [key, button, modifier].as_slice(),
                Err("ordinary release refused")
            ),
            "attempt all retained inputs in stable priority order and return the first attempted error"
        );
        assert_eq!(state.cleanup, [key, modifier]);
        assert!(matches!(
            state.admit(&header, open, || panic!(
                "retained debt must deny allocation"
            )),
            Err(SessionFailure::Rejected(Reject::Busy))
        ));

        attempted.clear();
        assert_eq!(
            state.release_cleanup_by_priority(
                |_| 0,
                |input| {
                    attempted.push(input);
                    if input == modifier {
                        Err("modifier still unconfirmed")
                    } else {
                        Ok(())
                    }
                },
            ),
            Err("modifier still unconfirmed")
        );
        assert_eq!(attempted, [key, modifier]);
        assert_eq!(state.cleanup, [modifier]);
        assert!(matches!(
            state.admit(&header, open, || panic!(
                "remaining debt must deny allocation"
            )),
            Err(SessionFailure::Rejected(Reject::Busy))
        ));

        attempted.clear();
        state
            .release_cleanup_by_priority(priority, |input| {
                attempted.push(input);
                Ok::<_, ()>(())
            })
            .unwrap();
        assert_eq!(attempted, [modifier]);
        state
            .release_cleanup_by_priority(
                |_| panic!("no retained input to prioritize"),
                |_| -> Result<(), ()> { panic!("no release is owed") },
            )
            .unwrap();
        assert!(state.cleanup.is_empty());
        let replacement = state.admit(&header, open, || Ok([4; 16])).unwrap();
        assert_eq!(
            state.authority.info(replacement.token).unwrap().session,
            [4; 16]
        );
    }

    struct GuardedHost {
        state: Mutex<HostState>,
        token: SessionToken,
        runtime: HostRuntime,
        open: Control,
        acquire: Control,
    }

    impl GuardedHost {
        fn new() -> Self {
            Self::with_capabilities(CAP_INPUT)
        }

        fn with_capabilities(capabilities: u32) -> Self {
            let mut state =
                HostState::new(HostSession::new([1; 16], [2; 16], capabilities).unwrap());
            let open = Control::Open {
                instance: [2; 16],
                capabilities: CAP_INPUT,
                version: union_core::PROTOCOL_VERSION,
            };
            let session = [3; 16];
            let token = state
                .admit(
                    &test_control_header(OPEN_GENERATION, HANDSHAKE_SEQUENCE, open),
                    open,
                    || Ok(session),
                )
                .unwrap()
                .token;
            let (status, _) = watch::channel(HostStatus {
                info: state.authority.info(token).unwrap(),
                lease_id: None,
                heartbeats: 0,
                last_ignored: None,
            });
            Self {
                state: Mutex::new(state),
                token,
                open,
                runtime: HostRuntime {
                    status,
                    clock: Instant::now(),
                    deadline: None,
                    sequence: SendSequence::new(1),
                },
                acquire: Control::Acquire {
                    session,
                    request_id: 1,
                },
            }
        }

        fn receive<F: FnMut() -> bool>(
            &mut self,
            sequence: u64,
            message: Control,
            guard: &mut HostInputGuard<F>,
        ) -> Result<Option<Control>, SessionFailure> {
            self.runtime.receive(
                || self.state.lock().unwrap(),
                self.token,
                test_control_header(INITIAL_GENERATION, sequence, message),
                message,
                Some(guard),
            )
        }

        fn acquire(&mut self, guard: &mut HostInputGuard<impl FnMut() -> bool>) -> u64 {
            let Some(Control::AcquireAck {
                lease_id,
                request_id: 1,
                ..
            }) = self.receive(0, self.acquire, guard).unwrap()
            else {
                panic!("expected a logical lease ACK")
            };
            assert_eq!(self.runtime.status.borrow().lease_id, Some(lease_id));
            lease_id
        }
    }

    // Arbitrary physical key for the portable fixture, not a platform policy.
    const RECEIPT_KEY: Key = Key {
        scan: 0x1d,
        extended: true,
    };
    const RECEIPT_HELD: HeldInput = HeldInput::Key(RECEIPT_KEY);

    fn receipt_record(generation: u64, sequence: u64, message: Control) -> (Header, Control) {
        let encoded = EncodedControl::new(generation, sequence, message).unwrap();
        decode_receipt_record(encoded.as_slice())
    }

    fn decode_receipt_record(bytes: &[u8]) -> (Header, Control) {
        let (header, body) = bytes.split_at(HEADER_LEN);
        let header = checked_control_header(header).unwrap();
        (header, decode_control(&header, body).unwrap())
    }

    #[test]
    fn receipts_are_refused_outside_continuous_profiles() {
        for mode in [
            ControlIdle::ViewOnly,
            ControlIdle::Standard,
            ControlIdle::ShiftTap,
        ] {
            let mut pair = ReceiptHost::new(CAP_VIDEO | CAP_INPUT);
            pair.acquire(&mut HostInputGuard::new(|| true));
            let message = Control::InputReceipt {
                session: pair.client.info().session,
                receipt: InputReceipt::Released(1),
            };
            let (header, _) = receipt_record(INITIAL_GENERATION, 2, message);
            assert!(matches!(
                receive_client_control(&mut pair.client, mode, &header, message),
                Err(SessionFailure::Authority(SessionError::WrongDirection))
            ));
            assert_eq!(pair.client.lease_id(), Some(1));
        }
    }

    #[test]
    fn host_cancel_only_settles_a_request_on_interactive_control() {
        let mut client = ReceiptHost::new(CAP_VIDEO | CAP_INPUT).client;
        let acquire = client.enter_focus().unwrap();
        let Control::Acquire {
            session,
            request_id,
        } = acquire
        else {
            unreachable!()
        };
        let (header, reply) = receipt_record(
            INITIAL_GENERATION,
            1,
            Control::CancelAcquire {
                session,
                request_id,
            },
        );
        for mode in [
            ControlIdle::Standard,
            ControlIdle::InputLab,
            ControlIdle::ViewOnly,
            ControlIdle::ShiftTap,
        ] {
            assert_eq!(
                receive_client_control(&mut client, mode, &header, reply).unwrap(),
                ClientUpdate::Ignored
            );
        }
        assert_eq!(
            receive_client_control(&mut client, ControlIdle::Interactive, &header, reply).unwrap(),
            ClientUpdate::InputReceipt(InputReceipt::PictureUnavailable)
        );
    }

    #[test]
    fn desktop_pause_is_refused_on_the_logical_input_profile() {
        let mut pair = ReceiptHost::new(CAP_VIDEO | CAP_INPUT);
        pair.acquire(&mut HostInputGuard::new(|| true));
        let message = Control::InputReceipt {
            session: pair.client.info().session,
            receipt: InputReceipt::DesktopPaused(1, 50),
        };
        let (header, message) = receipt_record(INITIAL_GENERATION, 2, message);
        assert!(matches!(
            receive_client_control(&mut pair.client, ControlIdle::InputLab, &header, message),
            Err(SessionFailure::Authority(SessionError::WrongDirection))
        ));
        assert_eq!(pair.client.lease_id(), Some(1));
    }

    #[tokio::test(start_paused = true)]
    async fn text_and_wheel_are_refused_outside_continuous_profiles() {
        for event in [InputEvent::Text('a'), InputEvent::Wheel { dx: 0, dy: 1 }] {
            let mut pair = ReceiptHost::new(CAP_VIDEO | CAP_INPUT);
            let mut guard = HostInputGuard::new(|| true);
            pair.acquire(&mut guard);
            let (header, body) = receipt_record(INITIAL_GENERATION, 1, pair.input(event));
            assert!(matches!(
                pair.runtime.receive(
                    || pair.state.lock().unwrap(),
                    pair.token,
                    header,
                    body,
                    Some(&mut guard),
                ),
                Err(SessionFailure::Authority(SessionError::CapabilityDenied))
            ));
        }

        let lab = InputLab::new().unwrap();
        let (host, mut client) = lab.pair().await.unwrap();
        let mut desktop = LogicalDesktop::default();
        let view = desktop.observer();
        let (result, ()) =
            tokio::join!(host.run_logical(&mut desktop, pending(), || true), async {
                client.enter_focus().await.unwrap();
                assert_eq!(client.receive().await.unwrap(), ClientUpdate::Acquired);
                let scope = client.input_scope().unwrap();
                for mode in [
                    ControlIdle::Standard,
                    ControlIdle::ViewOnly,
                    ControlIdle::ShiftTap,
                ] {
                    client.control.as_mut().unwrap().read.idle = mode;
                    for event in [InputEvent::Text('a'), InputEvent::Wheel { dx: 0, dy: 1 }] {
                        assert!(matches!(
                            client.send_input(&scope, event, || true).await,
                            Err(SessionFailure::Authority(SessionError::CapabilityDenied))
                        ));
                    }
                }
                client.shutdown().await.unwrap();
            });
        assert_eq!(result.unwrap(), HostRunOutcome::ControlEnded);
        assert_eq!(view.snapshot().events, 0);
        lab.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn continuous_input_keeps_a_hold_until_release_without_ending_video() {
        let mut pair = ReceiptHost::new(CAP_VIDEO | CAP_INPUT);
        let mut desktop = LogicalDesktop::default();
        let observer = desktop.observer();
        pair.state.lock().unwrap().logical = Some(desktop.attach().unwrap());
        let mut guard = HostInputGuard::new(|| true);
        pair.acquire(&mut guard);
        let key = HeldInput::Key(RECEIPT_KEY);
        for (seq, event) in [
            (1, InputEvent::Down(key)),
            (2, InputEvent::Pointer { x: 90, y: 51 }),
            (3, InputEvent::Down(HeldInput::Button(MouseButton::Left))),
            (4, InputEvent::Up(HeldInput::Button(MouseButton::Left))),
        ] {
            let (header, body) = receipt_record(INITIAL_GENERATION, seq, pair.input(event));
            pair.runtime
                .receive(
                    || pair.state.lock().unwrap(),
                    pair.token,
                    header,
                    body,
                    Some(&mut guard),
                )
                .unwrap();
        }
        let held = observer.snapshot();
        assert_eq!(held.events, 4);
        assert!(held.is_held(key));
        assert_eq!(held.held_count(), 1);
        assert_eq!(held.last_button_position, Some((90, 51)));
        assert_eq!(held.releases, 1);
        let release = pair.client.leave_focus().unwrap();
        let (header, body) = receipt_record(1, 5, release);
        pair.runtime
            .receive(
                || pair.state.lock().unwrap(),
                pair.token,
                header,
                body,
                Some(&mut guard),
            )
            .unwrap();
        let after = observer.snapshot();
        assert_eq!(after.cleanup_releases, 1);
        assert_eq!(after.held_count(), 0);
        let state = pair.state.lock().unwrap();
        assert!(!state.has_debt());
        assert_eq!(
            state.authority.info(pair.token).unwrap(),
            pair.client.info()
        );
    }

    struct ReceiptHost {
        state: Mutex<HostState>,
        fixture_attestor: OnceLock<KeyReleaseAttestor>,
        runtime: HostRuntime,
        token: SessionToken,
        open: (Header, Control),
        client: ClientSession,
    }

    // Prior controls' local Up double now independently attests delivery after
    // observing the real pending claim. It never bypasses the exact custody path.
    fn witness_release<E>(
        state: &mut HostState,
        attestor: &mut OnceLock<KeyReleaseAttestor>,
        up: impl FnOnce(HeldInput) -> Result<(), E>,
    ) -> Result<(), KeyCleanupError<E>> {
        let record = KeyTrialReceipt(state.bound_trial.as_ref().unwrap().record.clone());
        match state.attempt_key_release(&record, |key| match up(HeldInput::Key(key)) {
            Ok(()) => KeyUpAttempt::Accepted,
            Err(error) => KeyUpAttempt::Uncertain(error),
        })? {
            KeyReleaseAttempt::NoEffectOwed => {}
            KeyReleaseAttempt::Pending(pending) => {
                assert!(state.has_debt(), "accepted is not delivered");
                let delivery = attestor
                    .take()
                    .expect("original fixture owner")
                    .attest_delivery(pending)
                    .expect("exact owned delivery double");
                state.confirm_key_release(delivery).unwrap();
            }
        }
        Ok(())
    }

    impl ReceiptHost {
        fn fixture_record(&self) -> Arc<KeyTrialRecord> {
            let mut state = self.state.lock().unwrap();
            if let Some(bound) = &state.bound_trial {
                return bound.record.clone();
            }
            let (_, request, attestor) = KeyTrialRun::for_owned_key(RECEIPT_KEY);
            state.bind_key_trial(self.token, &request.0).unwrap();
            assert!(self.fixture_attestor.set(attestor).is_ok());
            request.0
        }
        fn new(capabilities: u32) -> Self {
            let opening = ClientOpening::new([2; 16], [1; 16], capabilities).unwrap();
            let open = receipt_record(OPEN_GENERATION, HANDSHAKE_SEQUENCE, opening.open());
            let mut state =
                HostState::new(HostSession::new([1; 16], [2; 16], capabilities).unwrap());
            let Admission { token, welcome } =
                state.admit(&open.0, open.1, || Ok([3; 16])).unwrap();
            let (header, welcome) = receipt_record(INITIAL_GENERATION, HANDSHAKE_SEQUENCE, welcome);
            let client = opening.accept(&header, welcome).unwrap();
            let info = state.authority.info(token).unwrap();
            assert_eq!(client.info(), info);
            assert_eq!(info.capabilities, capabilities);
            let (status, _) = watch::channel(HostStatus {
                info,
                lease_id: None,
                heartbeats: 0,
                last_ignored: None,
            });
            Self {
                state: Mutex::new(state),
                token,
                open,
                client,
                fixture_attestor: OnceLock::new(),
                runtime: HostRuntime {
                    status,
                    clock: Instant::now(),
                    deadline: None,
                    sequence: SendSequence::new(1),
                },
            }
        }

        fn receive(
            &mut self,
            generation: u64,
            sequence: u64,
            message: Control,
            guard: Option<&mut HostInputGuard<impl FnMut() -> bool>>,
            trial: &mut KeyReceiptTrial<impl FnMut(Key) -> KeyDownEffect, impl Fn() -> bool>,
        ) -> Result<HostFrame, SessionFailure> {
            if trial.record.is_none() {
                trial.record = Some(self.fixture_record());
            }
            self.runtime.receive_with_receipt_sink(
                || self.state.lock().unwrap(),
                self.token,
                receipt_record(generation, sequence, message),
                guard,
                Some(trial),
                || None,
            )
        }

        fn acquire(&mut self, guard: &mut HostInputGuard<impl FnMut() -> bool>) -> Control {
            assert!(self.client.input_scope().is_none());
            let acquire = self.client.enter_focus().unwrap();
            let (header, control) = receipt_record(INITIAL_GENERATION, 0, acquire);
            let ack = self
                .runtime
                .receive(
                    || self.state.lock().unwrap(),
                    self.token,
                    header,
                    control,
                    Some(guard),
                )
                .unwrap();
            assert_eq!(
                ack,
                Some(Control::AcquireAck {
                    session: self.client.info().session,
                    request_id: 1,
                    lease_id: 1,
                })
            );
            let (header, ack) = receipt_record(INITIAL_GENERATION, 1, ack.unwrap());
            assert_eq!(
                receive_client_control(&mut self.client, ControlIdle::Standard, &header, ack)
                    .unwrap(),
                ClientUpdate::Acquired
            );
            assert_eq!(
                self.client.lease_id(),
                self.runtime.status.borrow().lease_id
            );
            assert_eq!(
                self.runtime.deadline,
                Some(self.runtime.clock + Duration::from_millis(LEASE_TIMEOUT_MS))
            );
            acquire
        }

        fn acquire_trial(&mut self) {
            self.acquire(&mut HostInputGuard::new(|| true));
        }

        fn input(&self, event: InputEvent) -> Control {
            self.client
                .input_message(&self.client.input_scope().unwrap(), event)
                .unwrap()
        }

        fn finish(mut self, debt: &[HeldInput]) {
            let open = self.open;
            let token = self.token;
            let (state, attestor) = retire_fixture_owner(&mut self);
            assert!(
                state.cleanup.is_empty(),
                "the trial debt has a distinct, non-retrying owner"
            );
            if !debt.is_empty() {
                assert!(matches!(
                    state.admit(&open.0, open.1, || panic!(
                        "retained debt must fence admission"
                    )),
                    Err(SessionFailure::Rejected(Reject::Busy))
                ));
            }
            let mut released = Vec::new();
            witness_release(state, attestor, |input| {
                released.push(input);
                Ok::<_, ()>(())
            })
            .unwrap();
            assert_eq!(released, debt);
            assert_eq!(
                witness_release(state, attestor, |_| -> Result<(), ()> {
                    panic!("trial release must not repeat")
                }),
                Err(KeyCleanupError::Spent)
            );
            let replacement = state.admit(&open.0, open.1, || Ok([4; 16])).unwrap();
            assert_ne!(replacement.token, token);
        }
    }

    fn receipt_trial<D: FnMut(Key) -> KeyDownEffect>(down: D) -> KeyReceiptTrial<D, fn() -> bool> {
        make_trial(down, || false)
    }

    #[tokio::test(start_paused = true)]
    async fn host_key_receipt_down_retains_exact_disconnect_debt() {
        let mut host = ReceiptHost::new(CAP_INPUT);
        host.acquire_trial();
        let mut guard = HostInputGuard::new(|| true);
        let mut calls = Vec::new();
        let mut trial = receipt_trial(|key| {
            calls.push(key);
            KeyDownEffect::Inserted
        });
        let down = host.input(InputEvent::Down(RECEIPT_HELD));
        assert!(matches!(
            host.receive(INITIAL_GENERATION, 1, down, Some(&mut guard), &mut trial),
            Ok(HostFrame::Next(None))
        ));
        assert_eq!(calls, [RECEIPT_KEY]);
        host.finish(&[RECEIPT_HELD]);
    }

    #[tokio::test(start_paused = true)]
    async fn host_key_receipt_up_settles_without_cleanup_debt() {
        // Up is intent only. Exact debt must remain until the retirement drain.
        let mut host = ReceiptHost::new(CAP_INPUT);
        host.acquire_trial();
        let mut guard = HostInputGuard::new(|| true);
        let mut calls = Vec::new();
        let mut trial = receipt_trial(|key| {
            calls.push(key);
            KeyDownEffect::Inserted
        });
        let down = host.input(InputEvent::Down(RECEIPT_HELD));
        let up = host.input(InputEvent::Up(RECEIPT_HELD));
        assert!(matches!(
            host.receive(INITIAL_GENERATION, 1, down, Some(&mut guard), &mut trial),
            Ok(HostFrame::Next(None))
        ));
        assert!(matches!(
            host.receive(INITIAL_GENERATION, 2, up, Some(&mut guard), &mut trial),
            Ok(HostFrame::End(KeyTrialEnd::MatchingUp))
        ));
        assert_eq!(calls, [RECEIPT_KEY]);
        host.finish(&[RECEIPT_HELD]);
    }

    #[tokio::test(start_paused = true)]
    async fn host_key_receipt_refused_down_creates_no_debt() {
        let mut host = ReceiptHost::new(CAP_INPUT);
        host.acquire_trial();
        let mut guard = HostInputGuard::new(|| true);
        let mut trial = receipt_trial(|_| KeyDownEffect::NoEffect);
        let down = host.input(InputEvent::Down(RECEIPT_HELD));
        assert!(matches!(
            host.receive(INITIAL_GENERATION, 1, down, Some(&mut guard), &mut trial),
            Ok(HostFrame::End(KeyTrialEnd::DownNotRecorded))
        ));
        assert!(matches!(
            trial.record.as_ref().unwrap().accounting.get(),
            Some(KeyDownAccounting::NoEffect)
        ));
        host.finish(&[]);
    }

    #[tokio::test(start_paused = true)]
    async fn host_key_receipt_refused_up_preserves_debt() {
        let mut host = ReceiptHost::new(CAP_INPUT);
        host.acquire_trial();
        let mut guard = HostInputGuard::new(|| true);
        let mut trial = receipt_trial(|_| KeyDownEffect::Inserted);
        let down = host.input(InputEvent::Down(RECEIPT_HELD));
        assert!(matches!(
            host.receive(INITIAL_GENERATION, 1, down, Some(&mut guard), &mut trial),
            Ok(HostFrame::Next(None))
        ));
        assert_eq!(
            witness_release(
                host.state.get_mut().unwrap(),
                &mut host.fixture_attestor,
                |_| -> Result<(), ()> { panic!("cannot release while live") }
            ),
            Err(KeyCleanupError::NotRetired)
        );
        let (state, attestor) = retire_fixture_owner(&mut host);
        assert_eq!(
            witness_release(state, attestor, |key| {
                assert_eq!(key, RECEIPT_HELD);
                Err("known failed up")
            }),
            Err(KeyCleanupError::UpUncertain("known failed up"))
        );
        assert_eq!(
            witness_release(state, attestor, |_| -> Result<(), ()> {
                panic!("refused up cannot be replayed")
            }),
            Err(KeyCleanupError::Spent)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn host_key_receipt_filters_non_keys_unmatched_up_and_missing_or_negative_guard() {
        let mut host = ReceiptHost::new(CAP_INPUT);
        let eligible = Cell::new(true);
        let mut guard = HostInputGuard::new(|| eligible.get());
        let mut trial = receipt_trial(|_| panic!("must not witness an ineligible edge"));
        host.acquire(&mut guard);
        let down = host.input(InputEvent::Down(RECEIPT_HELD));
        let wrong_key = HeldInput::Key(Key {
            extended: !RECEIPT_KEY.extended,
            ..RECEIPT_KEY
        });
        for (sequence, event) in (1..).zip([
            InputEvent::Down(wrong_key),
            InputEvent::Down(HeldInput::Button(MouseButton::Left)),
            InputEvent::Pointer { x: 17, y: -3 },
            InputEvent::Up(RECEIPT_HELD),
        ]) {
            assert!(matches!(
                host.receive(
                    INITIAL_GENERATION,
                    sequence,
                    host.input(event),
                    Some(&mut guard),
                    &mut trial
                ),
                Ok(HostFrame::Next(None))
            ));
            assert_eq!(host.runtime.status.borrow().last_ignored, None);
            assert!(host.state.lock().unwrap().key_trial.is_none());
        }
        assert!(matches!(
            host.receive(
                INITIAL_GENERATION,
                5,
                down,
                None::<&mut HostInputGuard<fn() -> bool>>,
                &mut trial
            ),
            Ok(HostFrame::Next(None))
        ));
        assert_eq!(host.runtime.status.borrow().last_ignored, None);
        eligible.set(false);
        assert!(matches!(
            host.receive(INITIAL_GENERATION, 6, down, Some(&mut guard), &mut trial),
            Err(SessionFailure::HostInputIneligible)
        ));
        host.finish(&[]);
    }

    #[tokio::test(start_paused = true)]
    async fn host_key_receipt_ignores_stale_revoked_and_expired_scope() {
        for expire in [false, true] {
            let mut host = ReceiptHost::new(CAP_INPUT);
            let mut guard = HostInputGuard::new(|| true);
            let mut trial = receipt_trial(|_| {
                panic!("stale, revoked or expired edge must not reach receipt sink")
            });
            host.acquire(&mut guard);
            let down = host.input(InputEvent::Down(RECEIPT_HELD));
            for (generation, sequence, error) in [
                (
                    INITIAL_GENERATION + 1,
                    1,
                    SessionError::Wire(WireError::WrongGeneration),
                ),
                (
                    INITIAL_GENERATION,
                    0,
                    SessionError::Wire(WireError::StaleSequence),
                ),
                (INITIAL_GENERATION, 1, SessionError::WrongSession),
                (
                    INITIAL_GENERATION,
                    2,
                    SessionError::Lease(LeaseError::WrongId),
                ),
            ] {
                let mut control = down;
                if let Control::Key {
                    session, lease_id, ..
                } = &mut control
                {
                    if error == SessionError::WrongSession {
                        *session = [5; 16];
                    }
                    if error == SessionError::Lease(LeaseError::WrongId) {
                        *lease_id += 1;
                    }
                }
                assert!(matches!(
                    host.receive(generation, sequence, control, Some(&mut guard), &mut trial),
                    Ok(HostFrame::Next(None))
                ));
                assert_eq!(host.runtime.status.borrow().last_ignored, Some(error));
                assert_eq!(host.runtime.status.borrow().lease_id, Some(1));
                assert!(host.state.lock().unwrap().key_trial.is_none());
            }
            if expire {
                tokio::time::advance(Duration::from_millis(LEASE_TIMEOUT_MS)).await;
                assert_eq!(Some(Instant::now()), host.runtime.deadline);
                assert!(matches!(
                    host.receive(INITIAL_GENERATION, 3, down, Some(&mut guard), &mut trial),
                    Ok(HostFrame::End(KeyTrialEnd::Expired))
                ));
                assert_eq!(
                    host.runtime.status.borrow().last_ignored,
                    Some(SessionError::Lease(LeaseError::Expired))
                );
            } else {
                let release = host.client.leave_focus().unwrap();
                assert!(matches!(
                    host.receive(INITIAL_GENERATION, 3, release, Some(&mut guard), &mut trial),
                    Ok(HostFrame::End(KeyTrialEnd::OrderedRelease))
                ));
                assert!(matches!(
                    host.receive(INITIAL_GENERATION, 4, down, Some(&mut guard), &mut trial),
                    Ok(HostFrame::Next(None))
                ));
                assert_eq!(
                    host.runtime.status.borrow().last_ignored,
                    Some(SessionError::NoLease)
                );
            }
            assert!(host.runtime.status.borrow().lease_id.is_none());
            assert!(host.runtime.deadline.is_none());
            host.finish(&[]);
        }
    }

    fn prove_key_receipt_lock_admission(at_cutoff: bool, with_sink: bool) {
        let mut host = ReceiptHost::new(CAP_INPUT);
        let samples = Cell::new(0);
        let mut guard = HostInputGuard::new(|| {
            samples.set(samples.get() + 1);
            true
        });
        let mut witnessed = Vec::new();
        let mut trial = receipt_trial(|key| {
            witnessed.push((key, Instant::now()));
            KeyDownEffect::Inserted
        });
        trial.record = Some(host.fixture_record());
        host.acquire(&mut guard);
        assert_eq!(samples.get(), 1);
        let cutoff = host.runtime.deadline.unwrap();
        let started = Instant::now();
        assert!(started < cutoff);
        let admission = if at_cutoff {
            cutoff
        } else {
            cutoff - Duration::from_millis(1)
        };
        let locks = Cell::new(0);
        let lock_state = || {
            assert_eq!(samples.get(), 2, "positive frame check precedes the lock");
            if locks.replace(locks.get() + 1) == 0 {
                assert_eq!(Instant::now(), started);
                clock_step(admission - started);
            }
            assert_eq!(Instant::now(), admission);
            host.state.lock().unwrap()
        };
        let (header, control) = receipt_record(
            INITIAL_GENERATION,
            1,
            host.input(InputEvent::Down(RECEIPT_HELD)),
        );
        if with_sink {
            let result = host.runtime.receive_trial_turn(
                lock_state,
                host.token,
                (header, control),
                &mut guard,
                &mut trial,
                || None,
            );
            if at_cutoff {
                assert!(matches!(result, Ok(HostFrame::End(KeyTrialEnd::Expired))));
            } else {
                assert!(matches!(result, Ok(HostFrame::Next(None))));
            }
        } else {
            assert_eq!(
                host.runtime
                    .receive(lock_state, host.token, header, control, Some(&mut guard))
                    .unwrap(),
                None
            );
        }
        assert_eq!(locks.get(), if with_sink && !at_cutoff { 2 } else { 1 });
        assert_eq!(samples.get(), 2);
        assert_eq!(Instant::now(), admission);
        if with_sink && at_cutoff {
            assert!(
                witnessed.is_empty(),
                "key witness ran at the exclusive cutoff"
            );
            assert_eq!(
                host.runtime.status.borrow().last_ignored,
                Some(SessionError::Lease(LeaseError::Expired))
            );
            assert_eq!(host.runtime.status.borrow().lease_id, None);
            assert_eq!(host.runtime.deadline, None);
            host.finish(&[]);
        } else {
            assert_eq!(host.runtime.status.borrow().last_ignored, None);
            assert_eq!(host.runtime.status.borrow().lease_id, Some(1));
            assert_eq!(host.runtime.deadline, Some(cutoff));
            if with_sink {
                assert_eq!(witnessed, [(RECEIPT_KEY, admission)]);
                host.finish(&[RECEIPT_HELD]);
            } else {
                assert!(witnessed.is_empty());
                host.finish(&[]);
            }
        }
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn host_key_receipt_rejects_at_lock_admission_cutoff() {
        prove_key_receipt_lock_admission(true, true);
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn host_key_receipt_accepts_just_before_lock_admission_cutoff() {
        prove_key_receipt_lock_admission(false, true);
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn host_key_receive_without_sink_keeps_prelock_time() {
        prove_key_receipt_lock_admission(true, false);
    }

    #[tokio::test(start_paused = true)]
    async fn host_key_receipt_does_not_enable_input_on_a_video_only_session() {
        let mut host = ReceiptHost::new(CAP_VIDEO);
        assert_eq!(
            host.client.enter_focus(),
            Err(SessionError::CapabilityDenied)
        );
        let mut guard = HostInputGuard::new(|| panic!("no active or admissible lease to sample"));
        let mut trial = receipt_trial(|_| panic!("no CAP_INPUT negotiated"));
        let session = host.client.info().session;
        for (sequence, message) in (0..).zip([
            Control::Acquire {
                session,
                request_id: 1,
            },
            Control::Key {
                session,
                lease_id: 1,
                key: RECEIPT_KEY,
                pressed: true,
            },
        ]) {
            host.runtime
                .status
                .send_modify(|status| status.last_ignored = None);
            assert!(matches!(
                host.receive(
                    INITIAL_GENERATION,
                    sequence,
                    message,
                    Some(&mut guard),
                    &mut trial
                ),
                Ok(HostFrame::Next(None))
            ));
            assert_eq!(
                host.runtime.status.borrow().last_ignored,
                Some(SessionError::CapabilityDenied)
            );
            assert!(host.state.lock().unwrap().key_trial.is_none());
        }
        assert!(host.runtime.status.borrow().lease_id.is_none());
        assert!(host.runtime.deadline.is_none());
        host.finish(&[]);
    }

    // Drive encoded records through the same receipt turn as the control driver.
    // Only the source of ordinary turns, observed stop/close and release are doubles.
    fn key_trial_turns(
        host: &mut ReceiptHost,
        mut next: impl FnMut() -> (Header, Control),
        mut down: impl FnMut(&Mutex<HostState>, Key) -> KeyDownEffect,
        stopped: impl Fn() -> bool,
        closed: impl Fn() -> Option<ConnectionError>,
    ) -> (Result<KeyTrialEnd, SessionFailure>, KeyTrialReceipt) {
        let mut guard = HostInputGuard::new(|| true);
        let state = &host.state;
        let mut trial = make_trial(|key| down(state, key), stopped);
        trial.record = Some(host.fixture_record());
        let end = loop {
            match host.runtime.receive_trial_turn(
                || state.lock().unwrap(),
                host.token,
                next(),
                &mut guard,
                &mut trial,
                &closed,
            ) {
                Ok(HostFrame::Next(None)) => {}
                Ok(HostFrame::Next(Some(_))) => {
                    panic!("unexpected ACK after the lease was granted")
                }
                Ok(HostFrame::End(end)) => break Ok(end),
                Err(error) => break Err(error),
            }
        };
        (end, KeyTrialReceipt(trial.record.unwrap()))
    }

    fn retire_key_trial(host: &mut ReceiptHost) -> &mut HostState {
        host.fixture_record();
        host.runtime.clear_lease(); // data/link retirement have no resources in this fixture
        let state = host.state.get_mut().unwrap();
        state.disconnect_owner(host.token);
        assert_eq!(
            state.authority.info(host.token),
            Err(SessionError::InvalidToken)
        );
        assert_eq!(host.runtime.status.borrow().lease_id, None);
        assert_eq!(host.runtime.deadline, None);
        state
    }

    fn retire_fixture_owner(
        host: &mut ReceiptHost,
    ) -> (&mut HostState, &mut OnceLock<KeyReleaseAttestor>) {
        retire_key_trial(host);
        (host.state.get_mut().unwrap(), &mut host.fixture_attestor)
    }

    #[tokio::test(start_paused = true)]
    async fn host_owned_key_trial_drain_requires_the_exact_record_and_never_retries() {
        for effect in [
            KeyDownEffect::Inserted,
            KeyDownEffect::Uncertain,
            KeyDownEffect::NoEffect,
        ] {
            let mut host = ReceiptHost::new(CAP_INPUT);
            host.acquire_trial();
            let (receipt, request, _) = KeyTrialRun::for_owned_key(RECEIPT_KEY);
            let (wrong, _, _) = KeyTrialRun::for_owned_key(RECEIPT_KEY);
            host.state
                .get_mut()
                .unwrap()
                .bind_key_trial(host.token, &request.0)
                .unwrap();
            let down = host.input(InputEvent::Down(RECEIPT_HELD));
            let (header, control) = receipt_record(INITIAL_GENERATION, 1, down);
            let mut trial = make_trial(
                |key| {
                    assert_eq!(key, RECEIPT_KEY);
                    assert!(host.state.try_lock().is_ok());
                    effect
                },
                || false,
            );
            trial.record = Some(request.0);
            let mut guard = HostInputGuard::new(|| true);
            host.runtime
                .receive_trial_turn(
                    || host.state.lock().unwrap(),
                    host.token,
                    (header, control),
                    &mut guard,
                    &mut trial,
                    || None,
                )
                .unwrap();
            // Cancellation: no reported terminal, but the exact accounting is
            // readable and host retirement still owns any key liability.
            drop(trial);
            assert!(receipt.terminal().is_none());
            assert!(matches!(
                (effect, receipt.accounting()),
                (KeyDownEffect::Inserted, Some(KeyDownAccounting::Recorded))
                    | (KeyDownEffect::Uncertain, Some(KeyDownAccounting::Uncertain))
                    | (KeyDownEffect::NoEffect, Some(KeyDownAccounting::NoEffect))
            ));
            if effect == KeyDownEffect::Inserted {
                assert_eq!(
                    host.state
                        .get_mut()
                        .unwrap()
                        .attempt_key_release(&receipt, |_| -> KeyUpAttempt<()> {
                            panic!("cannot release with the admission still live")
                        })
                        .map(|_| ()),
                    Err(KeyCleanupError::NotRetired)
                );
            }
            let state = retire_key_trial(&mut host);
            let mut calls = 0;
            assert_eq!(
                state
                    .attempt_key_release(&wrong, |_| -> KeyUpAttempt<()> {
                        panic!("not the same scope")
                    })
                    .map(|_| ()),
                Err(if effect == KeyDownEffect::NoEffect {
                    KeyCleanupError::NotRetired
                } else {
                    KeyCleanupError::WrongTrial
                }),
            );
            let first = state
                .attempt_key_release(&receipt, |key| {
                    assert_eq!(key, RECEIPT_KEY);
                    calls += 1;
                    KeyUpAttempt::Uncertain("unconfirmed up")
                })
                .map(|outcome| matches!(outcome, KeyReleaseAttempt::NoEffectOwed));
            assert_eq!(
                first,
                match effect {
                    KeyDownEffect::Inserted => Err(KeyCleanupError::UpUncertain("unconfirmed up")),
                    KeyDownEffect::Uncertain => Err(KeyCleanupError::Unresolved),
                    KeyDownEffect::NoEffect => Ok(true),
                }
            );
            if effect != KeyDownEffect::NoEffect {
                assert_eq!(
                    state
                        .attempt_key_release(&receipt, |_| -> KeyUpAttempt<()> {
                            panic!("unconfirmed down/up is never retried")
                        })
                        .map(|_| ()),
                    Err(KeyCleanupError::Spent)
                );
                assert!(state.has_debt());
                assert_eq!(state.key_trial.as_ref().unwrap().key, RECEIPT_HELD);
            }
            assert_eq!(calls, usize::from(effect == KeyDownEffect::Inserted));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn host_owned_key_trial_stop_wakes_without_ordinary_repoll_and_keeps_close() {
        for closed in [false, true] {
            let (send, stop) = tokio::sync::oneshot::channel();
            let observed = Cell::new(false);
            let polls = Cell::new(0);
            let drive = poll_fn(|_| {
                assert_eq!(
                    polls.replace(polls.get() + 1),
                    0,
                    "ordinary work was repolled"
                );
                Poll::Pending
            });
            let trial = drive_until_key_trial_stop(async { stop.await.unwrap() }, drive, || {
                assert!(observed.get());
                closed.then_some(ConnectionError::TimedOut)
            });
            tokio::pin!(trial);
            let result = tokio::join!(&mut trial, async {
                while polls.get() == 0 {
                    tokio::task::yield_now().await;
                }
                observed.set(true);
                send.send(()).unwrap();
            },)
            .0;
            assert!(match result {
                Ok(KeyTrialEnd::LocalStop) => !closed,
                Err(SessionFailure::Connection(ConnectionError::TimedOut)) => closed,
                other => panic!("unexpected terminal: {other:?}"),
            });
            assert_eq!(polls.get(), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn host_one_key_trial_matching_up_release_and_interruption_share_retired_debt() {
        for (intent, fail_up) in [
            (KeyTrialEnd::MatchingUp, false),
            (KeyTrialEnd::OrderedRelease, false),
            (KeyTrialEnd::LocalStop, false),
            (KeyTrialEnd::MatchingUp, true),
        ] {
            let mut host = ReceiptHost::new(CAP_INPUT);
            host.acquire_trial();
            let open = host.open;
            let deadline = host.runtime.deadline;
            let token = host.token;
            let down = host.input(InputEvent::Down(RECEIPT_HELD));
            let up = host.input(InputEvent::Up(RECEIPT_HELD));
            let release = host.client.leave_focus().unwrap();
            let stopped = Cell::new(false);
            let polls = Cell::new(0);
            let trace = std::cell::RefCell::new(Vec::new());
            let result = key_trial_turns(
                &mut host,
                || {
                    let n = polls.replace(polls.get() + 1);
                    let frame = [
                        up,
                        down,
                        down,
                        if intent == KeyTrialEnd::OrderedRelease {
                            release
                        } else {
                            up
                        },
                    ][n];
                    receipt_record(INITIAL_GENERATION, u64::try_from(n).unwrap() + 1, frame)
                },
                |state, key| {
                    assert_eq!(key, RECEIPT_KEY);
                    assert!(
                        state.try_lock().is_ok(),
                        "effect ran under the listener mutex"
                    );
                    trace.borrow_mut().push("down");
                    stopped.set(intent == KeyTrialEnd::LocalStop);
                    KeyDownEffect::Inserted
                },
                || stopped.get(),
                || None,
            );
            assert!(matches!(
                result.1.accounting(),
                Some(KeyDownAccounting::Recorded)
            ));
            assert_eq!(
                result.0.unwrap(),
                intent,
                "ordered intent is not an inline up or local interruption"
            );
            assert_eq!(
                polls.get(),
                if intent == KeyTrialEnd::LocalStop {
                    2
                } else {
                    4
                }
            );
            if intent != KeyTrialEnd::OrderedRelease {
                assert_eq!(host.runtime.deadline, deadline);
            }
            assert_eq!(*trace.borrow(), ["down"]);
            let (state, attestor) = retire_fixture_owner(&mut host);
            trace.borrow_mut().push("retired");
            assert!(matches!(
                state.admit(&open.0, open.1, || panic!("unreleased key")),
                Err(SessionFailure::Rejected(Reject::Busy))
            ));
            let released = witness_release(state, attestor, |key| {
                assert_eq!(key, RECEIPT_HELD);
                trace.borrow_mut().push("up");
                if fail_up {
                    Err("unconfirmed up")
                } else {
                    Ok(())
                }
            });
            assert_eq!(*trace.borrow(), ["down", "retired", "up"]);
            state
                .release_cleanup(|_| -> Result<(), ()> {
                    panic!("core and independent debt must not duplicate the up")
                })
                .unwrap();
            let again = witness_release(state, attestor, |_| -> Result<(), ()> {
                panic!("never replay the up")
            });
            if fail_up {
                assert_eq!(
                    released,
                    Err(KeyCleanupError::UpUncertain("unconfirmed up"))
                );
                assert_eq!(again, Err(KeyCleanupError::Spent));
                assert!(matches!(
                    state.admit(&open.0, open.1, || panic!(
                        "failed up must fence readmission"
                    )),
                    Err(SessionFailure::Rejected(Reject::Busy))
                ));
            } else {
                assert_eq!(released, Ok(()));
                assert_eq!(again, Err(KeyCleanupError::Spent));
                assert_ne!(
                    state.admit(&open.0, open.1, || Ok([3; 16])).unwrap().token,
                    token
                );
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn host_one_key_trial_effect_completion_precedes_cutoff_or_recorded_close() {
        for (closed, stop) in [(false, false), (true, false), (true, true)] {
            let mut host = ReceiptHost::new(CAP_INPUT);
            host.acquire_trial();
            let cutoff = host.runtime.deadline.unwrap();
            let down = host.input(InputEvent::Down(RECEIPT_HELD));
            let polled = Cell::new(false);
            let called = Cell::new(false);
            let result = key_trial_turns(
                &mut host,
                || {
                    assert!(
                        !polled.replace(true),
                        "ordinary frame repolled after effect"
                    );
                    receipt_record(INITIAL_GENERATION, 1, down)
                },
                |state, key| {
                    assert_eq!(key, RECEIPT_KEY);
                    assert!(
                        state.try_lock().is_ok(),
                        "effect ran under the listener mutex"
                    );
                    assert!(!called.replace(true));
                    clock_step(cutoff - Instant::now());
                    KeyDownEffect::Inserted
                },
                || stop && called.get(),
                || (closed && called.get()).then_some(ConnectionError::LocallyClosed),
            );
            assert!(called.get());
            assert!(matches!(
                result.1.accounting(),
                Some(KeyDownAccounting::CompletionRejected(SessionError::Lease(
                    LeaseError::Expired
                )))
            ));
            assert_eq!(
                result.0.unwrap(),
                if closed {
                    KeyTrialEnd::ControlEnded
                } else {
                    KeyTrialEnd::Expired
                }
            );
            let (state, attestor) = retire_fixture_owner(&mut host);
            let mut ups = Vec::new();
            witness_release(state, attestor, |key| {
                ups.push(key);
                Ok::<_, ()>(())
            })
            .unwrap();
            assert_eq!(
                ups,
                [RECEIPT_HELD],
                "late completion retains the confirmed insertion"
            );
            state
                .release_cleanup(|_| -> Result<(), ()> { panic!("duplicate late release") })
                .unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn host_one_key_trial_refusal_uncertainty_and_rejected_commit_keep_distinct_custody() {
        let other = HeldInput::Button(MouseButton::Left);
        for effect in [
            KeyDownEffect::NoEffect,
            KeyDownEffect::Uncertain,
            KeyDownEffect::Inserted,
        ] {
            let mut host = ReceiptHost::new(CAP_INPUT);
            host.acquire_trial();
            let token = host.token;
            let open = host.open;
            let unrelated = host.input(InputEvent::Down(other));
            {
                let mut state = host.state.lock().unwrap();
                let (header, message) = receipt_record(INITIAL_GENERATION, 1, unrelated);
                let HostAction::Input(permit) =
                    state.authority.receive(token, &header, message, 0).unwrap()
                else {
                    panic!("real unrelated debt permit")
                };
                permit.record_injected().unwrap();
            }
            let down = host.input(InputEvent::Down(RECEIPT_HELD));
            let polls = Cell::new(0);
            let calls = Cell::new(0);
            let result = key_trial_turns(
                &mut host,
                || {
                    assert_eq!(
                        polls.replace(polls.get() + 1),
                        0,
                        "down retried after a terminal receipt"
                    );
                    receipt_record(INITIAL_GENERATION, 2, down)
                },
                |state, key| {
                    assert_eq!(key, RECEIPT_KEY);
                    calls.set(calls.get() + 1);
                    if effect == KeyDownEffect::Inserted {
                        let mut state = state
                            .try_lock()
                            .expect("effect ran under the listener mutex");
                        let GenerationChange::Advanced { cleanup, .. } =
                            state.authority.advance_generation(token).unwrap()
                        else {
                            panic!("test advances the actual arbiter")
                        };
                        assert_eq!(cleanup, [other]);
                        state.cleanup.extend(cleanup);
                    }
                    effect
                },
                || false,
                || None,
            );
            assert_eq!(result.0.unwrap(), KeyTrialEnd::DownNotRecorded);
            assert!(
                matches!(
                    (effect, result.1.accounting()),
                    (KeyDownEffect::NoEffect, Some(KeyDownAccounting::NoEffect))
                        | (KeyDownEffect::Uncertain, Some(KeyDownAccounting::Uncertain))
                        | (
                            KeyDownEffect::Inserted,
                            Some(KeyDownAccounting::CompletionRejected(SessionError::Wire(
                                WireError::WrongGeneration
                            )))
                        )
                ),
                "distinguish repeat-prohibited outcomes"
            );
            assert_eq!((polls.get(), calls.get()), (1, 1));
            let (state, attestor) = retire_fixture_owner(&mut host);
            let mut ups = Vec::new();
            assert_eq!(
                witness_release(state, attestor, |key| {
                    ups.push(key);
                    Ok::<_, ()>(())
                }),
                if effect == KeyDownEffect::Uncertain {
                    Err(KeyCleanupError::Unresolved)
                } else {
                    Ok(())
                }
            );
            assert_eq!(
                ups,
                if effect == KeyDownEffect::Inserted {
                    &[RECEIPT_HELD][..]
                } else {
                    &[][..]
                }
            );
            assert_eq!(
                state.cleanup,
                [other],
                "trial disposition cannot clear unrelated debt"
            );
            state
                .release_cleanup(|key| {
                    assert_eq!(key, other);
                    Ok::<_, ()>(())
                })
                .unwrap();
            let admit = state.admit(&open.0, open.1, || Ok([4; 16]));
            if effect == KeyDownEffect::Uncertain {
                assert!(matches!(admit, Err(SessionFailure::Rejected(Reject::Busy))));
            } else {
                assert!(admit.is_ok());
            }
        }
    }

    fn clock_step(delta: Duration) {
        let mut advance = std::pin::pin!(tokio::time::advance(delta));
        assert!(
            advance
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn host_one_key_trial_unwind_keeps_pending_custody_without_speculative_up() {
        let mut host = ReceiptHost::new(CAP_INPUT);
        host.acquire_trial();
        let open = host.open;
        let down = host.input(InputEvent::Down(RECEIPT_HELD));
        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            key_trial_turns(
                &mut host,
                || receipt_record(INITIAL_GENERATION, 1, down),
                |_, _| std::panic::panic_any("interrupted before effect receipt"),
                || false,
                || None,
            )
        }));
        let Err(payload) = unwind else {
            panic!("expected interruption before the effect receipt");
        };
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"interrupted before effect receipt")
        );
        assert!(
            !host.state.is_poisoned(),
            "double unwound with listener mutex held"
        );
        let (state, attestor) = retire_fixture_owner(&mut host);
        assert_eq!(
            witness_release(state, attestor, |_| -> Result<(), ()> {
                panic!("unknown insertion cannot authorize an up")
            }),
            Err(KeyCleanupError::Unresolved)
        );
        assert!(matches!(
            state.admit(&open.0, open.1, || panic!(
                "pending custody must fence replacement"
            )),
            Err(SessionFailure::Rejected(Reject::Busy))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn host_one_key_trial_detached_completion_rejects_colliding_owner_and_renewed_interval() {
        fn detach(host: &mut ReceiptHost, sequence: u64) -> KeyDownCompletion {
            let down = host.input(InputEvent::Down(RECEIPT_HELD));
            let (header, control) = receipt_record(INITIAL_GENERATION, sequence, down);
            let HostAction::Input(permit) = host
                .state
                .get_mut()
                .unwrap()
                .authority
                .receive(host.token, &header, control, 0)
                .unwrap()
            else {
                panic!("expected a real permit")
            };
            permit.detach_key_down(RECEIPT_KEY).unwrap()
        }
        let mut original = ReceiptHost::new(CAP_INPUT);
        let mut other = ReceiptHost::new(CAP_INPUT);
        original.acquire_trial();
        other.acquire_trial();
        assert_eq!(
            original.token, other.token,
            "force a collision of wire IDs and local counters"
        );
        let original_completion = detach(&mut original, 1);
        let other_completion = detach(&mut other, 1);
        let other_state = other.state.get_mut().unwrap();
        assert_eq!(
            other_state
                .authority
                .record_key_down(original_completion, 0),
            Err(SessionError::NoLease)
        );
        assert_eq!(
            other_state.authority.record_key_down(other_completion, 0),
            Ok(())
        );
        let cleanup = other_state.authority.disconnect(other.token).unwrap();
        assert_eq!(cleanup, [RECEIPT_HELD]);

        let completion = detach(&mut original, 2);
        let heartbeat = Control::Heartbeat {
            session: original.client.info().session,
            lease_id: 1,
        };
        let (header, control) = receipt_record(INITIAL_GENERATION, 3, heartbeat);
        let original_state = original.state.get_mut().unwrap();
        assert!(matches!(
            original_state
                .authority
                .receive(original.token, &header, control, 0),
            Ok(HostAction::None)
        ));
        assert_eq!(
            original_state.authority.record_key_down(completion, 0),
            Err(SessionError::NoLease),
            "successful heartbeat in the same tick still replaces the interval"
        );
        assert!(
            original_state
                .authority
                .disconnect(original.token)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn host_one_key_trial_refuses_stop_or_close_observed_at_last_effect_admission() {
        for closed in [false, true] {
            let mut host = ReceiptHost::new(CAP_INPUT);
            host.acquire_trial();
            let (header, control) = receipt_record(
                INITIAL_GENERATION,
                1,
                host.input(InputEvent::Down(RECEIPT_HELD)),
            );
            let latch = Cell::new(false);
            let mut trial = KeyReceiptTrial {
                key: RECEIPT_KEY,
                down: |_| -> KeyDownEffect {
                    panic!("late stop or recorded close must prevent the down")
                },
                stopped: || !closed && latch.get(),
                accounting: None,
                record: None,
            };
            let mut guard = HostInputGuard::new(|| true);
            let result = host.runtime.receive_trial_turn(
                || {
                    latch.set(true);
                    host.state.lock().unwrap()
                },
                host.token,
                (header, control),
                &mut guard,
                &mut trial,
                || (closed && latch.get()).then_some(ConnectionError::LocallyClosed),
            );
            assert!(
                matches!(result, Ok(HostFrame::End(end)) if end == if closed { KeyTrialEnd::ControlEnded } else { KeyTrialEnd::LocalStop })
            );
            assert!(host.state.lock().unwrap().key_trial.is_none());
            host.finish(&[]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn host_one_key_trial_records_once_before_returning_a_latched_stop() {
        let mut host = ReceiptHost::new(CAP_INPUT);
        host.acquire_trial();
        let down = host.input(InputEvent::Down(RECEIPT_HELD));
        let stopped = Cell::new(false);
        let result = key_trial_turns(
            &mut host,
            || {
                assert!(!stopped.get(), "stop must not repoll ordinary frames");
                receipt_record(INITIAL_GENERATION, 1, down)
            },
            |state, key| {
                let state = state
                    .try_lock()
                    .expect("effect must not hold the listener mutex");
                assert_eq!(key, RECEIPT_KEY);
                let custody = state.key_trial.as_ref().expect("pre-effect custody");
                assert!(custody.disposition == KeyDisposition::Pending);
                assert!(state.cleanup.is_empty());
                assert!(!stopped.replace(true));
                KeyDownEffect::Inserted
            },
            || stopped.get(),
            || None,
        );
        assert!(matches!(result.0, Ok(KeyTrialEnd::LocalStop)));
        assert!(matches!(
            result.1.accounting(),
            Some(KeyDownAccounting::Recorded)
        ));
        let state = host.state.get_mut().unwrap();
        let custody = state
            .key_trial
            .as_ref()
            .expect("confirmed custody precedes retirement");
        assert!(custody.disposition == KeyDisposition::Confirmed { recorded: true });
        assert!(!custody.retired);
        host.finish(&[RECEIPT_HELD]);
    }

    #[test]
    fn host_guarded_acquire_checks_fresh_and_denial_changes_no_lease_state() {
        for eligible in [true, false] {
            let mut fixture = GuardedHost::new();
            let samples = Cell::new(0);
            let mut guard = HostInputGuard::new(|| {
                samples.set(samples.get() + 1);
                eligible
            });
            if eligible {
                fixture.acquire(&mut guard);
            } else {
                assert!(
                    matches!(
                        fixture.receive(0, fixture.acquire, &mut guard),
                        Err(SessionFailure::HostInputIneligible)
                    ),
                    "ineligible acquire must not ACK"
                );
                assert!(fixture.runtime.status.borrow().lease_id.is_none());
                assert!(fixture.runtime.deadline.is_none());
                // The exact order slot and request remain untouched: the gate
                // stops before even core's pending-acquire mutation. The actual
                // consuming driver retires on this error; it never retries it.
                let mut state = fixture.state.lock().unwrap();
                assert!(matches!(
                    state.authority.receive(
                        fixture.token,
                        &test_control_header(INITIAL_GENERATION, 0, fixture.acquire),
                        fixture.acquire,
                        0
                    ),
                    Ok(HostAction::Acquire(_))
                ));
            }
            assert_eq!(samples.get(), 1);
        }
    }

    #[test]
    fn host_guarded_loss_prevents_input_permit_and_heartbeat_renewal() {
        for heartbeat in [false, true] {
            let mut fixture = GuardedHost::new();
            let eligible = Cell::new(true);
            let mut guard = HostInputGuard::new(|| eligible.get());
            let lease_id = fixture.acquire(&mut guard);
            let session = [3; 16];
            let control = if heartbeat {
                Control::Heartbeat { session, lease_id }
            } else {
                Control::Button {
                    session,
                    lease_id,
                    button: MouseButton::Left,
                    pressed: true,
                }
            };
            let deadline = fixture.runtime.deadline;
            eligible.set(false);
            assert!(matches!(
                fixture.receive(1, control, &mut guard),
                Err(SessionFailure::HostInputIneligible)
            ));
            assert_eq!(fixture.runtime.deadline, deadline);
            assert_eq!(fixture.runtime.status.borrow().heartbeats, 0);
            // Before core receive == before the permit branch or core heartbeat.
            let mut state = fixture.state.lock().unwrap();
            let next = state
                .authority
                .receive(
                    fixture.token,
                    &test_control_header(INITIAL_GENERATION, 1, control),
                    control,
                    0,
                )
                .unwrap();
            assert!(matches!(
                (heartbeat, next),
                (true, HostAction::None) | (false, HostAction::Input(_))
            ));
        }
    }

    #[test]
    fn host_guarded_acquire_checks_exact_scope_before_sampling() {
        for case in 0..4 {
            let mut fixture =
                GuardedHost::with_capabilities(if case == 2 { CAP_VIDEO } else { CAP_INPUT });
            let (mut generation, mut control) = (INITIAL_GENERATION, fixture.acquire);
            let expected = match case {
                0 => {
                    control = Control::Acquire {
                        session: [4; 16],
                        request_id: 1,
                    };
                    SessionError::WrongSession
                }
                1 => {
                    generation += 1;
                    SessionError::Wire(WireError::WrongGeneration)
                }
                2 => SessionError::CapabilityDenied,
                _ => {
                    // A different admission with the same wire scope is not this token.
                    replace_guarded_owner(&fixture.state, fixture.token, fixture.open);
                    SessionError::InvalidToken
                }
            };
            let samples = Cell::new(0);
            let mut guard = HostInputGuard::new(|| {
                samples.set(samples.get() + 1);
                false
            });
            let result = fixture.runtime.receive(
                || fixture.state.lock().unwrap(),
                fixture.token,
                test_control_header(generation, 0, control),
                control,
                Some(&mut guard),
            );
            assert_eq!(samples.get(), 0, "{expected:?} must not sample");
            if expected == SessionError::InvalidToken {
                assert!(matches!(
                    result,
                    Err(SessionFailure::Authority(SessionError::InvalidToken))
                ));
            } else {
                assert!(result.unwrap().is_none());
                assert_eq!(fixture.runtime.status.borrow().last_ignored, Some(expected));
            }
            assert!(fixture.runtime.deadline.is_none());
            assert!(fixture.runtime.status.borrow().lease_id.is_none());
            if case < 2 {
                // Scope/generation rejection does not consume the order slot.
                fixture.acquire(&mut HostInputGuard::new(|| true));
            }
        }
    }

    fn replace_guarded_owner(
        state: &Mutex<HostState>,
        token: SessionToken,
        open: Control,
    ) -> SessionToken {
        let mut state = state
            .try_lock()
            .expect("desktop observation holds no owner lock");
        let session = state.authority.info(token).unwrap().session;
        state.disconnect_owner(token);
        state
            .admit(
                &test_control_header(OPEN_GENERATION, HANDSHAKE_SEQUENCE, open),
                open,
                || Ok(session),
            )
            .unwrap()
            .token
    }

    #[test]
    fn host_guarded_acquire_revalidates_after_reentrant_owner_replacement() {
        let mut fixture = GuardedHost::new();
        let replacement = Cell::new(None);
        let mut guard = HostInputGuard::new(|| {
            replacement.set(Some(replace_guarded_owner(
                &fixture.state,
                fixture.token,
                fixture.open,
            )));
            true
        });
        assert!(matches!(
            fixture.runtime.receive(
                || fixture.state.lock().unwrap(),
                fixture.token,
                test_control_header(INITIAL_GENERATION, 0, fixture.acquire),
                fixture.acquire,
                Some(&mut guard),
            ),
            Err(SessionFailure::Authority(SessionError::InvalidToken))
        ));
        assert!(fixture.runtime.deadline.is_none());
        assert!(fixture.runtime.status.borrow().lease_id.is_none());
        let mut state = fixture.state.lock().unwrap();
        assert!(matches!(
            state.authority.receive(
                replacement.get().unwrap(),
                &test_control_header(INITIAL_GENERATION, 0, fixture.acquire),
                fixture.acquire,
                0
            ),
            Ok(HostAction::Acquire(_))
        ));
    }

    #[test]
    fn host_guarded_ignored_acquire_conserves_legacy_ordering() {
        let mut fixture = GuardedHost::new();
        let eligible = Cell::new(true);
        let samples = Cell::new(0);
        let mut guard = HostInputGuard::new(|| {
            samples.set(samples.get() + 1);
            eligible.get()
        });
        let session = [3; 16];
        let lease_id = fixture.acquire(&mut guard);
        let deadline = fixture.runtime.deadline;
        let busy = Control::Acquire {
            session,
            request_id: 2,
        };
        let next = Control::Acquire {
            session,
            request_id: 3,
        };
        eligible.set(false);
        for (sequence, message, expected) in [
            (0, next, SessionError::Wire(WireError::StaleSequence)),
            (1, busy, SessionError::InputBusy),
        ] {
            let result = fixture.receive(sequence, message, &mut guard);
            assert_eq!(samples.get(), 1, "{expected:?} must not sample");
            assert!(result.unwrap().is_none());
            assert_eq!(fixture.runtime.status.borrow().last_ignored, Some(expected));
            assert_eq!(fixture.runtime.deadline, deadline);
            assert_eq!(fixture.runtime.status.borrow().lease_id, Some(lease_id));
        }
        // The busy acquire consumed seq 1 and request 2. Release itself
        // must still work without a desktop check.
        let release = Control::Release { session, lease_id };
        assert!(fixture.receive(1, release, &mut guard).unwrap().is_none());
        assert_eq!(
            fixture.runtime.status.borrow().last_ignored,
            Some(SessionError::Wire(WireError::StaleSequence))
        );
        assert!(fixture.receive(2, release, &mut guard).unwrap().is_none());
        for (sequence, message, expected) in [
            (3, busy, SessionError::StaleRequest),
            (3, next, SessionError::Wire(WireError::StaleSequence)),
        ] {
            assert!(
                fixture
                    .receive(sequence, message, &mut guard)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(fixture.runtime.status.borrow().last_ignored, Some(expected));
            assert_eq!(samples.get(), 1);
            assert!(fixture.runtime.deadline.is_none());
        }
        eligible.set(true);
        assert!(matches!(
            fixture.receive(4, next, &mut guard),
            Ok(Some(Control::AcquireAck {
                request_id: 3,
                lease_id: 2,
                ..
            }))
        ));
        assert_eq!(samples.get(), 2);
    }

    fn guard_ack(
        fixture: &mut GuardedHost,
        guard: &mut HostInputGuard<impl FnMut() -> bool>,
    ) -> Control {
        fixture.receive(0, fixture.acquire, guard).unwrap().unwrap()
    }

    fn add_guarded_release_debt(fixture: &GuardedHost, ack: Control) -> HeldInput {
        let Control::AcquireAck {
            session, lease_id, ..
        } = ack
        else {
            panic!("expected ACK")
        };
        let owed = HeldInput::Button(MouseButton::Left);
        let press = Control::Button {
            session,
            lease_id,
            button: MouseButton::Left,
            pressed: true,
        };
        let mut state = fixture.state.lock().unwrap();
        let HostAction::Input(permit) = state
            .authority
            .receive(
                fixture.token,
                &test_control_header(INITIAL_GENERATION, 1, press),
                press,
                0,
            )
            .unwrap()
        else {
            panic!("expected permit")
        };
        assert_eq!(permit.event(), InputEvent::Down(owed));
        permit.record_injected().unwrap();
        owed
    }

    #[tokio::test(start_paused = true)]
    async fn host_guarded_pending_ack_cannot_finish_at_original_expiry() {
        let mut fixture = GuardedHost::new();
        let samples = Cell::new(0);
        let mut guard = HostInputGuard::new(|| {
            samples.set(samples.get() + 1);
            true
        });
        let ack = guard_ack(&mut fixture, &mut guard);
        let owed = add_guarded_release_debt(&fixture, ack);
        let deadline = fixture.runtime.deadline.unwrap();
        let polls = Cell::new(0);
        let dropped = Cell::new(false);
        let watchdogs = Cell::new(0);
        let state = &fixture.state;
        let token = fixture.token;
        let result = {
            let drop_witness = MarkDrop(&dropped);
            let mut send = std::pin::pin!(fixture.runtime.send_control(
                INITIAL_GENERATION,
                ack,
                Some(&mut guard),
                None::<TrialAckFence>,
                |_, bytes| {
                    let _keep = &drop_witness;
                    polls.set(polls.get() + 1);
                    if polls.get() == 1 {
                        Poll::Ready(Ok(1)) // Quinn already accepted this prefix; it is not rolled back.
                    } else if Instant::now() < deadline {
                        Poll::Pending
                    } else {
                        Poll::Ready(Ok(bytes.len()))
                    }
                },
                |runtime| {
                    watchdogs.set(watchdogs.get() + 1);
                    runtime.watchdog(state.lock().unwrap(), token)
                },
            ));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(send.as_mut().poll(&mut cx).is_pending());
            assert_eq!(polls.get(), 2);
            tokio::time::advance(HOST_INPUT_SAMPLE_INTERVAL).await;
            assert!(send.as_mut().poll(&mut cx).is_pending());
            assert_eq!(samples.get(), 2);
            assert_eq!(polls.get(), 3);
            tokio::time::advance(deadline - Instant::now()).await;
            assert_eq!(Instant::now(), deadline);
            send.as_mut().poll(&mut cx)
        };
        assert!(
            matches!(result, Poll::Ready(Err(SessionFailure::Timeout))),
            "guarded ACK at its original cutoff: {result:?}"
        );
        assert!(dropped.get());
        assert_eq!(polls.get(), 3, "do not offer the suffix after expiry");
        assert_eq!(
            watchdogs.get(),
            0,
            "guarded ACK must not continue under a cleared watchdog"
        );
        // The send drops before the normal exact-owner release custody step.
        fixture.runtime.clear_lease();
        let mut state = state.lock().unwrap();
        state.disconnect_owner(token);
        assert_eq!(state.cleanup, [owed]);
        assert_eq!(state.authority.info(token), Err(SessionError::InvalidToken));
        assert!(matches!(
            state.admit(
                &test_control_header(OPEN_GENERATION, HANDSHAKE_SEQUENCE, fixture.open),
                fixture.open,
                || panic!("cannot replace with unconfirmed release")
            ),
            Err(SessionFailure::Rejected(Reject::Busy))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn host_guarded_ack_checks_cutoff_inside_one_write_poll() {
        for (full, fail, pending_write) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            let mut fixture = GuardedHost::new();
            let mut guard = HostInputGuard::new(|| true);
            let ack = guard_ack(&mut fixture, &mut guard);
            let deadline = fixture.runtime.deadline.unwrap();
            let polls = Cell::new(0);
            let result = std::pin::pin!(fixture.runtime.send_control(
                INITIAL_GENERATION,
                ack,
                Some(&mut guard),
                None::<TrialAckFence>,
                |cx, bytes| {
                    polls.set(polls.get() + 1);
                    if polls.get() == 1 {
                        // Tokio's test clock advances before this future's first yield.
                        assert!(
                            std::pin::pin!(tokio::time::advance(deadline - Instant::now()))
                                .poll(cx)
                                .is_pending()
                        );
                    }
                    assert_eq!(Instant::now(), deadline);
                    if fail {
                        Poll::Ready(Err(quinn::WriteError::Stopped(7u32.into())))
                    } else if pending_write {
                        Poll::Pending
                    } else {
                        Poll::Ready(Ok(if full || polls.get() > 1 {
                            bytes.len()
                        } else {
                            1
                        }))
                    }
                },
                |_| panic!("do not run watchdog inside a guarded attempt")
            ))
            .poll(&mut Context::from_waker(Waker::noop()));
            if fail {
                assert!(
                    matches!(result, Poll::Ready(Err(SessionFailure::Write(quinn::WriteError::Stopped(code)))) if code.into_inner() == 7)
                );
            } else {
                assert!(
                    matches!(result, Poll::Ready(Err(SessionFailure::Timeout))),
                    "late success/pending: {result:?}"
                );
            }
            assert_eq!(polls.get(), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn host_guarded_ack_reservation_refusal_does_not_consume_sequence() {
        let mut fixture = GuardedHost::new();
        let mut guard = HostInputGuard::new(|| true);
        let ack = guard_ack(&mut fixture, &mut guard);
        let deadline = fixture.runtime.deadline.unwrap();
        tokio::time::advance(deadline - Instant::now()).await;
        let polls = Cell::new(0);
        let state = &fixture.state;
        let token = fixture.token;
        let result = fixture
            .runtime
            .send_control(
                INITIAL_GENERATION,
                ack,
                Some(&mut guard),
                None::<TrialAckFence>,
                |_, bytes| {
                    polls.set(polls.get() + 1);
                    Poll::Ready(Ok(bytes.len()))
                },
                |runtime| runtime.watchdog(state.lock().unwrap(), token),
            )
            .await;
        assert!(
            matches!(result, Err(SessionFailure::Timeout)),
            "expired reservation: {result:?}"
        );
        assert_eq!(polls.get(), 0);
        assert_eq!(fixture.runtime.sequence.reserve().unwrap(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn host_guarded_ack_and_legacy_send_preserve_expected_progress() {
        for guarded in [true, false] {
            let mut fixture = GuardedHost::new();
            let mut guard = HostInputGuard::new(|| true);
            let ack = guard_ack(&mut fixture, &mut guard);
            let deadline = fixture.runtime.deadline.unwrap();
            let state = &fixture.state;
            let token = fixture.token;
            let watchdogs = Cell::new(0);
            let mut observed = Vec::new();
            let first = Cell::new(true);
            let result = {
                let mut send = std::pin::pin!(fixture.runtime.send_control(
                    INITIAL_GENERATION,
                    ack,
                    guarded.then_some(&mut guard),
                    None::<TrialAckFence>,
                    |_, bytes| {
                        if first.replace(false) {
                            observed.push(bytes[0]);
                            Poll::Ready(Ok(1))
                        } else if Instant::now()
                            == deadline - Duration::from_millis(LEASE_TIMEOUT_MS)
                        {
                            Poll::Pending
                        } else {
                            observed.extend_from_slice(bytes);
                            Poll::Ready(Ok(bytes.len()))
                        }
                    },
                    |runtime| {
                        watchdogs.set(watchdogs.get() + 1);
                        runtime.watchdog(state.lock().unwrap(), token)
                    }
                ));
                let mut cx = Context::from_waker(Waker::noop());
                assert!(send.as_mut().poll(&mut cx).is_pending());
                let ready_at = if guarded {
                    deadline - Duration::from_millis(1)
                } else {
                    deadline
                };
                tokio::time::advance(ready_at - Instant::now()).await;
                send.as_mut().poll(&mut cx)
            };
            assert!(matches!(result, Poll::Ready(Ok(None))));
            assert_eq!(watchdogs.get(), usize::from(!guarded));
            assert_eq!(
                observed,
                EncodedControl::new(INITIAL_GENERATION, 1, ack)
                    .unwrap()
                    .as_slice()
            );
            assert_eq!(fixture.runtime.deadline, guarded.then_some(deadline));
            assert_eq!(fixture.runtime.sequence.reserve().unwrap(), 2);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn host_guarded_ack_wakes_a_silent_writer_and_keeps_reentrant_stop_attribution() {
        for veto in [false, true] {
            let mut fixture = GuardedHost::new();
            let (signal, stop) = tokio::sync::oneshot::channel();
            let mut signal = Some(signal);
            let state = &fixture.state;
            let token = fixture.token;
            let samples = Cell::new(0);
            let mut guard = HostInputGuard::new(|| {
                assert!(state.try_lock().is_ok());
                samples.set(samples.get() + 1);
                if veto && samples.get() == 2 {
                    signal.take().unwrap().send(()).unwrap();
                    false
                } else {
                    true
                }
            });
            let ack = fixture
                .runtime
                .receive(
                    || state.lock().unwrap(),
                    token,
                    test_control_header(INITIAL_GENERATION, 0, fixture.acquire),
                    fixture.acquire,
                    Some(&mut guard),
                )
                .unwrap()
                .unwrap();
            let cutoff = fixture.runtime.deadline.unwrap();
            let polls = Cell::new(0);
            let dropped = Cell::new(false);
            let witness = MarkDrop(&dropped);
            let poll_count = &polls;
            let until = drive_until_guarded_stop(
                async { stop.await.unwrap() },
                async {
                    fixture
                        .runtime
                        .send_control(
                            INITIAL_GENERATION,
                            ack,
                            Some(&mut guard),
                            None::<TrialAckFence>,
                            move |_, _| {
                                let _keep = &witness;
                                assert!(
                                    Instant::now() < cutoff,
                                    "silent writer was repolled at expiry"
                                );
                                poll_count.set(poll_count.get() + 1);
                                Poll::Pending // Never wakes the task: the real timers must do it.
                            },
                            |_| panic!("guarded ACK cannot enter the legacy watchdog path"),
                        )
                        .await
                        .map(|end| assert!(end.is_none()))
                },
                || Some(ConnectionError::TimedOut),
            );
            let result = timeout(IO_LIMIT, until)
                .await
                .expect("guarded ACK must wake without writer progress");
            assert!(dropped.get(), "writer drops before exact owner retirement");
            if veto {
                assert!(matches!(
                    result,
                    Err(SessionFailure::Connection(ConnectionError::TimedOut))
                ));
                assert_eq!(samples.get(), 2);
                assert_eq!(polls.get(), 1);
            } else {
                assert!(matches!(result, Err(SessionFailure::Timeout)));
                assert!(Instant::now() >= cutoff);
                assert!(samples.get() > 2);
                assert!(polls.get() > 1);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn host_guarded_ack_cannot_reserve_under_a_cleared_or_reacquired_lease() {
        let mut fixture = GuardedHost::new();
        let mut guard = HostInputGuard::new(|| true);
        let ack = guard_ack(&mut fixture, &mut guard);
        let deadline = fixture.runtime.deadline.unwrap();
        tokio::time::advance(deadline - Instant::now()).await;
        fixture
            .runtime
            .watchdog(fixture.state.lock().unwrap(), fixture.token)
            .unwrap();
        for reacquired in [false, true] {
            if reacquired {
                assert!(matches!(
                    fixture.receive(
                        1,
                        Control::Acquire {
                            session: [3; 16],
                            request_id: 2
                        },
                        &mut guard
                    ),
                    Ok(Some(Control::AcquireAck { lease_id: 2, .. }))
                ));
            }
            assert!(matches!(
                fixture
                    .runtime
                    .send_control(
                        INITIAL_GENERATION,
                        ack,
                        Some(&mut guard),
                        None::<TrialAckFence>,
                        |_, _| panic!("do not poll a stale ACK"),
                        |_| panic!("do not run watchdog")
                    )
                    .await,
                Err(SessionFailure::Authority(SessionError::NoLease))
            ));
        }
        assert_eq!(fixture.runtime.sequence.reserve().unwrap(), 1);
    }

    fn make_trial<D: FnMut(Key) -> KeyDownEffect, S: Fn() -> bool>(
        down: D,
        stopped: S,
    ) -> KeyReceiptTrial<D, S> {
        KeyReceiptTrial {
            key: RECEIPT_KEY,
            down,
            stopped,
            accounting: None,
            record: None,
        }
    }

    fn trial_receipt<D, S>(trial: KeyReceiptTrial<D, S>) -> KeyTrialReceipt {
        KeyTrialReceipt(trial.record.unwrap())
    }

    async fn send_recorded_trial_ack(
        runtime: &mut HostRuntime,
        ack: Control,
        guard: &mut HostInputGuard<impl FnMut() -> bool>,
        trial: &KeyReceiptTrial<impl FnMut(Key) -> KeyDownEffect, impl Fn() -> bool>,
        close: impl Fn() -> Option<ConnectionError>,
        poll_write: impl FnMut(&mut Context<'_>, &[u8]) -> Poll<Result<usize, quinn::WriteError>>,
    ) -> TrialTerminal {
        runtime
            .send_control(
                INITIAL_GENERATION,
                ack,
                Some(guard),
                Some(|cutoff| key_trial_end(&trial.stopped, &close, cutoff)),
                poll_write,
                |_| panic!("do not run watchdog inside the exact guarded send"),
            )
            .await
    }

    fn assert_trial_accounting_after_close(generation_loss: bool) {
        let mut host = ReceiptHost::new(CAP_INPUT);
        host.acquire_trial();
        let state = &host.state;
        let token = host.token;
        let cutoff = host.runtime.deadline.unwrap();
        let down = host.input(InputEvent::Down(RECEIPT_HELD));
        let calls = Cell::new(0);
        let mut guard = HostInputGuard::new(|| true);
        let mut trial = receipt_trial(|key| {
            assert_eq!(key, RECEIPT_KEY);
            assert_eq!(calls.replace(calls.get() + 1), 0);
            if generation_loss {
                let mut state = state.try_lock().expect("effect outside the host lock");
                let GenerationChange::Advanced { cleanup, .. } =
                    state.authority.advance_generation(token).unwrap()
                else {
                    panic!("real generation change")
                };
                assert!(cleanup.is_empty());
            } else {
                clock_step(cutoff - Instant::now());
                assert_eq!(Instant::now(), cutoff);
            }
            KeyDownEffect::Inserted
        });
        trial.record = Some(host.fixture_record());
        let result = host.runtime.receive_trial_turn(
            || state.lock().unwrap(),
            token,
            receipt_record(INITIAL_GENERATION, 1, down),
            &mut guard,
            &mut trial,
            || {
                (calls.get() != 0).then_some(if generation_loss {
                    ConnectionError::TimedOut
                } else {
                    ConnectionError::LocallyClosed
                })
            },
        );
        let receipt = trial_receipt(trial);
        let accounting = receipt.accounting();
        assert_eq!(calls.get(), 1);
        assert_eq!(host.runtime.deadline, Some(cutoff), "no lease renewal");
        assert_eq!(host.runtime.status.borrow().lease_id, Some(1));
        assert_eq!(
            witness_release(
                &mut state.lock().unwrap(),
                &mut host.fixture_attestor,
                |_| -> Result<(), ()> { panic!("up before retirement") }
            ),
            Err(KeyCleanupError::NotRetired)
        );
        let open = host.open;
        let (state, attestor) = retire_fixture_owner(&mut host);
        assert!(matches!(
            state.admit(&open.0, open.1, || panic!("confirmed effect still owed")),
            Err(SessionFailure::Rejected(Reject::Busy))
        ));
        let mut ups = Vec::new();
        assert_eq!(
            witness_release(state, attestor, |key| {
                ups.push(key);
                Ok::<_, ()>(())
            }),
            Ok(())
        );
        assert_eq!(ups, [RECEIPT_HELD]);
        assert_eq!(
            witness_release(state, attestor, |_| -> Result<(), ()> {
                panic!("no up replay")
            }),
            Err(KeyCleanupError::Spent)
        );
        assert!(state.cleanup.is_empty());
        assert_ne!(
            state.admit(&open.0, open.1, || Ok([4; 16])).unwrap().token,
            token
        );
        if generation_loss {
            assert!(matches!(
                result,
                Err(SessionFailure::Connection(ConnectionError::TimedOut))
            ));
            assert!(
                matches!(
                    accounting,
                    Some(KeyDownAccounting::CompletionRejected(SessionError::Wire(
                        WireError::WrongGeneration
                    )))
                ),
                "confirmed up must not hide wrong-generation completion"
            );
        } else {
            assert!(matches!(
                result,
                Ok(HostFrame::End(KeyTrialEnd::ControlEnded))
            ));
            assert!(
                matches!(
                    accounting,
                    Some(KeyDownAccounting::CompletionRejected(SessionError::Lease(
                        LeaseError::Expired
                    )))
                ),
                "confirmed up must not hide expiry at the original exclusive cutoff"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn host_trial_cutoff_accounting_survives_normal_close_and_confirmed_drain() {
        assert_trial_accounting_after_close(false);
    }

    #[tokio::test(start_paused = true)]
    async fn host_trial_generation_accounting_survives_typed_close_and_confirmed_drain() {
        assert_trial_accounting_after_close(true);
    }

    fn assert_trial_stop_accounting(effect: KeyDownEffect) {
        let mut host = ReceiptHost::new(CAP_INPUT);
        host.acquire_trial();
        let calls = Cell::new(0);
        let mut trial = make_trial(
            |key| {
                assert_eq!(key, RECEIPT_KEY);
                assert_eq!(calls.replace(calls.get() + 1), 0);
                effect
            },
            || calls.get() != 0,
        );
        trial.record = Some(host.fixture_record());
        let down = host.input(InputEvent::Down(RECEIPT_HELD));
        let result = host.runtime.receive_trial_turn(
            || host.state.lock().unwrap(),
            host.token,
            receipt_record(INITIAL_GENERATION, 1, down),
            &mut HostInputGuard::new(|| true),
            &mut trial,
            || None,
        );
        assert!(matches!(result, Ok(HostFrame::End(KeyTrialEnd::LocalStop))));
        let receipt = trial_receipt(trial);
        let accounting = receipt.accounting();
        assert_eq!(calls.get(), 1);
        let open = host.open;
        let (state, attestor) = retire_fixture_owner(&mut host);
        let cleanup = witness_release(state, attestor, |_| -> Result<(), ()> {
            panic!("no confirmed down")
        });
        let replacement = state.admit(&open.0, open.1, || Ok([4; 16]));
        if effect == KeyDownEffect::Uncertain {
            assert_eq!(cleanup, Err(KeyCleanupError::Unresolved));
            assert!(matches!(
                replacement,
                Err(SessionFailure::Rejected(Reject::Busy))
            ));
            assert!(matches!(accounting, Some(KeyDownAccounting::Uncertain)));
        } else {
            assert_eq!(cleanup, Ok(()));
            assert!(replacement.is_ok());
            assert!(matches!(accounting, Some(KeyDownAccounting::NoEffect)));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn host_trial_stop_does_not_hide_uncertain_down() {
        assert_trial_stop_accounting(KeyDownEffect::Uncertain);
    }

    #[tokio::test(start_paused = true)]
    async fn host_trial_stop_does_not_hide_known_refusal() {
        assert_trial_stop_accounting(KeyDownEffect::NoEffect);
    }

    fn grant_trial_ack(
        host: &mut ReceiptHost,
        guard: &mut HostInputGuard<impl FnMut() -> bool>,
        trial: &mut KeyReceiptTrial<impl FnMut(Key) -> KeyDownEffect, impl Fn() -> bool>,
    ) -> Control {
        let acquire = host.client.enter_focus().unwrap();
        let frame = receipt_record(INITIAL_GENERATION, 0, acquire);
        let HostFrame::Next(Some(ack @ Control::AcquireAck { lease_id, .. })) = host
            .runtime
            .receive_trial_turn(
                || host.state.lock().unwrap(),
                host.token,
                frame,
                guard,
                trial,
                || None,
            )
            .unwrap()
        else {
            panic!("real guarded grant")
        };
        assert_eq!(host.runtime.status.borrow().lease_id, Some(lease_id));
        ack
    }

    fn with_latched_stop(
        stopped: &Cell<bool>,
    ) -> KeyReceiptTrial<impl FnMut(Key) -> KeyDownEffect, impl Fn() -> bool> {
        make_trial(
            |_| panic!("no native effect in the ACK path"),
            || stopped.get(),
        )
    }

    async fn assert_trial_ack_denied_before_reservation(stop_at_grant: bool) {
        let mut host = ReceiptHost::new(CAP_INPUT);
        let stopped = Cell::new(false);
        let samples = Cell::new(0);
        let mut trial = with_latched_stop(&stopped);
        let mut guard = HostInputGuard::new(|| {
            let n = samples.replace(samples.get() + 1);
            if n == usize::from(!stop_at_grant) {
                stopped.set(true);
            }
            true
        });
        let ack = grant_trial_ack(&mut host, &mut guard, &mut trial);
        if !stop_at_grant {
            clock_step(HOST_INPUT_SAMPLE_INTERVAL);
        }
        let writes = Cell::new(0);
        let result = send_recorded_trial_ack(
            &mut host.runtime,
            ack,
            &mut guard,
            &trial,
            || None,
            |_, bytes| {
                writes.set(writes.get() + 1);
                Poll::Ready(Ok(bytes.len()))
            },
        )
        .await;
        assert!(stopped.get());
        assert_eq!(
            (writes.get(), host.runtime.sequence.reserve().unwrap()),
            (0, 1)
        );
        assert!(matches!(result, Ok(Some(KeyTrialEnd::LocalStop))));
        assert_eq!(samples.get(), if stop_at_grant { 1 } else { 2 });
        assert!(!retire_key_trial(&mut host).has_debt());
    }

    #[tokio::test(start_paused = true)]
    async fn host_trial_ack_fences_stop_latched_during_positive_grant_check() {
        assert_trial_ack_denied_before_reservation(true).await;
    }

    #[tokio::test(start_paused = true)]
    async fn host_trial_ack_fences_stop_latched_during_positive_ack_sample() {
        assert_trial_ack_denied_before_reservation(false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn host_trial_ack_pending_writer_is_not_repolled_after_stop() {
        let mut host = ReceiptHost::new(CAP_INPUT);
        let stopped = Cell::new(false);
        let mut trial = with_latched_stop(&stopped);
        let mut guard = HostInputGuard::new(|| true);
        let ack = grant_trial_ack(&mut host, &mut guard, &mut trial);
        let polls = Cell::new(0);
        let dropped = Cell::new(false);
        let result = {
            let witness = MarkDrop(&dropped);
            let poll_count = &polls;
            let writer_ready = &stopped;
            let mut work = std::pin::pin!(send_recorded_trial_ack(
                &mut host.runtime,
                ack,
                &mut guard,
                &trial,
                || None,
                move |_, bytes| {
                    let _keep = &witness;
                    poll_count.set(poll_count.get() + 1);
                    if writer_ready.get() {
                        Poll::Ready(Ok(bytes.len()))
                    } else {
                        Poll::Pending
                    }
                }
            ));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(work.as_mut().poll(&mut cx).is_pending());
            assert_eq!(polls.get(), 1);
            stopped.set(true);
            work.as_mut().poll(&mut cx)
        };
        assert_eq!(
            polls.get(),
            1,
            "external repoll must not poll the now-ready writer"
        );
        assert!(dropped.get());
        assert!(matches!(
            result,
            Poll::Ready(Ok(Some(KeyTrialEnd::LocalStop)))
        ));
        assert!(!retire_key_trial(&mut host).has_debt());
    }

    async fn assert_trial_ack_stopped_inside_write(full: bool) {
        let mut host = ReceiptHost::new(CAP_INPUT);
        let stopped = Cell::new(false);
        let mut trial = with_latched_stop(&stopped);
        let mut guard = HostInputGuard::new(|| true);
        let ack = grant_trial_ack(&mut host, &mut guard, &mut trial);
        let expected = EncodedControl::new(INITIAL_GENERATION, 1, ack).unwrap();
        let mut accepted = Vec::new();
        let mut polls = 0;
        let result = send_recorded_trial_ack(
            &mut host.runtime,
            ack,
            &mut guard,
            &trial,
            || None,
            |_, bytes| {
                polls += 1;
                let count = if full || stopped.replace(true) {
                    bytes.len()
                } else {
                    1
                };
                stopped.set(true);
                accepted.extend_from_slice(&bytes[..count]);
                Poll::Ready(Ok(count))
            },
        )
        .await;
        assert_eq!(
            polls, 1,
            "do not offer the suffix within the same scheduler poll"
        );
        assert_eq!(
            accepted,
            if full {
                expected.as_slice()
            } else {
                &expected.as_slice()[..1]
            }
        );
        assert!(
            matches!(result, Ok(Some(KeyTrialEnd::LocalStop))),
            "accepted bytes do not imply successful ACK completion"
        );
        assert!(!retire_key_trial(&mut host).has_debt());
    }

    #[tokio::test(start_paused = true)]
    async fn host_trial_ack_short_prefix_does_not_offer_suffix_after_stop() {
        assert_trial_ack_stopped_inside_write(false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn host_trial_ack_final_write_does_not_mask_stop() {
        assert_trial_ack_stopped_inside_write(true).await;
    }

    #[tokio::test(start_paused = true)]
    async fn host_trial_ack_recorded_close_outranks_stop_veto_and_expiry() {
        let mut host = ReceiptHost::new(CAP_INPUT);
        let stopped = Cell::new(false);
        let cutoff = host.runtime.clock + Duration::from_millis(LEASE_TIMEOUT_MS);
        let mut trial = with_latched_stop(&stopped);
        let mut guard = HostInputGuard::new(|| {
            if Instant::now() < cutoff - Duration::from_millis(1) {
                true
            } else {
                stopped.set(true);
                clock_step(cutoff - Instant::now());
                false
            }
        });
        let ack = grant_trial_ack(&mut host, &mut guard, &mut trial);
        clock_step(cutoff - Instant::now() - Duration::from_millis(1));
        let result = send_recorded_trial_ack(
            &mut host.runtime,
            ack,
            &mut guard,
            &trial,
            || stopped.get().then_some(ConnectionError::TimedOut),
            |_, _| panic!("recorded close cannot write"),
        )
        .await;
        assert_eq!(host.runtime.sequence.reserve().unwrap(), 1);
        assert_eq!(Instant::now(), cutoff);
        assert!(matches!(
            result,
            Err(SessionFailure::Connection(ConnectionError::TimedOut))
        ));
        assert!(!retire_key_trial(&mut host).has_debt());
    }

    #[tokio::test(start_paused = true)]
    async fn host_trial_ack_pending_expiry_is_typed_and_does_not_repoll_writer() {
        let mut host = ReceiptHost::new(CAP_INPUT);
        let mut trial = receipt_trial(|_| panic!("no effect"));
        let mut guard = HostInputGuard::new(|| true);
        let ack = grant_trial_ack(&mut host, &mut guard, &mut trial);
        let cutoff = host.runtime.deadline.unwrap();
        let mut polls = 0;
        let result = {
            let mut work = std::pin::pin!(send_recorded_trial_ack(
                &mut host.runtime,
                ack,
                &mut guard,
                &trial,
                || None,
                |_, bytes| {
                    polls += 1;
                    if Instant::now() < cutoff {
                        Poll::Pending
                    } else {
                        Poll::Ready(Ok(bytes.len()))
                    }
                },
            ));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(work.as_mut().poll(&mut cx).is_pending());
            clock_step(cutoff - Instant::now());
            work.as_mut().poll(&mut cx)
        };
        assert_eq!(polls, 1);
        assert!(matches!(
            result,
            Poll::Ready(Ok(Some(KeyTrialEnd::Expired)))
        ));
        assert_eq!(host.runtime.deadline, Some(cutoff));
        assert!(!retire_key_trial(&mut host).has_debt());
    }

    #[tokio::test(start_paused = true)]
    async fn host_trial_ack_preserves_already_observed_typed_write_error() {
        let mut host = ReceiptHost::new(CAP_INPUT);
        let stopped = Cell::new(false);
        let mut trial = with_latched_stop(&stopped);
        let mut guard = HostInputGuard::new(|| true);
        let ack = grant_trial_ack(&mut host, &mut guard, &mut trial);
        let mut polls = 0;
        let result = send_recorded_trial_ack(
            &mut host.runtime,
            ack,
            &mut guard,
            &trial,
            || stopped.get().then_some(ConnectionError::TimedOut),
            |_, _| {
                polls += 1;
                stopped.set(true);
                Poll::Ready(Err(quinn::WriteError::Stopped(7u32.into())))
            },
        )
        .await;
        assert_eq!(polls, 1);
        assert!(
            matches!(result, Err(SessionFailure::Write(quinn::WriteError::Stopped(code))) if code.into_inner() == 7)
        );
        assert!(!retire_key_trial(&mut host).has_debt());
    }

    #[tokio::test(start_paused = true)]
    async fn host_trial_ack_without_stop_sends_one_complete_frame() {
        let mut host = ReceiptHost::new(CAP_INPUT);
        let mut trial = receipt_trial(|_| panic!("no effect"));
        let mut guard = HostInputGuard::new(|| true);
        let ack = grant_trial_ack(&mut host, &mut guard, &mut trial);
        let cutoff = host.runtime.deadline;
        let expected = EncodedControl::new(INITIAL_GENERATION, 1, ack).unwrap();
        let mut accepted = Vec::new();
        let mut polls = 0;
        let result = send_recorded_trial_ack(
            &mut host.runtime,
            ack,
            &mut guard,
            &trial,
            || None,
            |_, bytes| {
                polls += 1;
                let count = if polls == 1 { 1 } else { bytes.len() };
                accepted.extend_from_slice(&bytes[..count]);
                Poll::Ready(Ok(count))
            },
        )
        .await;
        assert!(matches!(result, Ok(None)));
        assert_eq!(polls, 2);
        assert_eq!(accepted, expected.as_slice());
        assert_eq!(host.runtime.sequence.reserve().unwrap(), 2);
        assert_eq!(host.runtime.deadline, cutoff);
        assert!(!retire_key_trial(&mut host).has_debt());
    }

    async fn guarded_pending_control_retirement(phase: &str) {
        let mut fixture = GuardedHost::new();
        let eligible = Cell::new(true);
        let samples = Cell::new(0);
        let mut guard = HostInputGuard::new(|| {
            assert!(fixture.state.try_lock().is_ok());
            samples.set(samples.get() + 1);
            eligible.get()
        });
        let mut polls = 0;
        let dropped = Cell::new(false);
        let issue = Cell::new(false);
        let state = &fixture.state;
        let token = fixture.token;
        let acquire = fixture.acquire;
        let runtime = &mut fixture.runtime;
        {
            let (lease_id, work) = {
                let ack = runtime
                    .receive(
                        || state.lock().unwrap(),
                        token,
                        test_control_header(INITIAL_GENERATION, 0, acquire),
                        acquire,
                        Some(&mut guard),
                    )
                    .unwrap()
                    .unwrap();
                let Control::AcquireAck { lease_id, .. } = ack else {
                    panic!("lease expected")
                };
                let work = async {
                    let _drop = MarkDrop(&dropped);
                    poll_fn(|_| {
                        polls += 1;
                        assert!(!issue.get(), "{phase} was repolled after eligibility loss");
                        Poll::<Result<(), SessionFailure>>::Pending
                    })
                    .await
                };
                (lease_id, work)
            };
            let owed = HeldInput::Button(MouseButton::Left);
            let press = Control::Button {
                session: [3; 16],
                lease_id,
                button: MouseButton::Left,
                pressed: true,
            };
            {
                let mut locked = state.lock().unwrap();
                let HostAction::Input(permit) = locked
                    .authority
                    .receive(
                        token,
                        &test_control_header(INITIAL_GENERATION, 1, press),
                        press,
                        0,
                    )
                    .unwrap()
                else {
                    panic!("synthetic release debt requires a valid permit")
                };
                assert_eq!(permit.event(), InputEvent::Down(owed));
                permit.record_injected().unwrap();
            }
            let mut driver = std::pin::pin!(drive_until_guarded_stop(
                pending(),
                guarded_control_turn(Some(&mut guard), true, work),
                || panic!("desktop veto must not sample local-stop close reason"),
            ));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(driver.as_mut().poll(&mut cx).is_pending());
            tokio::time::advance(HOST_INPUT_SAMPLE_INTERVAL).await;
            assert!(driver.as_mut().poll(&mut cx).is_pending());
            assert_eq!(
                samples.get(),
                2,
                "positive timer sample must keep pending {phase}"
            );
            eligible.set(false);
            issue.set(true);
            tokio::time::advance(HOST_INPUT_SAMPLE_INTERVAL).await;
            assert!(matches!(
                driver.as_mut().poll(&mut cx),
                Poll::Ready(Err(SessionFailure::HostInputIneligible))
            ));
            assert!(dropped.get());
            assert_eq!(samples.get(), 3);
        }
        assert_eq!(polls, 2);
        runtime.clear_lease();
        let mut state = state.lock().unwrap();
        state.disconnect_owner(token);
        eligible.set(true);
        assert_eq!(state.cleanup, [HeldInput::Button(MouseButton::Left)]);
        assert!(matches!(
            state.authority.info(token),
            Err(SessionError::InvalidToken)
        ));
        assert!(matches!(
            state.admit(
                &test_control_header(OPEN_GENERATION, HANDSHAKE_SEQUENCE, fixture.open),
                fixture.open,
                || panic!("cannot admit with release debt")
            ),
            Err(SessionFailure::Rejected(Reject::Busy))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn host_guarded_pending_control_read_retires_without_repoll_and_preserves_debt() {
        guarded_pending_control_retirement("control read").await;
    }

    #[tokio::test(start_paused = true)]
    async fn host_guarded_pending_ack_write_retires_without_repoll_and_preserves_debt() {
        guarded_pending_control_retirement("ACK write").await;
    }

    #[tokio::test(start_paused = true)]
    async fn host_guarded_timer_wakes_silent_control_without_peer_progress() {
        let begin = Instant::now();
        let polls = Cell::new(0);
        let mut guard = HostInputGuard::new(|| {
            assert!(Instant::now() >= begin + HOST_INPUT_SAMPLE_INTERVAL);
            false
        });
        guard.next_sample = begin + HOST_INPUT_SAMPLE_INTERVAL;
        let result = timeout(
            HOST_INPUT_SAMPLE_INTERVAL * 3,
            guarded_control_turn(
                Some(&mut guard),
                true,
                poll_fn(|_| {
                    polls.set(polls.get() + 1);
                    Poll::<Result<(), SessionFailure>>::Pending
                }),
            ),
        )
        .await
        .expect("guard must wake even when ordinary control never wakes");
        assert!(matches!(result, Err(SessionFailure::HostInputIneligible)));
        assert_eq!(polls.get(), 1);
    }

    #[test]
    fn host_guarded_keeps_portable_driver_futures_send() {
        fn require_send(_: impl Send) {}
        let _standard = |host: HostConnection<'_>| require_send(host.run());
        let _local_stop =
            |host: HostConnection<'_>| require_send(host.run_until_local_stop(pending()));
        let _view = |host: HostConnection<'_>| require_send(host.run_view(pending(), || {}));
    }

    #[tokio::test(start_paused = true)]
    async fn host_guarded_idle_lock_route_never_samples() {
        let (signal, stop) = tokio::sync::oneshot::channel();
        let mut guard = HostInputGuard::new(|| panic!("unleased session must not sample desktop"));
        let polls = Cell::new(0);
        let drive = guarded_control_turn(
            Some(&mut guard),
            false,
            poll_fn(|_| {
                polls.set(polls.get() + 1);
                Poll::Pending
            }),
        );
        let mut run = std::pin::pin!(drive_until_guarded_stop(
            async { stop.await.unwrap() },
            drive,
            || None
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(run.as_mut().poll(&mut cx).is_pending());
        tokio::time::advance(HOST_INPUT_SAMPLE_INTERVAL * 2).await;
        assert!(run.as_mut().poll(&mut cx).is_pending());
        signal.send(()).unwrap();
        assert!(matches!(
            run.as_mut().poll(&mut cx),
            Poll::Ready(Ok(HostRunOutcome::LocalStop))
        ));
        assert_eq!(polls.get(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn host_guarded_reentrant_stop_keeps_exact_close_mapping() {
        let (signal, stop) = tokio::sync::oneshot::channel();
        let mut signal = Some(signal);
        let mut guard = HostInputGuard::new(|| {
            signal.take().unwrap().send(()).unwrap();
            false
        });
        let drive = guarded_control_turn(Some(&mut guard), true, async {
            panic!("ordinary control must not run after observed loss")
        });
        let result = drive_until_guarded_stop(async { stop.await.unwrap() }, drive, || {
            Some(ConnectionError::TimedOut)
        })
        .await;
        assert!(matches!(
            result,
            Err(SessionFailure::Connection(ConnectionError::TimedOut))
        ));
    }

    #[test]
    fn host_cleanup_empty_pass_never_calls_release() {
        let mut state = HostState::new(HostSession::new([1; 16], [2; 16], CAP_VIDEO).unwrap());
        assert_eq!(
            state.release_cleanup(|_| -> Result<(), ()> { panic!("no release is owed") }),
            Ok(())
        );
    }

    #[test]
    fn host_cleanup_retries_only_failed_releases_and_blocks_replacement_until_clear() {
        let first = HeldInput::Key(union_core::lease::Key {
            scan: 1,
            extended: false,
        });
        let confirmed = HeldInput::Button(MouseButton::Left);
        let last = HeldInput::Button(MouseButton::Right);
        let capabilities = CAP_INPUT | CAP_VIDEO;
        let mut state = HostState::new(HostSession::new([1; 16], [2; 16], capabilities).unwrap());
        state.cleanup = vec![first, confirmed, last];
        let mut attempted = Vec::new();
        assert_eq!(
            state.release_cleanup(|input| {
                attempted.push(input);
                if input == first {
                    Err("first failure")
                } else if input == last {
                    Err("later failure")
                } else {
                    Ok(())
                }
            }),
            Err("first failure")
        );
        assert_eq!(attempted, [first, confirmed, last]);

        let open = Control::Open {
            instance: [2; 16],
            capabilities,
            version: union_core::PROTOCOL_VERSION,
        };
        let header = test_control_header(OPEN_GENERATION, HANDSHAKE_SEQUENCE, open);
        assert!(matches!(
            state.admit(&header, open, || panic!(
                "cleanup denies session allocation"
            )),
            Err(SessionFailure::Rejected(Reject::Busy))
        ));
        assert_eq!(state.cleanup, [first, last]);

        attempted.clear();
        assert_eq!(
            state.release_cleanup(|input| {
                attempted.push(input);
                Ok::<_, ()>(())
            }),
            Ok(())
        );
        assert_eq!(attempted, [first, last]);
        assert!(state.cleanup.is_empty());

        let admission = state.admit(&header, open, || Ok([3; 16])).unwrap();
        assert_eq!(
            state.authority.info(admission.token).unwrap().session,
            [3; 16]
        );
    }

    fn opened_client_core(capabilities: u32) -> ClientSession {
        let host_id = [1; 16];
        let welcome = Control::Welcome {
            instance: host_id,
            session: [3; 16],
            capabilities,
            version: union_core::PROTOCOL_VERSION,
        };
        ClientOpening::new([2; 16], host_id, capabilities)
            .unwrap()
            .accept(
                &test_control_header(INITIAL_GENERATION, HANDSHAKE_SEQUENCE, welcome),
                welcome,
            )
            .unwrap()
    }

    // In-process fixture only: real Core, framed cursor/codec, trial operations
    // and interrupted-owner Drop. No authenticated peer or native effect.
    mod shift_deadline {
        use super::*;
        use std::cell::RefCell;

        struct Read<'a> {
            bytes: &'a Cell<&'a [u8]>,
            at: &'a Cell<Instant>,
            calls: &'a Cell<usize>,
            action: &'a Cell<Option<ReadAction>>,
        }
        #[derive(Clone, Copy)]
        enum ReadAction {
            Advance(Instant),
            Fail(Instant),
        }
        impl TrialRead for Read<'_> {
            fn poll_trial_read(
                &mut self,
                _: &mut Context<'_>,
                out: &mut [u8],
            ) -> Poll<Result<usize, quinn::ReadError>> {
                self.calls.set(self.calls.get() + 1);
                match self.action.take() {
                    Some(ReadAction::Advance(at)) => self.at.set(at),
                    Some(ReadAction::Fail(at)) => {
                        self.at.set(at);
                        return Poll::Ready(Err(quinn::ReadError::Reset(19u32.into())));
                    }
                    None => {}
                }
                let mut bytes = self.bytes.get();
                let result = chunk(&mut bytes, out);
                self.bytes.set(bytes);
                result
            }
        }
        struct Write<'a> {
            at: &'a Cell<Instant>,
            entered: &'a Cell<usize>,
            offered: &'a RefCell<Vec<u8>>,
            action: &'a Cell<WriteAction>,
        }
        #[derive(Clone, Copy)]
        enum WriteAction {
            Complete,
            PrefixThen(Instant),
            CompleteAt(Instant),
            FailAt(Instant),
            Pending,
        }
        impl TrialWrite for Write<'_> {
            fn poll_trial_write(
                &mut self,
                _: &mut Context<'_>,
                bytes: &[u8],
            ) -> Poll<Result<usize, quinn::WriteError>> {
                self.entered.set(self.entered.get() + 1);
                match self.action.get() {
                    WriteAction::PrefixThen(at) => {
                        self.action.set(WriteAction::Complete);
                        self.offered.borrow_mut().extend_from_slice(&bytes[..1]);
                        self.at.set(at);
                        Poll::Ready(Ok(1))
                    }
                    WriteAction::FailAt(at) => {
                        self.at.set(at);
                        Poll::Ready(Err(quinn::WriteError::Stopped(23u32.into())))
                    }
                    WriteAction::Pending => Poll::Pending,
                    action => {
                        if let WriteAction::CompleteAt(at) = action {
                            self.at.set(at);
                        }
                        self.offered.borrow_mut().extend_from_slice(bytes);
                        Poll::Ready(Ok(bytes.len()))
                    }
                }
            }
        }
        struct Script<'a> {
            at: Cell<Instant>,
            reads: Cell<usize>,
            writes: Cell<usize>,
            bytes: Cell<&'a [u8]>,
            accepted: RefCell<Vec<u8>>,
            read: Cell<Option<ReadAction>>,
            write: Cell<WriteAction>,
            retired: Cell<usize>,
            generation: Cell<Option<u64>>,
        }
        impl<'a> Script<'a> {
            fn new(at: Instant, bytes: &'a [u8]) -> Self {
                Self {
                    at: Cell::new(at),
                    reads: Cell::new(0),
                    writes: Cell::new(0),
                    bytes: Cell::new(bytes),
                    accepted: RefCell::new(Vec::new()),
                    read: Cell::new(None),
                    write: Cell::new(WriteAction::Complete),
                    retired: Cell::new(0),
                    generation: Cell::new(None),
                }
            }
            fn streams(&'a self) -> Option<ClientControl<Write<'a>, Read<'a>>> {
                Some(ClientControl {
                    send: Write {
                        at: &self.at,
                        entered: &self.writes,
                        offered: &self.accepted,
                        action: &self.write,
                    },
                    receive: Read {
                        bytes: &self.bytes,
                        at: &self.at,
                        calls: &self.reads,
                        action: &self.read,
                    },
                    read: ControlRead::new(ControlIdle::Standard),
                })
            }
            fn interrupt(&self, streams: &mut Option<ClientControl<Write<'_>, Read<'_>>>) {
                assert!(streams.take().is_some(), "owner retired twice");
                self.retired.set(self.retired.get() + 1);
            }
        }
        fn ack(request_id: u64) -> EncodedControl {
            EncodedControl::new(
                INITIAL_GENERATION,
                1,
                Control::AcquireAck {
                    session: [3; 16],
                    request_id,
                    lease_id: 7,
                },
            )
            .unwrap()
        }
        const STEP: Duration = Duration::from_millis(10);

        #[tokio::test(start_paused = true)]
        async fn paired_client_acquire_receipt_tracks_only_guarded_completion() {
            use ShiftTapClientAcquire::*;
            let matched = ack(1);
            let wrong = ack(2);
            let start = Instant::now();
            let stop = start + STEP;
            let mut missed = Vec::new();
            for (case, write, bytes, late_read, wanted) in [
                (
                    "full/no ACK",
                    WriteAction::Complete,
                    &[][..],
                    false,
                    WriteComplete,
                ),
                (
                    "pending write",
                    WriteAction::Pending,
                    &[][..],
                    false,
                    NotObserved,
                ),
                (
                    "partial write",
                    WriteAction::PrefixThen(stop),
                    &[][..],
                    false,
                    NotObserved,
                ),
                (
                    "late full write",
                    WriteAction::CompleteAt(stop),
                    &[][..],
                    false,
                    NotObserved,
                ),
                (
                    "failed write",
                    WriteAction::FailAt(stop),
                    &[][..],
                    false,
                    NotObserved,
                ),
                (
                    "wrong ACK",
                    WriteAction::Complete,
                    wrong.as_slice(),
                    false,
                    WriteComplete,
                ),
                (
                    "late ACK",
                    WriteAction::Complete,
                    matched.as_slice(),
                    true,
                    WriteComplete,
                ),
                (
                    "activated",
                    WriteAction::Complete,
                    matched.as_slice(),
                    false,
                    AckActivated,
                ),
            ] {
                let script = Script::new(start, bytes);
                script.write.set(write);
                if late_read {
                    script.read.set(Some(ReadAction::Advance(stop)));
                }
                let mut core = opened_client_core(CAP_INPUT);
                let mut sequence = SendSequence::new(0);
                let mut streams = script.streams();
                streams.as_mut().unwrap().read = ControlRead::new(ControlIdle::ShiftTap);
                let mut progress = NotObserved;
                {
                    let mut operation = std::pin::pin!(
                        ClientShiftControl {
                            core: &mut core,
                            sequence: &mut sequence,
                            streams: &mut streams,
                        }
                        .acquire(
                            ShiftCutoff(stop),
                            || script.at.get(),
                            Some(&mut progress),
                            |s| script.interrupt(s),
                            |_| panic!("not a generation change")
                        )
                    );
                    let cx = &mut Context::from_waker(std::task::Waker::noop());
                    let first = operation.as_mut().poll(cx);
                    match case {
                        "full/no ACK" | "pending write" => {
                            assert!(first.is_pending());
                            script.at.set(stop);
                            assert!(matches!(
                                operation.poll(cx),
                                Poll::Ready(Err(SessionFailure::LocalShiftCutoff))
                            ));
                        }
                        "wrong ACK" => assert!(matches!(
                            first,
                            Poll::Ready(Err(SessionFailure::ShiftAcquireUnexpected(
                                ClientUpdate::Ignored
                            )))
                        )),
                        "failed write" => assert!(matches!(
                            first,
                            Poll::Ready(Err(SessionFailure::Write(quinn::WriteError::Stopped(_))))
                        )),
                        "activated" => assert!(
                            matches!(first, Poll::Ready(Ok(lease)) if lease.deadline() == stop.into_std() && lease.lease_id() == 7)
                        ),
                        _ => assert!(matches!(
                            first,
                            Poll::Ready(Err(SessionFailure::LocalShiftCutoff))
                        )),
                    }
                }
                let active = case == "activated";
                assert_eq!(core.input_scope().is_some(), active);
                assert_eq!(streams.is_some(), active);
                assert_eq!(script.retired.get(), usize::from(!active));
                assert_eq!(script.writes.get(), 1);
                let acquire = EncodedControl::new(
                    INITIAL_GENERATION,
                    0,
                    Control::Acquire {
                        session: [3; 16],
                        request_id: 1,
                    },
                )
                .unwrap();
                let offered = script.accepted.borrow();
                let expected = match case {
                    "pending write" | "failed write" => &[][..],
                    "partial write" => &acquire.as_slice()[..1],
                    _ => acquire.as_slice(),
                };
                assert_eq!(*offered, expected, "{case}");
                if progress != wanted {
                    missed.push((case, progress, wanted));
                }
            }
            assert!(missed.is_empty(), "missing Acquire milestones: {missed:?}");
        }

        // The post-auth application seam only: recorded bytes and effect doubles,
        // not an authenticated peer, a native insertion, or observed OS delivery.
        #[tokio::test(start_paused = true)]
        async fn shift_wire_from_opening_retires_exact_owner_before_release() {
            use super::super::host_opening_tests::{RecordingLink, fresh, owner};

            const SHIFT: Key = Key {
                scan: 0x2a,
                extended: false,
            };

            #[derive(Clone, Copy, PartialEq, Eq)]
            enum Case {
                MatchingUp,
                HostExpiry,
                MissingDelivery,
            }

            for case in [Case::MatchingUp, Case::HostExpiry, Case::MissingDelivery] {
                let mut state = Mutex::new(HostState::new(
                    HostSession::new([1; 16], [2; 16], CAP_INPUT).unwrap(),
                ));
                let link = RecordingLink::default();
                let mut host = owner(&state, &link);
                let close = || (&link).close_reason();
                let opening = ClientOpening::new([2; 16], [1; 16], CAP_INPUT).unwrap();
                let (open_header, open) =
                    receipt_record(OPEN_GENERATION, HANDSHAKE_SEQUENCE, opening.open());
                let mut welcome = None;
                let info = host
                    .finish_opening(&open_header, open, fresh, async |frame| {
                        assert!(welcome.replace(frame).is_none());
                        Ok(())
                    })
                    .await
                    .unwrap();
                let token = host.token();
                let (header, message) = decode_receipt_record(welcome.unwrap().as_slice());
                let mut core = opening.accept(&header, message).unwrap();
                assert_eq!(core.info(), info);
                assert_eq!(info.capabilities, CAP_INPUT);
                assert!(core.input_scope().is_none());
                assert!(ControlIdle::Standard.allows_host_local_stop(info.capabilities));

                let (status, _) = watch::channel(HostStatus {
                    info,
                    lease_id: None,
                    heartbeats: 0,
                    last_ignored: None,
                });
                let mut runtime = HostRuntime {
                    status,
                    clock: Instant::now(),
                    deadline: None,
                    sequence: SendSequence::new(1),
                };
                let (receipt, run, attestor) = KeyTrialRun::for_owned_key(SHIFT);
                state.lock().unwrap().bind_key_trial(token, &run.0).unwrap();
                let insertions = RefCell::new(Vec::new());
                let mut trial = KeyReceiptTrial {
                    key: SHIFT,
                    down: |key| {
                        insertions
                            .borrow_mut()
                            .push(InputEvent::Down(HeldInput::Key(key)));
                        KeyDownEffect::Inserted
                    },
                    stopped: || false,
                    accounting: None,
                    record: Some(run.0),
                };
                let mut guard = HostInputGuard::new(|| true);

                // Poll once with an empty host-to-client wire. The only possible
                // ACK bytes come from the host receiving this actual Acquire.
                let mut ack_bytes = Vec::new();
                let script = Script::new(Instant::now(), &[]);
                let mut streams = script.streams();
                let mut sequence = SendSequence::new(0);
                let cutoff = ShiftCutoff::from_anchor(Instant::now(), None);
                let lease = {
                    let acquire = ClientShiftControl {
                        core: &mut core,
                        streams: &mut streams,
                        sequence: &mut sequence,
                    }
                    .acquire(
                        cutoff,
                        Instant::now,
                        None,
                        |streams| script.interrupt(streams),
                        |_| panic!("Acquire must not change generation"),
                    );
                    tokio::pin!(acquire);
                    poll_fn(|cx| {
                        assert!(acquire.as_mut().poll(cx).is_pending());
                        Poll::Ready(())
                    })
                    .await;
                    let frame = decode_receipt_record(&script.accepted.take());
                    let HostFrame::Next(Some(ack)) = runtime
                        .receive_trial_turn(
                            || state.state(),
                            token,
                            frame,
                            &mut guard,
                            &mut trial,
                            close,
                        )
                        .unwrap()
                    else {
                        panic!("expected a grant for the emitted Acquire");
                    };
                    assert!(
                        runtime
                            .send_control(
                                frame.0.generation,
                                ack,
                                Some(&mut guard),
                                Some(|cutoff| key_trial_end(&trial.stopped, &close, cutoff)),
                                |_, bytes| {
                                    ack_bytes.extend_from_slice(bytes);
                                    Poll::Ready(Ok(bytes.len()))
                                },
                                |_| panic!(
                                    "guarded ACK must not renew or invoke the ordinary watchdog"
                                ),
                            )
                            .await
                            .unwrap()
                            .is_none()
                    );
                    script.bytes.set(&ack_bytes);
                    acquire.await.unwrap()
                };
                assert_eq!(runtime.status.borrow().lease_id, Some(lease.lease_id()));
                assert_eq!(core.lease_id(), Some(lease.lease_id()));
                assert!(script.bytes.get().is_empty());
                let ack_reads = script.reads.get();
                let grant_deadline = runtime.deadline.unwrap();

                let terminal = retain_key_trial_terminal(
                    &receipt.0,
                    pending(),
                    async {
                        for pressed in [true]
                            .into_iter()
                            .chain((case != Case::HostExpiry).then_some(false))
                        {
                            ClientShiftControl {
                                core: &mut core,
                                streams: &mut streams,
                                sequence: &mut sequence,
                            }
                            .write(
                                &lease,
                                pressed,
                                || true,
                                Instant::now,
                                |streams| script.interrupt(streams),
                            )
                            .await?;
                            let frame = decode_receipt_record(&script.accepted.take());
                            assert_eq!(
                                frame.1,
                                Control::Key {
                                    session: info.session,
                                    lease_id: lease.lease_id(),
                                    key: SHIFT,
                                    pressed,
                                }
                            );
                            let next = runtime.receive_trial_turn(
                                || state.state(),
                                token,
                                frame,
                                &mut guard,
                                &mut trial,
                                close,
                            )?;
                            if pressed {
                                assert!(matches!(next, HostFrame::Next(None)));
                                assert!(matches!(
                                    receipt.accounting(),
                                    Some(KeyDownAccounting::Recorded)
                                ));
                                assert!(state.lock().unwrap().has_debt());
                                assert_eq!(runtime.deadline, Some(grant_deadline));
                            } else {
                                let HostFrame::End(end) = next else {
                                    panic!("matching Up must end the trial")
                                };
                                return Ok(Some(end));
                            }
                        }

                        // No client write/read is offered here. At the client cutoff,
                        // the still-open host has neither expired nor observed close.
                        tokio::time::advance(cutoff.0 - Instant::now()).await;
                        assert!(matches!(
                            cutoff.check(Instant::now()),
                            Err(SessionFailure::LocalShiftCutoff)
                        ));
                        assert!(Instant::now() < grant_deadline);
                        assert_eq!(
                            key_trial_end(&trial.stopped, &close, runtime.deadline)?,
                            None
                        );
                        wait_deadline(runtime.deadline).await;
                        let end = key_trial_end(&trial.stopped, &close, runtime.deadline)?;
                        assert_eq!(end, Some(KeyTrialEnd::Expired));
                        runtime.watchdog(state.state(), token)?;
                        assert!(runtime.deadline.is_none());
                        assert!(runtime.status.borrow().lease_id.is_none());
                        Ok(end)
                    },
                    close,
                )
                .await;
                let expected = if case == Case::HostExpiry {
                    KeyTrialEnd::Expired
                } else {
                    KeyTrialEnd::MatchingUp
                };
                assert!(matches!(terminal, Ok(end) if *end == expected));
                assert!(matches!(receipt.terminal(), Some(Ok(end)) if *end == expected));
                assert_eq!(
                    insertions.borrow().as_slice(),
                    [InputEvent::Down(HeldInput::Key(SHIFT))]
                );
                assert_eq!(
                    script.writes.get(),
                    if case == Case::HostExpiry { 2 } else { 3 }
                );
                assert_eq!(script.reads.get(), ack_reads);
                assert_eq!(script.retired.get(), 0);
                assert!(script.accepted.borrow().is_empty());
                assert_eq!(runtime.status.borrow().heartbeats, 0);
                assert!(runtime.status.borrow().last_ignored.is_none());
                assert!(matches!(
                    state
                        .lock()
                        .unwrap()
                        .attempt_key_release(&receipt, |_| -> KeyUpAttempt<()> {
                            panic!("terminal observation is not retirement")
                        }),
                    Err(KeyCleanupError::NotRetired)
                ));

                assert_eq!(link.endings.get(), 0);
                drop(host);
                assert_eq!(link.endings.get(), 2);
                runtime.clear_lease(); // no Quinn/control resources in this fixture
                let retired = state.get_mut().unwrap();
                assert_eq!(
                    retired.authority.info(token),
                    Err(SessionError::InvalidToken)
                );
                assert!(retired.has_debt());
                assert!(
                    retired.cleanup.is_empty(),
                    "the recorded key is not duplicated into legacy cleanup"
                );
                let KeyReleaseAttempt::Pending(pending) = retired
                    .attempt_key_release(&receipt, |key| {
                        insertions
                            .borrow_mut()
                            .push(InputEvent::Up(HeldInput::Key(key)));
                        KeyUpAttempt::<()>::Accepted
                    })
                    .unwrap()
                else {
                    panic!("accepted Up must leave a pending claim")
                };
                assert!(retired.has_debt());
                assert!(matches!(
                    retired.attempt_key_release(&receipt, |_| -> KeyUpAttempt<()> {
                        panic!("one accepted Up must not be retried")
                    }),
                    Err(KeyCleanupError::Spent)
                ));

                // The old component fixture supplies only a foreign claim, not
                // any wire input in the composed trial. Its wire scope and token
                // collide, but the original listener/trial identities do not.
                let (mut foreign, foreign_receipt, foreign_attestor) =
                    confirm_fixture_for(SHIFT, Some(KeyDownEffect::Inserted));
                assert_eq!(foreign.token, token);
                assert_eq!(foreign.client.info(), info);
                let KeyReleaseAttempt::Pending(foreign_pending) = retire_key_trial(&mut foreign)
                    .attempt_key_release(&foreign_receipt, |_| KeyUpAttempt::<()>::Accepted)
                    .unwrap()
                else {
                    panic!("foreign fixture must hold a genuine pending claim")
                };
                assert_eq!(
                    retired.confirm_key_release(
                        foreign_attestor.attest_delivery(foreign_pending).unwrap()
                    ),
                    Err(KeyReleaseConfirmError::WrongClaim)
                );
                assert!(retired.has_debt());
                assert_eq!(
                    insertions.borrow().as_slice(),
                    [
                        InputEvent::Down(HeldInput::Key(SHIFT)),
                        InputEvent::Up(HeldInput::Key(SHIFT))
                    ]
                );
                let delivery = if case == Case::MissingDelivery {
                    // Local write, host accounting and accepted cleanup all succeeded;
                    // a collector without a matching delivery cannot settle the debt.
                    drop(pending);
                    None
                } else {
                    Some(attestor.attest_delivery(pending).unwrap()) // exact collector's report, doubled
                };
                assert!(retired.has_debt());
                assert!(matches!(
                    retired.admit(&open_header, open, || panic!(
                        "unverified Up is not settlement"
                    )),
                    Err(SessionFailure::Rejected(Reject::Busy))
                ));
                let Some(delivery) = delivery else { continue };
                assert_eq!(retired.confirm_key_release(delivery), Ok(()));
                assert!(!retired.has_debt());

                let mut successor = owner(&state, &link);
                assert_eq!(
                    successor
                        .finish_opening(&open_header, open, fresh, async |_| Ok(()))
                        .await
                        .unwrap(),
                    info
                );
                assert_ne!(successor.token(), token);
                drop(successor);
                assert!(matches!(
                    state.get_mut().unwrap().attempt_key_release(
                        &receipt,
                        |_| -> KeyUpAttempt<()> {
                            panic!("same wire scope does not recycle the trial")
                        }
                    ),
                    Err(KeyCleanupError::WrongTrial)
                ));
            }
        }

        #[test]
        fn floor_is_exclusive_and_an_owning_stop_can_only_shorten_it() {
            let anchor = Instant::now();
            let floor = anchor + Duration::from_millis(LEASE_TIMEOUT_MS - 1);
            let before = anchor + STEP;
            for (stop, expected) in [
                (None, floor),
                (Some(floor + STEP), floor),
                (Some(before), before),
            ] {
                let cutoff = ShiftCutoff::from_anchor(anchor, stop);
                assert_eq!(cutoff.0, expected);
                assert!(cutoff.check(expected - Duration::from_nanos(1)).is_ok());
                assert!(matches!(
                    cutoff.check(expected),
                    Err(SessionFailure::LocalShiftCutoff)
                ));
            }
        }

        #[tokio::test(start_paused = true)]
        async fn clock_crossing_after_final_write_check_still_denies_publication() {
            let wire = ack(1);
            let start = Instant::now();
            let stop = start + STEP;
            let script = Script::new(start, wire.as_slice());
            let mut core = opened_client_core(CAP_INPUT);
            let mut sequence = SendSequence::new(0);
            let mut streams = script.streams();
            let lease = acquire_local(&script, &mut core, &mut sequence, &mut streams, stop).await;
            let clocks_after_write = Cell::new(0);
            let result = ClientShiftControl {
                core: &mut core,
                sequence: &mut sequence,
                streams: &mut streams,
            }
            .write(
                &lease,
                true,
                || true,
                || {
                    if script.writes.get() == 2 {
                        let n = clocks_after_write.get();
                        clocks_after_write.set(n + 1);
                        if n > 0 {
                            return stop;
                        }
                    }
                    start
                },
                |s| script.interrupt(s),
            )
            .await;
            assert!(matches!(result, Err(SessionFailure::LocalShiftCutoff)));
            assert_eq!(clocks_after_write.get(), 2);
            assert_eq!((script.writes.get(), script.retired.get()), (2, 1));
            assert!(streams.is_none());
            let replay = ClientShiftControl {
                core: &mut core,
                sequence: &mut sequence,
                streams: &mut streams,
            }
            .write(
                &lease,
                true,
                || panic!("retired owner cannot reoffer"),
                || panic!("retired owner cannot restart clock"),
                |s| script.interrupt(s),
            )
            .await;
            assert!(matches!(replay, Err(SessionFailure::Closed)));
            assert_eq!(sequence.reserve(), Ok(2));
        }

        #[tokio::test(start_paused = true)]
        async fn earlier_io_deadline_retains_timeout_instead_of_local_cutoff() {
            // Deliberately extend only the private fixture limit to exercise the
            // earlier I/O branch independent of the production lease floor.
            let wire = ack(1);
            let now = Instant::now();
            let script = Script::new(now, wire.as_slice());
            let mut core = opened_client_core(CAP_INPUT);
            let mut sequence = SendSequence::new(0);
            let mut streams = script.streams();
            let lease = acquire_local(
                &script,
                &mut core,
                &mut sequence,
                &mut streams,
                now + IO_LIMIT + STEP,
            )
            .await;
            script.write.set(WriteAction::PrefixThen(now + IO_LIMIT));
            let result = ClientShiftControl {
                core: &mut core,
                sequence: &mut sequence,
                streams: &mut streams,
            }
            .write(
                &lease,
                true,
                || true,
                || script.at.get(),
                |s| script.interrupt(s),
            )
            .await;
            assert!(matches!(result, Err(SessionFailure::Timeout)));
            assert_eq!((script.writes.get(), script.retired.get()), (2, 1));
            assert!(streams.is_none());
        }

        #[tokio::test(start_paused = true)]
        async fn initial_expiry_mints_no_acquire_and_reserves_nothing() {
            let start = Instant::now();
            let script = Script::new(start + STEP, &[]);
            let mut core = opened_client_core(CAP_INPUT);
            let mut sequence = SendSequence::new(0);
            let mut streams = script.streams();
            let result = ClientShiftControl {
                core: &mut core,
                sequence: &mut sequence,
                streams: &mut streams,
            }
            .acquire(
                ShiftCutoff(start + STEP),
                || script.at.get(),
                None,
                |s| script.interrupt(s),
                |_| panic!("no generation"),
            )
            .await;
            assert!(matches!(result, Err(SessionFailure::LocalShiftCutoff)));
            assert_eq!(sequence.reserve(), Ok(0));
            assert!(streams.is_some());
            assert!(matches!(
                core.enter_focus(),
                Ok(Control::Acquire { request_id: 1, .. })
            ));
            assert_eq!(
                (
                    script.reads.get(),
                    script.writes.get(),
                    script.retired.get()
                ),
                (0, 0, 0)
            );
        }

        #[tokio::test(start_paused = true)]
        async fn exact_ack_queued_until_final_read_never_activates_at_cutoff() {
            let frame = ack(1);
            let bytes = frame.as_slice();
            for crossing in [false, true] {
                let start = Instant::now();
                let stop = start + STEP;
                let script = Script::new(start, &bytes[..HEADER_LEN + 1]);
                let mut core = opened_client_core(CAP_INPUT);
                let mut sequence = SendSequence::new(0);
                let mut streams = script.streams();
                {
                    let mut op = std::pin::pin!(
                        ClientShiftControl {
                            core: &mut core,
                            sequence: &mut sequence,
                            streams: &mut streams
                        }
                        .acquire(
                            ShiftCutoff(stop),
                            || script.at.get(),
                            None,
                            |s| script.interrupt(s),
                            |_| panic!("not a generation")
                        )
                    );
                    let mut cx = Context::from_waker(std::task::Waker::noop());
                    assert!(op.as_mut().poll(&mut cx).is_pending());
                    let reads = script.reads.get();
                    assert!(script.bytes.get().is_empty());
                    script.bytes.set(&bytes[HEADER_LEN + 1..]);
                    if crossing {
                        script.read.set(Some(ReadAction::Advance(stop)));
                    } else {
                        script.at.set(stop);
                    }
                    let result = op.poll(&mut cx);
                    assert!(matches!(
                        result,
                        Poll::Ready(Err(SessionFailure::LocalShiftCutoff))
                    ));
                    assert_eq!(script.reads.get(), reads + usize::from(crossing));
                    assert_eq!(script.bytes.get().is_empty(), crossing);
                }
                assert!(core.input_scope().is_none());
                assert!(core.lease_id().is_none());
                assert!(streams.is_none());
                assert_eq!((script.writes.get(), script.retired.get()), (1, 1));
                let sent = script.accepted.borrow();
                let outbound = checked_control_header(&sent[..HEADER_LEN]).unwrap();
                assert_eq!(outbound.sequence, 0);
                assert_eq!(
                    decode_control(&outbound, &sent[HEADER_LEN..]).unwrap(),
                    Control::Acquire {
                        session: [3; 16],
                        request_id: 1
                    }
                );
            }
        }

        #[tokio::test(start_paused = true)]
        async fn silent_cursor_wakes_once_at_original_cutoff_and_never_repolls() {
            let start = Instant::now();
            let script = Script::new(start, &[]);
            let mut core = opened_client_core(CAP_INPUT);
            let mut sequence = SendSequence::new(0);
            let mut streams = script.streams();
            let original = start + STEP;
            let result = timeout(
                STEP * 4,
                ClientShiftControl {
                    core: &mut core,
                    sequence: &mut sequence,
                    streams: &mut streams,
                }
                .acquire(
                    ShiftCutoff(original),
                    Instant::now,
                    None,
                    |s| script.interrupt(s),
                    |_| panic!("unexpected generation"),
                ),
            )
            .await;
            assert!(matches!(result, Ok(Err(SessionFailure::LocalShiftCutoff))));
            assert!(Instant::now() >= original && Instant::now() < start + STEP * 4);
            assert_eq!(
                (
                    script.reads.get(),
                    script.writes.get(),
                    script.retired.get()
                ),
                (1, 1, 1)
            );
            assert!(core.input_scope().is_none() && streams.is_none());
        }

        #[tokio::test(start_paused = true)]
        async fn abandoned_ack_wait_retires_the_acquire_without_cleanup_write() {
            let start = Instant::now();
            let script = Script::new(start, &[]);
            let mut core = opened_client_core(CAP_INPUT);
            let mut sequence = SendSequence::new(0);
            let mut streams = script.streams();
            {
                let op = std::pin::pin!(
                    ClientShiftControl {
                        core: &mut core,
                        sequence: &mut sequence,
                        streams: &mut streams
                    }
                    .acquire(
                        ShiftCutoff(start + STEP),
                        || script.at.get(),
                        None,
                        |s| script.interrupt(s),
                        |_| panic!("unexpected generation")
                    )
                );
                let mut cx = Context::from_waker(std::task::Waker::noop());
                assert!(op.poll(&mut cx).is_pending());
            }
            assert!(core.input_scope().is_none() && streams.is_none());
            assert_eq!(sequence.reserve(), Ok(1));
            let retry = ClientShiftControl {
                core: &mut core,
                sequence: &mut sequence,
                streams: &mut streams,
            }
            .acquire(
                ShiftCutoff(start + STEP),
                || panic!("retired owner cannot reacquire"),
                None,
                |s| script.interrupt(s),
                |_| panic!("unexpected generation"),
            )
            .await;
            assert!(matches!(retry, Err(SessionFailure::Closed)));
            assert_eq!(
                (
                    script.reads.get(),
                    script.writes.get(),
                    script.retired.get()
                ),
                (1, 1, 1)
            );
        }

        #[tokio::test(start_paused = true)]
        async fn ready_read_and_codec_errors_are_not_rewritten_as_local_late() {
            let frame = ack(1);
            let mut malformed = frame.as_slice().to_vec();
            malformed[HEADER_LEN] = 0xff;
            for transport in [false, true] {
                let start = Instant::now();
                let stop = start + STEP;
                let split = HEADER_LEN;
                let script = Script::new(start, &malformed[..split]);
                let mut core = opened_client_core(CAP_INPUT);
                let mut sequence = SendSequence::new(0);
                let mut streams = script.streams();
                {
                    let mut op = std::pin::pin!(
                        ClientShiftControl {
                            core: &mut core,
                            sequence: &mut sequence,
                            streams: &mut streams
                        }
                        .acquire(
                            ShiftCutoff(stop),
                            || script.at.get(),
                            None,
                            |s| script.interrupt(s),
                            |_| panic!("unexpected generation")
                        )
                    );
                    let mut cx = Context::from_waker(std::task::Waker::noop());
                    assert!(op.as_mut().poll(&mut cx).is_pending());
                    script.bytes.set(&malformed[split..]);
                    script.read.set(Some(if transport {
                        ReadAction::Fail(stop)
                    } else {
                        ReadAction::Advance(stop)
                    }));
                    let result = op.poll(&mut cx);
                    if transport {
                        assert!(
                            matches!(result, Poll::Ready(Err(SessionFailure::Read(quinn::ReadError::Reset(code)))) if code.into_inner() == 19)
                        );
                    } else {
                        assert!(matches!(result, Poll::Ready(Err(SessionFailure::Wire(_)))));
                    }
                }
                assert!(core.input_scope().is_none() && streams.is_none());
                assert_eq!((script.writes.get(), script.retired.get()), (1, 1));
            }
        }

        #[tokio::test(start_paused = true)]
        async fn stale_ack_and_generation_change_are_terminal_without_scope() {
            let wrong_ack = ack(2);
            let old_ack = ack(1);
            let (_, generation) = generation_notice();
            for (record, expected, generation, previously_issued) in [
                (&wrong_ack, ClientUpdate::Ignored, None, false),
                (&old_ack, ClientUpdate::Ignored, None, true),
                (
                    &generation,
                    ClientUpdate::GenerationChanged,
                    Some(INITIAL_GENERATION + 1),
                    false,
                ),
            ] {
                let start = Instant::now();
                let script = Script::new(start, record.as_slice());
                let mut core = opened_client_core(CAP_INPUT);
                if previously_issued {
                    assert!(matches!(
                        core.enter_focus(),
                        Ok(Control::Acquire { request_id: 1, .. })
                    ));
                    assert!(matches!(
                        core.leave_focus(),
                        Some(Control::CancelAcquire { request_id: 1, .. })
                    ));
                }
                let mut sequence = SendSequence::new(0);
                let mut streams = script.streams();
                let result = ClientShiftControl {
                    core: &mut core,
                    sequence: &mut sequence,
                    streams: &mut streams,
                }
                .acquire(
                    ShiftCutoff(start + STEP),
                    || script.at.get(),
                    None,
                    |s| script.interrupt(s),
                    |g| script.generation.set(Some(g)),
                )
                .await;
                assert!(
                    matches!(result, Err(SessionFailure::ShiftAcquireUnexpected(update)) if update == expected)
                );
                assert!(core.input_scope().is_none() && streams.is_none());
                assert_eq!(script.generation.get(), generation);
                assert_eq!((script.writes.get(), script.retired.get()), (1, 1));
            }
        }

        async fn acquire_local<'a>(
            script: &'a Script<'a>,
            core: &mut ClientSession,
            sequence: &mut SendSequence,
            streams: &mut Option<ClientControl<Write<'a>, Read<'a>>>,
            stop: Instant,
        ) -> ClientShiftLease {
            ClientShiftControl {
                core,
                sequence,
                streams,
            }
            .acquire(
                ShiftCutoff(stop),
                || script.at.get(),
                None,
                |s| script.interrupt(s),
                |_| panic!("unexpected generation"),
            )
            .await
            .unwrap()
        }

        #[tokio::test(start_paused = true)]
        async fn matching_before_cutoff_activates_once_and_preserves_original_bound() {
            let wire = ack(1);
            let start = Instant::now();
            let cutoff = start + STEP;
            let script = Script::new(cutoff - Duration::from_nanos(1), wire.as_slice());
            let mut core = opened_client_core(CAP_INPUT);
            let mut sequence = SendSequence::new(0);
            let mut streams = script.streams();
            let lease =
                acquire_local(&script, &mut core, &mut sequence, &mut streams, cutoff).await;
            assert_eq!(lease.deadline(), cutoff.into_std());
            assert_eq!(lease.lease_id(), 7);
            assert!(core.input_scope().is_some());
            let reads = script.reads.get();
            let result = ClientShiftControl {
                core: &mut core,
                sequence: &mut sequence,
                streams: &mut streams,
            }
            .acquire(
                ShiftCutoff(cutoff),
                || script.at.get(),
                None,
                |s| script.interrupt(s),
                |_| panic!("only one ACK"),
            )
            .await;
            assert!(matches!(
                result,
                Err(SessionFailure::Authority(SessionError::InputBusy))
            ));
            assert_eq!(
                (
                    script.reads.get(),
                    script.writes.get(),
                    script.retired.get()
                ),
                (reads, 1, 0)
            );
            let result = ClientShiftControl {
                core: &mut core,
                sequence: &mut sequence,
                streams: &mut streams,
            }
            .write(
                &lease,
                true,
                || true,
                || script.at.get(),
                |s| script.interrupt(s),
            )
            .await;
            assert!(result.is_ok());
            assert_eq!((script.writes.get(), script.retired.get()), (2, 0));
            let out = script.accepted.borrow();
            let first = checked_control_header(&out[..HEADER_LEN]).unwrap();
            let second = HEADER_LEN + first.payload_len as usize;
            let header = checked_control_header(&out[second..second + HEADER_LEN]).unwrap();
            assert_eq!(header.sequence, 1);
            assert_eq!(
                decode_control(&header, &out[second + HEADER_LEN..]).unwrap(),
                Control::Key {
                    session: [3; 16],
                    lease_id: 7,
                    key: Key {
                        scan: 0x2a,
                        extended: false
                    },
                    pressed: true
                }
            );
        }

        #[tokio::test(start_paused = true)]
        async fn expired_shift_initial_guard_has_no_reservation_or_writer_poll() {
            let wire = ack(1);
            let now = Instant::now();
            let script = Script::new(now, wire.as_slice());
            let mut core = opened_client_core(CAP_INPUT);
            let mut sequence = SendSequence::new(0);
            let mut streams = script.streams();
            let lease =
                acquire_local(&script, &mut core, &mut sequence, &mut streams, now + STEP).await;
            script.at.set(now + STEP);
            let result = ClientShiftControl {
                core: &mut core,
                sequence: &mut sequence,
                streams: &mut streams,
            }
            .write(
                &lease,
                true,
                || true,
                || script.at.get(),
                |s| script.interrupt(s),
            )
            .await;
            assert!(matches!(result, Err(SessionFailure::LocalShiftCutoff)));
            assert_eq!(sequence.reserve(), Ok(1));
            assert_eq!((script.writes.get(), script.retired.get()), (1, 0));
            assert!(streams.is_some());
        }

        #[tokio::test(start_paused = true)]
        async fn short_write_never_polls_suffix_at_cutoff() {
            shift_interrupted_write(0).await;
        }

        #[tokio::test(start_paused = true)]
        async fn final_write_at_cutoff_is_not_locally_accepted() {
            shift_interrupted_write(1).await;
        }

        #[tokio::test(start_paused = true)]
        async fn earlier_write_error_is_not_masked_by_cutoff() {
            shift_interrupted_write(2).await;
        }

        #[tokio::test(start_paused = true)]
        async fn pending_write_drop_retires_once() {
            shift_interrupted_write(3).await;
        }

        async fn shift_interrupted_write(case: usize) {
            let wire = ack(1);
            let start = Instant::now();
            let stop = start + STEP;
            let script = Script::new(start, wire.as_slice());
            let mut core = opened_client_core(CAP_INPUT);
            let mut sequence = SendSequence::new(0);
            let mut streams = script.streams();
            let lease = acquire_local(&script, &mut core, &mut sequence, &mut streams, stop).await;
            let before = script.accepted.borrow().len();
            script.write.set(
                [
                    WriteAction::PrefixThen(stop),
                    WriteAction::CompleteAt(stop),
                    WriteAction::FailAt(stop),
                    WriteAction::Pending,
                ][case],
            );
            {
                let op = std::pin::pin!(
                    ClientShiftControl {
                        core: &mut core,
                        sequence: &mut sequence,
                        streams: &mut streams
                    }
                    .write(
                        &lease,
                        true,
                        || true,
                        || script.at.get(),
                        |s| script.interrupt(s)
                    )
                );
                let mut cx = Context::from_waker(std::task::Waker::noop());
                let result = op.poll(&mut cx);
                match case {
                    0 | 1 => assert!(matches!(
                        result,
                        Poll::Ready(Err(SessionFailure::LocalShiftCutoff))
                    )),
                    2 => assert!(
                        matches!(result, Poll::Ready(Err(SessionFailure::Write(quinn::WriteError::Stopped(code)))) if code.into_inner() == 23)
                    ),
                    _ => assert!(result.is_pending()),
                }
            }
            assert!(streams.is_none());
            assert_eq!(
                script.writes.get(),
                2,
                "must not offer another suffix or poll"
            );
            let sent = script.accepted.borrow().len();
            match case {
                0 => assert_eq!(sent - before, 1),
                1 => assert!(sent - before > HEADER_LEN, "accepted bytes were not undone"),
                _ => assert_eq!(sent, before),
            }
            assert_eq!(sequence.reserve(), Ok(2), "sequence was reserved once");
            assert_eq!(script.retired.get(), 1);
            let retry = ClientShiftControl {
                core: &mut core,
                sequence: &mut sequence,
                streams: &mut streams,
            }
            .write(
                &lease,
                true,
                || panic!("retired owner cannot reoffer"),
                || panic!("retired owner cannot restart clock"),
                |s| script.interrupt(s),
            )
            .await;
            assert!(matches!(retry, Err(SessionFailure::Closed)));
        }

        #[tokio::test(start_paused = true)]
        async fn foreign_owner_and_changed_generation_cannot_write_shift() {
            let wire = ack(1);
            let start = Instant::now();
            let script = Script::new(start, wire.as_slice());
            let other = Script::new(start, wire.as_slice());
            let mut owner = opened_client_core(CAP_INPUT);
            let mut foreign = opened_client_core(CAP_INPUT);
            let mut seq = SendSequence::new(0);
            let mut foreign_seq = SendSequence::new(0);
            let mut streams = script.streams();
            let mut foreign_streams = other.streams();
            let lease =
                acquire_local(&script, &mut owner, &mut seq, &mut streams, start + STEP).await;
            let _foreign_lease = acquire_local(
                &other,
                &mut foreign,
                &mut foreign_seq,
                &mut foreign_streams,
                start + STEP,
            )
            .await;
            let result = ClientShiftControl {
                core: &mut foreign,
                sequence: &mut foreign_seq,
                streams: &mut foreign_streams,
            }
            .write(
                &lease,
                true,
                || true,
                || other.at.get(),
                |s| other.interrupt(s),
            )
            .await;
            assert!(matches!(
                result,
                Err(SessionFailure::Authority(SessionError::InvalidToken))
            ));
            let update = Control::GenerationChanged {
                session: [3; 16],
                generation: INITIAL_GENERATION + 1,
            };
            owner
                .receive(&test_control_header(INITIAL_GENERATION, 2, update), update)
                .unwrap();
            let result = ClientShiftControl {
                core: &mut owner,
                sequence: &mut seq,
                streams: &mut streams,
            }
            .write(
                &lease,
                true,
                || true,
                || script.at.get(),
                |s| script.interrupt(s),
            )
            .await;
            assert!(matches!(
                result,
                Err(SessionFailure::Wire(WireError::WrongGeneration))
            ));
            assert_eq!(
                (
                    script.writes.get(),
                    other.writes.get(),
                    script.retired.get(),
                    other.retired.get()
                ),
                (1, 1, 0, 0)
            );
            assert_eq!((seq.reserve(), foreign_seq.reserve()), (Ok(1), Ok(1)));
        }
    }

    fn input_pointer() -> Control {
        Control::Pointer {
            session: [3; 16],
            lease_id: 7,
            x: 42,
            y: 11,
        }
    }

    fn input_frame() -> EncodedControl {
        EncodedControl::new(INITIAL_GENERATION, 9, input_pointer()).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn input_write_initial_veto_conserves_sequence_and_never_arms_or_writes() {
        let mut sequence = SendSequence::new(9);
        let result = async {
            let ((), frame) = begin_input_frame(
                &mut || false,
                || panic!("initial veto must not arm the operation"),
                &mut sequence,
                INITIAL_GENERATION,
                input_pointer(),
            )?;
            write_input_frame(
                &frame,
                || false,
                Instant::now() + IO_LIMIT,
                Instant::now,
                |_, _| panic!("initial veto must not poll the writer"),
            )
            .await
        }
        .await;
        assert!(matches!(result, Err(SessionFailure::LocalInputVeto)));
        assert_eq!(sequence.reserve(), Ok(9));
    }

    #[tokio::test(start_paused = true)]
    async fn input_write_short_prefixes_complete_the_same_frame_in_one_poll() {
        let frame = input_frame();
        let sent = Cell::new(0);
        let calls = Cell::new(0);
        let future = std::pin::pin!(write_input_frame(
            &frame,
            || true,
            Instant::now() + IO_LIMIT,
            Instant::now,
            |_, remaining| {
                calls.set(calls.get() + 1);
                assert_eq!(remaining, &frame.as_slice()[sent.get()..]);
                let prefix = remaining.len().min(7);
                sent.set(sent.get() + prefix);
                Poll::Ready(Ok(prefix))
            },
        ));
        assert!(matches!(
            future.poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Ok(()))
        ));
        assert!(calls.get() > 1);
        assert_eq!(sent.get(), frame.as_slice().len());
    }

    #[tokio::test(start_paused = true)]
    async fn input_write_veto_after_short_prefix_denies_next_write_in_same_poll() {
        let frame = input_frame();
        let eligible = Cell::new(true);
        let accepted = Cell::new(0);
        let future = std::pin::pin!(write_input_frame(
            &frame,
            || eligible.get(),
            Instant::now() + IO_LIMIT,
            Instant::now,
            |_, remaining| {
                assert_eq!(remaining, &frame.as_slice()[accepted.get()..]);
                eligible.set(false);
                let prefix = remaining.len().min(7);
                accepted.set(accepted.get() + prefix);
                Poll::Ready(Ok(prefix))
            },
        ));
        let result = future.poll(&mut Context::from_waker(Waker::noop()));
        assert_eq!(
            accepted.get(),
            7,
            "veto must stop additional accepted bytes"
        );
        assert!(matches!(
            result,
            Poll::Ready(Err(SessionFailure::LocalInputVeto))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn input_write_repoll_refuses_a_ready_writer_after_veto_or_at_cutoff() {
        let frame = input_frame();
        for at_cutoff in [false, true] {
            let start = Instant::now();
            let deadline = start + IO_LIMIT;
            let now = Cell::new(start);
            let eligible = Cell::new(true);
            let writable = Cell::new(false);
            let calls = Cell::new(0);
            let mut future = std::pin::pin!(write_input_frame(
                &frame,
                || eligible.get(),
                deadline,
                || now.get(),
                |_, remaining| {
                    let call = calls.get();
                    calls.set(call + 1);
                    if call == 0 {
                        assert_eq!(remaining, frame.as_slice());
                        Poll::Ready(Ok(7))
                    } else {
                        assert_eq!(remaining, &frame.as_slice()[7..]);
                        if writable.get() {
                            Poll::Ready(Ok(remaining.len()))
                        } else {
                            Poll::Pending
                        }
                    }
                },
            ));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(future.as_mut().poll(&mut cx).is_pending());
            assert_eq!(calls.get(), 2);
            writable.set(true);
            if at_cutoff {
                now.set(deadline); // Only the injected clock moved; the timer is still pending.
            } else {
                eligible.set(false);
            }
            let result = future.poll(&mut cx);
            assert_eq!(calls.get(), 2, "no more bytes may be admitted");
            assert!(match result {
                Poll::Ready(Err(SessionFailure::Timeout)) => at_cutoff,
                Poll::Ready(Err(SessionFailure::LocalInputVeto)) => !at_cutoff,
                _ => false,
            });
        }
    }

    #[tokio::test(start_paused = true)]
    async fn input_write_rechecks_veto_and_cutoff_after_final_progress() {
        let frame = input_frame();
        for at_cutoff in [false, true] {
            let start = Instant::now();
            let deadline = start + IO_LIMIT;
            let now = Cell::new(start);
            let eligible = Cell::new(true);
            let result = write_input_frame(
                &frame,
                || eligible.get(),
                deadline,
                || now.get(),
                |_, remaining| {
                    assert_eq!(remaining, frame.as_slice());
                    if at_cutoff {
                        now.set(deadline);
                    } else {
                        eligible.set(false);
                    }
                    Poll::Ready(Ok(remaining.len()))
                },
            )
            .await;
            assert!(match result {
                Err(SessionFailure::Timeout) => at_cutoff,
                Err(SessionFailure::LocalInputVeto) => !at_cutoff,
                _ => false,
            });
        }
    }

    #[tokio::test(start_paused = true)]
    async fn input_write_preserves_transport_and_zero_progress_errors() {
        let frame = input_frame();
        let code = 23_u32.into();
        for write_result in [Err(quinn::WriteError::Stopped(code)), Ok(0)] {
            let start = Instant::now();
            let deadline = start + IO_LIMIT;
            let now = Cell::new(start);
            let eligible = Cell::new(true);
            let result = write_input_frame(
                &frame,
                || eligible.get(),
                deadline,
                || now.get(),
                |_, _| {
                    now.set(deadline);
                    eligible.set(false);
                    Poll::Ready(write_result.clone())
                },
            )
            .await;
            assert!(match result {
                Err(SessionFailure::Write(quinn::WriteError::Stopped(actual))) => {
                    write_result.is_err() && actual == code
                }
                Err(SessionFailure::Io(error)) => {
                    write_result.is_ok() && error.kind() == io::ErrorKind::WriteZero
                }
                _ => false,
            });
        }
    }

    #[tokio::test(start_paused = true)]
    async fn input_write_absolute_timer_wakes_a_writer_that_stays_pending() {
        let frame = input_frame();
        let start = Instant::now();
        let mut calls = 0;
        let result = write_input_frame(
            &frame,
            || true,
            start + IO_LIMIT,
            Instant::now,
            |_, _| {
                calls += 1;
                Poll::Pending
            },
        )
        .await;
        assert!(matches!(result, Err(SessionFailure::Timeout)));
        assert_eq!(start.elapsed(), IO_LIMIT);
        assert_eq!(calls, 1);
    }

    fn focus_leave_immediate(
        core: &mut ClientSession,
        send: impl FnOnce(Control) -> Result<(), SessionFailure>,
    ) -> Result<FocusLeaveOutcome, SessionFailure> {
        let future = std::pin::pin!(send_focus_leave(core.leave_focus(), |message| {
            std::future::ready(send(message))
        }));
        let Poll::Ready(result) = future.poll(&mut Context::from_waker(std::task::Waker::noop()))
        else {
            panic!("the test sink completes immediately");
        };
        result
    }

    #[test]
    fn focus_leave_idle_is_no_change_without_a_write() {
        let mut core = opened_client_core(CAP_VIDEO | CAP_INPUT);
        let outcome = focus_leave_immediate(&mut core, |_| panic!("idle focus must not write"));
        assert_eq!(outcome.unwrap(), FocusLeaveOutcome::NoChange);
    }

    #[test]
    fn focus_leave_after_generation_change_is_no_change_without_a_write() {
        let mut core = opened_client_core(CAP_VIDEO | CAP_INPUT);
        core.enter_focus().unwrap();
        let advance = Control::GenerationChanged {
            session: core.info().session,
            generation: INITIAL_GENERATION + 1,
        };
        assert_eq!(
            receive_client_control(
                &mut core,
                ControlIdle::Standard,
                &test_control_header(INITIAL_GENERATION, 1, advance),
                advance,
            )
            .unwrap(),
            ClientUpdate::GenerationChanged,
        );
        let outcome = focus_leave_immediate(&mut core, |_| {
            panic!("an invalidated acquire must not write on the new generation")
        });
        assert_eq!(outcome.unwrap(), FocusLeaveOutcome::NoChange);
    }

    #[test]
    fn focus_leave_pending_orders_the_matching_cancel() {
        let mut core = opened_client_core(CAP_VIDEO | CAP_INPUT);
        let Control::Acquire {
            session,
            request_id,
        } = core.enter_focus().unwrap()
        else {
            panic!("expected a pending acquire");
        };
        let outcome = focus_leave_immediate(&mut core, |message| {
            assert_eq!(
                message,
                Control::CancelAcquire {
                    session,
                    request_id
                }
            );
            Ok(())
        });
        assert_eq!(outcome.unwrap(), FocusLeaveOutcome::Ordered);
        assert_eq!(core.leave_focus(), None);
    }

    #[test]
    fn focus_leave_active_orders_the_matching_release_only_after_write_completion() {
        let mut core = opened_client_core(CAP_VIDEO | CAP_INPUT);
        let Control::Acquire {
            session,
            request_id,
        } = core.enter_focus().unwrap()
        else {
            panic!("expected a pending acquire");
        };
        let lease_id = 42;
        let ack = Control::AcquireAck {
            session,
            request_id,
            lease_id,
        };
        assert_eq!(
            receive_client_control(
                &mut core,
                ControlIdle::Standard,
                &test_control_header(INITIAL_GENERATION, 1, ack),
                ack,
            )
            .unwrap(),
            ClientUpdate::Acquired,
        );
        assert_eq!(core.lease_id(), Some(lease_id));
        let sent = std::cell::Cell::new(None);
        let (complete, wait_for_write) = tokio::sync::oneshot::channel();
        let mut outcome = std::pin::pin!(send_focus_leave(core.leave_focus(), |message| {
            sent.set(Some(message));
            async {
                wait_for_write.await.unwrap();
                Ok(())
            }
        }));
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(outcome.as_mut().poll(&mut cx).is_pending());
        assert_eq!(core.lease_id(), None);
        assert_eq!(sent.get(), Some(Control::Release { session, lease_id }));
        complete.send(()).unwrap();
        assert!(matches!(
            outcome.as_mut().poll(&mut cx),
            Poll::Ready(Ok(FocusLeaveOutcome::Ordered))
        ));
    }

    #[test]
    fn focus_leave_preserves_the_native_write_failure() {
        let mut core = opened_client_core(CAP_VIDEO | CAP_INPUT);
        core.enter_focus().unwrap();
        let code = 37_u32.into();
        // This sink double tests result propagation, not connection retirement.
        let outcome =
            focus_leave_immediate(&mut core, |_| Err(quinn::WriteError::Stopped(code).into()));
        assert!(matches!(
            outcome,
            Err(SessionFailure::Write(quinn::WriteError::Stopped(actual))) if actual == code
        ));
    }

    #[test]
    fn client_view_advance_rejects_a_third_notice_without_consuming_order() {
        let session = [3; 16];
        let view = Control::ViewFinished(ViewFinished {
            session,
            requested_seconds: 1,
            capture_elapsed_us: 350_000,
            frames_published: 1,
        });
        for idle in [ControlIdle::ViewOnly, ControlIdle::Standard] {
            let mut core = opened_client_core(CAP_VIDEO);
            for (previous, sequence) in [(1, 1), (2, 0)] {
                let notice = Control::GenerationChanged {
                    session,
                    generation: previous + 1,
                };
                assert_eq!(
                    receive_client_control(
                        &mut core,
                        idle,
                        &test_control_header(previous, sequence, notice),
                        notice
                    )
                    .unwrap(),
                    ClientUpdate::GenerationChanged,
                );
                assert_eq!(core.info().generation, previous + 1);
            }
            let extra = Control::GenerationChanged {
                session,
                generation: LAST_VIEW_GENERATION + 1,
            };
            let next = receive_client_control(
                &mut core,
                idle,
                &test_control_header(LAST_VIEW_GENERATION, 0, extra),
                extra,
            );
            match idle {
                ControlIdle::ViewOnly => {
                    assert!(matches!(
                        next,
                        Err(SessionFailure::Authority(
                            SessionError::ViewRecoveryExhausted
                        ))
                    ));
                    assert_eq!(core.info().generation, LAST_VIEW_GENERATION);
                    // The same sequence remains unspent in this pure policy
                    // test. The actual poll_receive caller closes on the error.
                    assert!(matches!(
                        receive_client_control(
                            &mut core,
                            idle,
                            &test_control_header(LAST_VIEW_GENERATION, 0, view),
                            view
                        ),
                        Ok(ClientUpdate::ViewFinished(_)),
                    ));
                }
                ControlIdle::ShiftTap | ControlIdle::InputLab | ControlIdle::Interactive => {
                    unreachable!("legacy modes only")
                }
                ControlIdle::Standard => {
                    assert_eq!(next.unwrap(), ClientUpdate::GenerationChanged);
                    assert_eq!(core.info().generation, LAST_VIEW_GENERATION + 1);
                    assert_eq!(
                        receive_client_control(
                            &mut core,
                            idle,
                            &test_control_header(LAST_VIEW_GENERATION + 1, 0, view),
                            view
                        )
                        .unwrap(),
                        ClientUpdate::Ignored,
                    );
                }
            }
        }
    }

    #[test]
    fn client_view_advance_requires_the_current_owner_and_exact_successor() {
        let mut core = opened_client_core(CAP_VIDEO);
        let initial = core.info();
        let idle = ControlIdle::ViewOnly;
        let notice = |session, generation| Control::GenerationChanged {
            session,
            generation,
        };
        let skipped = notice(initial.session, 3);
        assert!(matches!(
            receive_client_control(
                &mut core,
                idle,
                &test_control_header(1, 1, skipped),
                skipped
            ),
            Err(SessionFailure::Wire(WireError::WrongGeneration))
        ));
        assert_eq!(core.info(), initial);
        let mut standard = opened_client_core(CAP_VIDEO);
        assert_eq!(
            receive_client_control(
                &mut standard,
                ControlIdle::Standard,
                &test_control_header(1, 1, skipped),
                skipped
            )
            .unwrap(),
            ClientUpdate::Ignored
        );
        assert_eq!(standard.info(), initial);
        for (previous, sequence) in [(1, 1), (2, 0)] {
            let foreign = notice([4; 16], previous + 1);
            let next = notice(initial.session, previous + 1);
            let header = test_control_header(previous, sequence, next);
            assert!(matches!(
                receive_client_control(&mut core, idle, &header, foreign),
                Err(SessionFailure::Authority(SessionError::WrongSession))
            ));
            let future = test_control_header(previous + 1, sequence, next);
            assert!(matches!(
                receive_client_control(&mut core, idle, &future, next),
                Err(SessionFailure::Wire(WireError::WrongGeneration))
            ));
            assert_eq!(core.info().generation, previous);
            assert_eq!(
                receive_client_control(&mut core, idle, &header, next).unwrap(),
                ClientUpdate::GenerationChanged
            );
        }
        let mut mixed = opened_client_core(CAP_VIDEO | CAP_INPUT);
        let first = notice(initial.session, 2);
        assert!(matches!(
            receive_client_control(&mut mixed, idle, &test_control_header(1, 1, first), first),
            Err(SessionFailure::Authority(SessionError::CapabilityDenied))
        ));
        assert_eq!(mixed.info().generation, 1);
    }

    #[test]
    fn view_only_addresses_require_two_distinct_private_ipv4_ips_and_a_port() {
        let host = Ipv4Addr::new(192, 168, 1, 2);
        let client = Ipv4Addr::new(192, 168, 1, 3);
        let address = |ip| SocketAddrV4::new(ip, 4433);
        for private in [
            Ipv4Addr::new(10, 0, 0, 1),
            Ipv4Addr::new(172, 16, 0, 1),
            host,
        ] {
            assert!(validate_view_only_addresses(address(private), client).is_ok());
            assert!(validate_view_only_addresses(address(client), private).is_ok());
        }
        for invalid in [
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::BROADCAST,
            Ipv4Addr::new(169, 254, 0, 1),
            Ipv4Addr::new(224, 0, 0, 1),
            Ipv4Addr::new(100, 64, 0, 1),
            Ipv4Addr::new(172, 15, 0, 1),
            Ipv4Addr::new(172, 32, 0, 1),
            Ipv4Addr::new(192, 167, 1, 1),
        ] {
            assert!(matches!(
                validate_view_only_addresses(address(invalid), client),
                Err(SessionFailure::InvalidViewOnlyAddress)
            ));
            assert!(matches!(
                validate_view_only_addresses(address(host), invalid),
                Err(SessionFailure::InvalidViewOnlyAddress)
            ));
        }
        assert!(matches!(
            validate_view_only_addresses(address(host), host),
            Err(SessionFailure::InvalidViewOnlyAddress)
        ));
        assert!(matches!(
            validate_view_only_addresses(SocketAddrV4::new(host, 0), client),
            Err(SessionFailure::InvalidViewOnlyAddress)
        ));
    }

    #[test]
    fn view_only_config_derives_directional_nonzero_instances_and_only_video() {
        let host = Identity::generate(Role::Host).unwrap();
        let client = Identity::generate(Role::Client).unwrap();
        let host_config = view_only_config(&host, &pin(&client));
        let client_config = view_only_config(&client, &pin(&host));
        assert_eq!(host_config.local, client_config.expected_peer);
        assert_eq!(host_config.expected_peer, client_config.local);
        assert_ne!(host_config.local, client_config.local);
        assert_ne!(host_config.local, [0; 16]);
        assert_ne!(client_config.local, [0; 16]);
        assert_eq!(host_config.capabilities, CAP_VIDEO);
        assert_eq!(client_config.capabilities, CAP_VIDEO);
        let known = "00112233445566778899aabbccddeeffffeeddccbbaa99887766554433221100"
            .parse()
            .unwrap();
        assert_eq!(
            instance_from_fingerprint(known),
            [
                0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
                0xee, 0xff
            ]
        );
        let zero = "0000000000000000000000000000000000000000000000000000000000000000"
            .parse()
            .unwrap();
        assert_ne!(instance_from_fingerprint(zero), [0; 16]);
    }

    #[tokio::test(start_paused = true)]
    async fn view_only_pairing_refuses_input_while_test_lease_never_records_a_native_effect() {
        let host_id = Identity::generate(Role::Host).unwrap();
        let client_id = Identity::generate(Role::Client).unwrap();
        let host_pin = pin(&host_id);
        let client_pin = pin(&client_id);
        let session = [3; 16];
        let button = HeldInput::Button(MouseButton::Left);
        let event = InputEvent::Down(button);

        for idle in [ControlIdle::ViewOnly, ControlIdle::Standard] {
            let mut host = view_only_config(&host_id, &client_pin);
            let mut client = view_only_config(&client_id, &host_pin);
            let test_lease = matches!(idle, ControlIdle::Standard);
            if test_lease {
                // Positive control only. Neither viewer nor listener changes mode.
                host.capabilities |= CAP_INPUT;
                client.capabilities |= CAP_INPUT;
            }
            let opening =
                ClientOpening::new(client.local, client.expected_peer, client.capabilities)
                    .unwrap();
            let open = opening.open();
            let mut state = HostState::new(
                HostSession::new(host.local, host.expected_peer, host.capabilities).unwrap(),
            );
            let Admission { token, welcome } = state
                .admit(
                    &test_control_header(OPEN_GENERATION, HANDSHAKE_SEQUENCE, open),
                    open,
                    || Ok(session),
                )
                .unwrap();
            let info = state.authority.info(token).unwrap();
            let state = Mutex::new(state);
            let mut client = opening
                .accept(
                    &test_control_header(INITIAL_GENERATION, HANDSHAKE_SEQUENCE, welcome),
                    welcome,
                )
                .unwrap();
            assert_eq!(client.info(), info);
            let (status, _) = watch::channel(HostStatus {
                info,
                lease_id: None,
                heartbeats: 0,
                last_ignored: None,
            });
            let mut runtime = HostRuntime {
                status,
                clock: Instant::now(),
                deadline: None,
                sequence: SendSequence::new(1),
            };
            let samples = Cell::new(0);
            let mut guard = HostInputGuard::new(|| {
                samples.set(samples.get() + 1);
                true
            });
            // Run the actual host handler with normal encoded control records.
            // The test has no endpoint, native sampler, or native input sink.
            let mut receive = |runtime: &mut HostRuntime, sequence, message| {
                let frame = EncodedControl::new(INITIAL_GENERATION, sequence, message).unwrap();
                let (header, body) = frame.as_slice().split_at(HEADER_LEN);
                let header = checked_control_header(header).unwrap();
                runtime.receive(
                    || state.lock().unwrap(),
                    token,
                    header,
                    decode_control(&header, body).unwrap(),
                    Some(&mut guard),
                )
            };
            assert!(client.input_scope().is_none());
            if test_lease {
                let acquire = client.enter_focus().unwrap();
                let Some(ack @ Control::AcquireAck { lease_id, .. }) =
                    receive(&mut runtime, 0, acquire).unwrap()
                else {
                    panic!("the standard positive control must grant a logical lease");
                };
                assert_eq!(
                    receive_client_control(
                        &mut client,
                        idle,
                        &test_control_header(INITIAL_GENERATION, 1, ack),
                        ack,
                    )
                    .unwrap(),
                    ClientUpdate::Acquired
                );
                assert_eq!(runtime.status.borrow().lease_id, Some(lease_id));
                let scope = client.input_scope().unwrap();
                let down = client.input_message(&scope, event).unwrap();
                assert!(receive(&mut runtime, 1, down).unwrap().is_none());
                assert_eq!(runtime.status.borrow().last_ignored, None);
                let release = client.leave_focus().unwrap();
                assert!(receive(&mut runtime, 2, release).unwrap().is_none());
                assert_eq!(samples.get(), 2);
            } else {
                assert_eq!(info.capabilities, CAP_VIDEO);
                assert_eq!(client.enter_focus(), Err(SessionError::CapabilityDenied));
                // Also verify host refusal independently of the client-side gate.
                for (sequence, message) in [
                    Control::Acquire {
                        session,
                        request_id: 1,
                    },
                    Control::Button {
                        session,
                        lease_id: 1,
                        button: MouseButton::Left,
                        pressed: true,
                    },
                ]
                .into_iter()
                .enumerate()
                {
                    // Require a new denial for each record, not the last diagnostic.
                    runtime
                        .status
                        .send_modify(|value| value.last_ignored = None);
                    assert!(
                        receive(&mut runtime, sequence as u64, message)
                            .unwrap()
                            .is_none()
                    );
                    assert_eq!(
                        runtime.status.borrow().last_ignored,
                        Some(SessionError::CapabilityDenied)
                    );
                }
                assert_eq!(samples.get(), 0);
            }
            assert!(client.input_scope().is_none());
            assert!(runtime.status.borrow().lease_id.is_none());
            assert!(runtime.deadline.is_none());
            let mut state = state.into_inner().unwrap();
            assert!(
                state.cleanup.is_empty(),
                "the probe must not owe native releases"
            );
            state.disconnect_owner(token);
            assert!(
                state.cleanup.is_empty(),
                "retirement must not invent a release"
            );
        }
    }

    // Supply only ordinary encoded bytes in process, in caller-sized chunks.
    // No partial/crafted records are ever sent through a QUIC connection.
    fn chunk(bytes: &mut &[u8], dest: &mut [u8]) -> Poll<Result<usize, quinn::ReadError>> {
        assert!(!dest.is_empty());
        if bytes.is_empty() {
            return Poll::Pending;
        }
        let n = bytes.len().min(dest.len());
        dest[..n].copy_from_slice(&bytes[..n]);
        *bytes = &bytes[n..];
        Poll::Ready(Ok(n))
    }

    fn generation_notice() -> (Control, EncodedControl) {
        let message = Control::GenerationChanged {
            session: [3; 16],
            generation: 2,
        };
        (message, EncodedControl::new(1, 1, message).unwrap())
    }

    #[tokio::test(start_paused = true)]
    async fn shift_receive_known_close_fences_idle_and_partial_cursor() {
        let (_, encoded) = generation_notice();
        let wire = encoded.as_slice();
        let mut cx = Context::from_waker(std::task::Waker::noop());
        for prefix in [None, Some(0), Some(HEADER_LEN + 1)] {
            let mut cursor = ControlRead::new(ControlIdle::Standard);
            let split = prefix.unwrap_or(0);
            if prefix.is_some() {
                let mut bytes = &wire[..split];
                assert!(
                    cursor
                        .poll_observing_close(&mut cx, |_, b| chunk(&mut bytes, b), || Ok(()))
                        .is_pending()
                );
                assert_eq!(cursor.used, split);
                assert!(cursor.deadline.is_some());
            }
            let mut suffix = &wire[split..];
            let got = cursor.poll_observing_close(
                &mut cx,
                |_, b| chunk(&mut suffix, b),
                || {
                    Err(peer_shift_close(
                        retirement_close(None).0,
                        retirement_close(None).1,
                    ))
                },
            );
            assert!(
                matches!(got, Poll::Ready(Err(ref error)) if error.is_peer_normal_close()),
                "known normal peer close must win before reading: {got:?}"
            );
            assert_eq!(suffix, &wire[split..]);
        }
    }

    fn peer_shift_close(code: u32, reason: &'static [u8]) -> SessionFailure {
        ConnectionError::ApplicationClosed(quinn::ApplicationClose {
            error_code: code.into(),
            reason: reason.into(),
        })
        .into()
    }

    #[tokio::test(start_paused = true)]
    async fn shift_receive_rechecks_cursor_deadline_after_open_observation() {
        use std::cell::Cell;

        let (_, encoded) = generation_notice();
        let wire = encoded.as_slice();
        let (normal, reason) = retirement_close(None);
        let mut cx = Context::from_waker(Waker::noop());
        let mut late = Vec::new();
        for split in [0, HEADER_LEN + 1] {
            for observe_close in [false, true] {
                let mut cursor = ControlRead::new(ControlIdle::Standard);
                let mut prefix = &wire[..split];
                assert!(
                    cursor
                        .poll_observing_close(&mut cx, |_, b| chunk(&mut prefix, b), || Ok(()))
                        .is_pending()
                );
                assert_eq!(cursor.used, split);
                assert!(prefix.is_empty());
                let deadline = cursor.deadline.as_ref().unwrap().deadline();
                let observed = Cell::new(0);
                let mut reads = 0;
                let got = cursor.poll_observing_close(
                    &mut cx,
                    |_, _| {
                        reads += 1;
                        Poll::Ready(Err(quinn::ReadError::ConnectionLost(
                            ConnectionError::ApplicationClosed(quinn::ApplicationClose {
                                error_code: normal.into(),
                                reason: reason.into(),
                            }),
                        )))
                    },
                    || {
                        observed.set(observed.get() + 1);
                        if observed.get() == 2 {
                            clock_step(deadline - Instant::now());
                            assert_eq!(Instant::now(), deadline);
                            if observe_close {
                                return Err(peer_shift_close(normal, reason));
                            }
                        }
                        Ok(())
                    },
                );
                assert_eq!(observed.get(), 2);
                assert_eq!(cursor.used, split);
                if observe_close {
                    assert_eq!(reads, 0, "read after captured close");
                    assert!(matches!(got, Poll::Ready(Err(ref e)) if e.is_peer_normal_close()));
                } else if reads != 0 || !matches!(got, Poll::Ready(Err(SessionFailure::Timeout))) {
                    late.push((split, reads, got));
                }
            }
        }
        assert!(late.is_empty(), "late read or wrong terminal: {late:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn shift_receive_keeps_typed_non_normal_closes_and_timeout() {
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let (normal, reason) = retirement_close(None);
        assert!(!SessionFailure::Closed.is_peer_normal_close());
        for (make, description) in [
            (
                || SessionFailure::from(ConnectionError::LocallyClosed),
                "local",
            ),
            (|| ConnectionError::TimedOut.into(), "timeout"),
            (
                || peer_shift_close(FAILED_CLOSE, b"session ended"),
                "application failure",
            ),
            (
                || peer_shift_close(NORMAL_CLOSE, b"other"),
                "wrong normal reason",
            ),
            (
                || peer_shift_close(Reject::Busy as u32, b"session rejected or retired"),
                "rejection",
            ),
        ] as [(fn() -> SessionFailure, &str); 5]
        {
            let mut cursor = ControlRead::new(ControlIdle::Standard);
            let mut reads = 0;
            let result = cursor.poll_observing_close(
                &mut cx,
                |_, _| {
                    reads += 1;
                    Poll::Pending
                },
                || Err(make()),
            );
            let Poll::Ready(Err(error)) = result else {
                panic!("lost {description}: {result:?}")
            };
            assert_eq!(reads, 0, "read after {description}");
            assert_eq!(format!("{error:?}"), format!("{:?}", make()));
            assert!(!error.is_peer_normal_close(), "misclassified {description}");
        }
        assert!(peer_shift_close(normal, reason).is_peer_normal_close());
        let mut cursor = ControlRead::new(ControlIdle::Standard);
        assert!(
            cursor
                .poll_observing_close(&mut cx, |_, _| Poll::Pending, || Ok(()))
                .is_pending()
        );
        tokio::time::advance(CONTROL_IDLE).await;
        let got = cursor.poll_observing_close(
            &mut cx,
            |_, _| panic!("read after idle cutoff"),
            || Ok(()),
        );
        assert!(matches!(got, Poll::Ready(Err(SessionFailure::Timeout))));
    }

    #[tokio::test(start_paused = true)]
    async fn shift_receive_never_relabels_fin_read_or_protocol_error_with_later_close() {
        use std::cell::Cell;
        let normal = || {
            let (code, reason) = retirement_close(None);
            peer_shift_close(code, reason)
        };
        let mut cx = Context::from_waker(std::task::Waker::noop());
        for case in 0..3 {
            let mut cursor = ControlRead::new(ControlIdle::Standard);
            let seen = Cell::new(false);
            let (_, encoded) = generation_notice();
            let mut malformed = encoded.as_slice().to_vec();
            malformed[0] ^= 0xff;
            let mut bytes = malformed.as_slice();
            let got = cursor.poll_observing_close(
                &mut cx,
                |_, buf| match case {
                    0 => {
                        seen.set(true);
                        Poll::Ready(Ok(0))
                    }
                    1 => {
                        seen.set(true);
                        Poll::Ready(Err(quinn::ReadError::Reset(19u32.into())))
                    }
                    _ => {
                        let result = chunk(&mut bytes, buf);
                        if bytes.len() == malformed.len() - HEADER_LEN {
                            seen.set(true);
                        }
                        result
                    }
                },
                || if seen.get() { Err(normal()) } else { Ok(()) },
            );
            assert!(seen.get());
            assert!(
                match got {
                    Poll::Ready(Err(SessionFailure::EndOfControl)) => case == 0,
                    Poll::Ready(Err(SessionFailure::Read(quinn::ReadError::Reset(code)))) =>
                        case == 1 && code.into_inner() == 19,
                    Poll::Ready(Err(SessionFailure::Rejected(Reject::Version))) => case == 2,
                    _ => false,
                },
                "earlier failure was not preserved: {got:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn shift_receive_fences_close_during_record_without_discarding_live_progress() {
        use std::cell::Cell;
        let normal = || {
            let (code, reason) = retirement_close(None);
            peer_shift_close(code, reason)
        };
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let (expected, encoded) = generation_notice();
        let wire = encoded.as_slice();
        for close_at in [Some(1), Some(wire.len()), None] {
            let mut cursor = ControlRead::new(ControlIdle::Standard);
            let mut prefix = &wire[..1];
            let mut suffix = &wire[1..];
            let consumed = Cell::new(0);
            let observe = || {
                if close_at == Some(consumed.get()) {
                    Err(normal())
                } else {
                    Ok(())
                }
            };
            let first = cursor.poll_observing_close(
                &mut cx,
                |_, buf| {
                    let step = chunk(&mut prefix, buf);
                    consumed.set(1 - prefix.len());
                    step
                },
                observe,
            );
            if close_at == Some(1) {
                assert!(
                    matches!(first, Poll::Ready(Err(ref e)) if e.is_peer_normal_close()),
                    "close did not fence the next sub-read: {first:?}"
                );
                continue;
            }
            assert!(first.is_pending());
            assert_eq!(cursor.used, 1);
            let got = cursor.poll_observing_close(
                &mut cx,
                |_, buf| {
                    let step = chunk(&mut suffix, buf);
                    consumed.set(wire.len() - suffix.len());
                    step
                },
                observe,
            );
            if close_at.is_some() {
                assert!(
                    matches!(got, Poll::Ready(Err(ref e)) if e.is_peer_normal_close()),
                    "decoded frame escaped pre-apply observation: {got:?}"
                );
            } else {
                assert!(matches!(got, Poll::Ready(Ok((h, c))) if h.sequence == 1 && c == expected));
                assert!(
                    cursor
                        .poll_observing_close(&mut cx, |_, _| Poll::Pending, || Ok(()))
                        .is_pending()
                );
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn view_only_host_control_wait_survives_a_silent_trial_and_still_expires() {
        let trial = Duration::from_secs(60);
        let first = || async {
            sleep(trial).await;
            Ok(Some(1))
        };
        assert!(matches!(
            read_first(ControlIdle::Standard, first()).await,
            Err(SessionFailure::Timeout)
        ));
        read_first(ControlIdle::ViewOnly, first()).await.unwrap();
        let start = Instant::now();
        assert!(matches!(
            read_first(ControlIdle::ViewOnly, pending()).await,
            Err(SessionFailure::Timeout)
        ));
        assert_eq!(start.elapsed(), Duration::from_secs(90));
    }

    #[tokio::test(start_paused = true)]
    async fn interactive_control_allows_closed_lid_trial_but_preserves_its_idle_cutoff() {
        read_first(ControlIdle::Interactive, async {
            sleep(Duration::from_secs(720)).await;
            Ok(Some(1))
        })
        .await
        .unwrap();
        for (idle, seconds) in [(ControlIdle::Interactive, 750), (ControlIdle::InputLab, 90)] {
            let start = Instant::now();
            assert!(matches!(
                read_first(idle, pending()).await,
                Err(SessionFailure::Timeout)
            ));
            assert_eq!(start.elapsed(), Duration::from_secs(seconds));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn view_client_cursor_extends_idle_but_not_started_record_budget() {
        let (_, encoded) = generation_notice();
        let bytes = encoded.as_slice();
        let mut cx = Context::from_waker(std::task::Waker::noop());
        for (idle, seconds) in [(ControlIdle::ViewOnly, 60), (ControlIdle::Interactive, 720)] {
            for (split, remaining) in [(0, Duration::from_secs(30)), (3, IO_LIMIT)] {
                let mut cursor = ControlRead::new(idle);
                let mut feed =
                    |mut chunk_bytes| cursor.poll(&mut cx, |_, dest| chunk(&mut chunk_bytes, dest));
                assert!(feed(&[][..]).is_pending());
                tokio::time::advance(Duration::from_secs(seconds)).await;
                assert!(feed(&bytes[..split]).is_pending());
                tokio::time::advance(remaining).await;
                assert!(matches!(
                    feed(&bytes[split..]),
                    Poll::Ready(Err(SessionFailure::Timeout))
                ));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn control_cursor_resumes_header_and_body_and_delivers_only_once() {
        let (expected, encoded) = generation_notice();
        let mut read = ControlRead::new(ControlIdle::Standard);
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let mut feed = |mut bytes| read.poll(&mut cx, |_, dest| chunk(&mut bytes, dest));
        let bytes = encoded.as_slice();
        assert!(feed(&[][..]).is_pending());
        tokio::time::advance(CONTROL_IDLE - Duration::from_secs(1)).await;
        assert!(feed(&bytes[..3]).is_pending());
        tokio::time::advance(Duration::from_millis(1500)).await;
        assert!(feed(&bytes[3..HEADER_LEN + 3]).is_pending());
        tokio::time::advance(Duration::from_millis(499)).await;
        let Poll::Ready(Ok((header, control))) = feed(&bytes[HEADER_LEN + 3..]) else {
            panic!("one complete framed record before the frame deadline");
        };
        assert_eq!(header.sequence, 1);
        assert_eq!(control, expected);
        assert!(
            feed(&[][..]).is_pending(),
            "no duplicate record from the cursor"
        );
        let other = EncodedControl::new(1, 2, expected).unwrap();
        assert!(
            matches!(feed(other.as_slice()), Poll::Ready(Ok((header, message)))
            if header.sequence == 2 && message == expected)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn control_cursor_never_reads_ready_suffix_at_idle_or_frame_deadline() {
        let (_, encoded) = generation_notice();
        let bytes = encoded.as_slice();
        let mut cx = Context::from_waker(std::task::Waker::noop());
        for (split, budget) in [(HEADER_LEN + 3, IO_LIMIT), (0, CONTROL_IDLE)] {
            let mut read = ControlRead::new(ControlIdle::Standard);
            let mut prefix = &bytes[..split];
            assert!(
                read.poll(&mut cx, |_, dest| chunk(&mut prefix, dest))
                    .is_pending()
            );
            tokio::time::advance(budget / 2).await;
            let progressed = split + usize::from(split != 0);
            let mut middle = &bytes[split..progressed];
            assert!(
                read.poll(&mut cx, |_, dest| chunk(&mut middle, dest))
                    .is_pending()
            );
            assert!(middle.is_empty());
            tokio::time::advance(budget / 2).await;
            let mut suffix = &bytes[progressed..];
            let result = read.poll(&mut cx, |_, dest| chunk(&mut suffix, dest));
            assert!(
                matches!(result, Poll::Ready(Err(SessionFailure::Timeout))),
                "{result:?}"
            );
            assert_eq!(suffix, &bytes[progressed..], "expiry precedes another read");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn control_cursor_timer_wakes_without_read_progress() {
        let mut read = ControlRead::new(ControlIdle::Standard);
        let start = Instant::now();
        let watchdog = CONTROL_IDLE + Duration::from_secs(1);
        let result = timeout(watchdog, poll_fn(|cx| read.poll(cx, |_, _| Poll::Pending))).await;
        assert!(matches!(result, Ok(Err(SessionFailure::Timeout))));
        // Tokio's outer timeout polls work first; elapsed time makes sure
        // its later wake did not manufacture a passing timeout here.
        assert!(start.elapsed() >= CONTROL_IDLE && start.elapsed() < watchdog);
    }

    #[tokio::test(start_paused = true)]
    async fn legacy_receive_video_cancellation_and_owner_drop_revoke_only_as_required() {
        for cancel_partial in [false, true] {
            let lab = InputLab::new_video().unwrap();
            let (host, client) = lab.pair().await.unwrap();
            assert_legacy_receive_retirement(&host, client, DataKind::Video, cancel_partial).await;
            drop(host);
            lab.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn legacy_receive_loopback_bulk_cancellation_and_owner_drop_revoke_only_as_required() {
        for cancel_partial in [false, true] {
            let host_id = Identity::generate(Role::Host).unwrap();
            let client_id = Identity::generate(Role::Client).unwrap();
            let config = |local, expected_peer| SessionConfig {
                local: [local; 16],
                expected_peer: [expected_peer; 16],
                capabilities: CAP_BULK,
            };
            let listener =
                SessionListener::bind_loopback(&host_id, &pin(&client_id), config(1, 2)).unwrap();
            let host_pin = pin(&host_id);
            let (host, client) = tokio::try_join!(
                listener.accept(),
                ClientConnection::connect(
                    listener.local_addr().unwrap(),
                    &client_id,
                    &host_pin,
                    config(2, 1),
                ),
            )
            .unwrap();
            assert_legacy_receive_retirement(&host, client, DataKind::Bulk, cancel_partial).await;
            drop(host);
            listener.shutdown().await.unwrap();
        }
    }

    async fn assert_legacy_receive_retirement(
        host: &HostConnection<'_>,
        mut client: ClientConnection,
        kind: DataKind,
        cancel_partial: bool,
    ) {
        let data = client.data();
        let host_data = host.data();
        let authority = client.presentation_authority();
        let (sender, receiver) = match kind {
            DataKind::Video => (&host_data, &data),
            DataKind::Bulk => (&data, &host_data),
        };
        let (writer, reader) = tokio::try_join!(sender.open(kind), receiver.accept()).unwrap();
        assert!(authority.current_scope().is_some());
        assert!(!data.is_drained());

        // This idle async receive is canceled by dropping the future.
        async fn cancel_pending(client: &mut ClientConnection) {
            let mut receive = std::pin::pin!(client.receive());
            poll_fn(|cx| {
                assert!(receive.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
        }
        cancel_pending(&mut client).await;
        assert!(authority.current_scope().is_some());
        assert!(client.control.as_ref().unwrap().read.deadline.is_none());
        poll_fn(|cx| {
            assert!(client.poll_receive(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        let deadline = client
            .control
            .as_ref()
            .unwrap()
            .read
            .deadline
            .as_ref()
            .unwrap()
            .deadline();
        cancel_pending(&mut client).await;
        assert_eq!(
            client
                .control
                .as_ref()
                .unwrap()
                .read
                .deadline
                .as_ref()
                .unwrap()
                .deadline(),
            deadline,
            "an async caller did not reset the already pending scheduler read",
        );

        if cancel_partial {
            // Feed progress only to the owner's cursor, not the socket.
            // The old async API joins it and must retire on cancellation.
            let (_, encoded) = generation_notice();
            let mut prefix = &encoded.as_slice()[..3];
            let read = &mut client.control.as_mut().unwrap().read;
            let mut cx = Context::from_waker(std::task::Waker::noop());
            assert!(
                read.poll(&mut cx, |_, dest| chunk(&mut prefix, dest))
                    .is_pending()
            );
            assert!(prefix.is_empty());
            cancel_pending(&mut client).await;
            assert!(matches!(
                client.receive().await,
                Err(SessionFailure::Closed)
            ));
            assert!(data.is_drained());
            client.shutdown().await.unwrap();
        } else {
            drop(client); // Live owner with a positively pending scheduler read.
        }
        assert!(data.is_drained());
        assert!(authority.current_scope().is_none());
        if kind == DataKind::Video {
            let reason = timeout(IO_LIMIT, host.owner.link.0.closed()).await.unwrap();
            let ConnectionError::ApplicationClosed(close) = reason else {
                panic!("expected the client's close, got {reason:?}");
            };
            let (code, message) = if cancel_partial {
                (FAILED_CLOSE, &b"control frame interrupted"[..])
            } else {
                (NORMAL_CLOSE, &b"session ended"[..])
            };
            assert_eq!(close.error_code, code.into());
            assert_eq!(close.reason, message);
        }
        drop((writer, reader)); // Neither retained handle kept resources alive.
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
            .receive(
                || host.owner.listener.state(),
                host.owner.token(),
                frame(0, acquire),
                acquire,
                None::<&mut HostInputGuard<fn() -> bool>>,
            )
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
        let mut released = Vec::new();
        listener
            .release_cleanup(|entry| {
                released.push(entry);
                Ok::<_, ()>(())
            })
            .unwrap();
        assert_eq!(released, [input]);
        listener
            .release_cleanup(|_| -> Result<(), ()> { panic!("no release is owed") })
            .unwrap();
        assert!(status.changed().await.is_err());
        drop(client);
    }

    #[tokio::test(start_paused = true)]
    async fn review_empty_retirement_is_exact_and_single_claim() {
        for down in [false, true] {
            let mut host = ReceiptHost::new(CAP_INPUT);
            let mut foreign = ReceiptHost::new(CAP_INPUT);
            let (receipt, request, _) = KeyTrialRun::for_owned_key(RECEIPT_KEY);
            let (never, _unused, _) = KeyTrialRun::for_owned_key(RECEIPT_KEY);
            let unexpected = |_| -> KeyUpAttempt<()> { panic!("empty drain must not call up") };
            assert_eq!(
                host.state
                    .get_mut()
                    .unwrap()
                    .attempt_key_release(&never, unexpected)
                    .map(|x| matches!(x, KeyReleaseAttempt::NoEffectOwed)),
                Err(KeyCleanupError::NotRetired)
            );
            host.state
                .get_mut()
                .unwrap()
                .bind_key_trial(host.token, &request.0)
                .unwrap();
            if down {
                let mut guard = HostInputGuard::new(|| true);
                let mut trial = receipt_trial(|_| KeyDownEffect::NoEffect);
                trial.record = Some(request.0.clone());
                host.acquire(&mut guard);
                let frame = host.input(InputEvent::Down(RECEIPT_HELD));
                assert!(matches!(
                    host.receive(INITIAL_GENERATION, 1, frame, Some(&mut guard), &mut trial),
                    Ok(HostFrame::End(KeyTrialEnd::DownNotRecorded))
                ));
                assert!(matches!(
                    receipt.accounting(),
                    Some(KeyDownAccounting::NoEffect)
                ));
            } else {
                assert!(receipt.accounting().is_none());
            }
            // A terminal and an empty ledger are not themselves retirement.
            assert!(request.0.terminal.set(Ok(KeyTrialEnd::LocalStop)).is_ok());
            assert_eq!(
                host.state
                    .get_mut()
                    .unwrap()
                    .attempt_key_release(&receipt, unexpected)
                    .map(|x| matches!(x, KeyReleaseAttempt::NoEffectOwed)),
                Err(KeyCleanupError::NotRetired)
            );
            let alien = retire_key_trial(&mut foreign);
            let owner = retire_key_trial(&mut host);
            assert!(!alien.has_debt() && !owner.has_debt());
            assert_eq!(
                alien
                    .attempt_key_release(&receipt, unexpected)
                    .map(|x| matches!(x, KeyReleaseAttempt::NoEffectOwed)),
                Err(KeyCleanupError::WrongTrial)
            );
            // Move the owner: receipt identity cannot depend on its address.
            let mut moved = host.state.into_inner().unwrap();
            assert_eq!(
                moved
                    .attempt_key_release(&receipt, unexpected)
                    .map(|x| matches!(x, KeyReleaseAttempt::NoEffectOwed)),
                Ok(true)
            );
            assert_eq!(
                moved
                    .attempt_key_release(&receipt, unexpected)
                    .map(|x| matches!(x, KeyReleaseAttempt::NoEffectOwed)),
                Err(KeyCleanupError::Spent)
            );
            assert!(!moved.has_debt());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn review_retired_empty_receipt_does_not_qualify_a_live_replacement() {
        let mut host = ReceiptHost::new(CAP_INPUT);
        let (receipt, request, _) = KeyTrialRun::for_owned_key(RECEIPT_KEY);
        host.state
            .get_mut()
            .unwrap()
            .bind_key_trial(host.token, &request.0)
            .unwrap();
        let open = host.open;
        let state = retire_key_trial(&mut host);
        assert!(!state.has_debt());
        let replacement = state.admit(&open.0, open.1, || Ok([3; 16])).unwrap();
        assert!(request.0.terminal.set(Ok(KeyTrialEnd::LocalStop)).is_ok());
        assert_eq!(
            state
                .attempt_key_release(&receipt, |_| -> KeyUpAttempt<()> { panic!("stale drain") })
                .map(|_| ()),
            Err(KeyCleanupError::WrongTrial)
        );
        assert!(state.authority.info(replacement.token).is_ok());
    }

    #[tokio::test]
    async fn review_retains_terminal_before_owned_future_destructors() {
        struct DropBomb(&'static str);
        impl Drop for DropBomb {
            fn drop(&mut self) {
                panic!("{}", self.0);
            }
        }
        for stop_wins in [false, true] {
            let (receipt, request, _) = KeyTrialRun::for_owned_key(RECEIPT_KEY);
            let bomb = DropBomb("later drop");
            let end = if stop_wins {
                KeyTrialEnd::LocalStop
            } else {
                KeyTrialEnd::MatchingUp
            };
            let stop = poll_fn(|_| {
                if stop_wins {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            });
            let drive = poll_fn(move |_| {
                let _keep = &bomb;
                assert!(
                    !stop_wins,
                    "ordinary control must not be repolled after the stop"
                );
                Poll::Ready(Ok(Some(end)))
            });
            assert!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut run =
                        std::pin::pin!(retain_key_trial_terminal(&request.0, stop, drive, || None));
                    let _ = run.as_mut().poll(&mut Context::from_waker(Waker::noop()));
                }))
                .is_err()
            );
            assert!(matches!(receipt.terminal(), Some(Ok(actual)) if *actual == end));
        }
        for poll in [false, true] {
            let (receipt, request, _) = KeyTrialRun::for_owned_key(RECEIPT_KEY);
            let mut run = Box::pin(retain_key_trial_terminal(
                &request.0,
                pending(),
                pending(),
                || None,
            ));
            if poll {
                assert!(
                    run.as_mut()
                        .poll(&mut Context::from_waker(Waker::noop()))
                        .is_pending()
                );
            }
            drop(run);
            assert!(receipt.terminal().is_none());
            assert!(receipt.accounting().is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn review_trial_watch_wakes_after_exact_state_unlock() {
        struct CheckLock {
            state: Arc<Mutex<HostState>>,
            wakes: Mutex<Vec<bool>>,
        }
        impl std::task::Wake for CheckLock {
            fn wake(self: Arc<Self>) {
                self.wake_by_ref();
            }
            fn wake_by_ref(self: &Arc<Self>) {
                let unlocked = self.state.try_lock().is_ok();
                self.wakes.lock().unwrap().push(unlocked);
            }
        }
        for watchdog in [false, true] {
            let ReceiptHost {
                state,
                mut runtime,
                token,
                mut client,
                ..
            } = ReceiptHost::new(CAP_INPUT);
            let state = Arc::new(state);
            let probe = Arc::new(CheckLock {
                state: state.clone(),
                wakes: Mutex::new(Vec::new()),
            });
            let waker = Waker::from(probe.clone());
            let mut cx = Context::from_waker(&waker);
            let mut rx = runtime.status.subscribe();
            let mut guard = HostInputGuard::new(|| true);
            let mut trial = receipt_trial(|_| panic!("watch fixture has no down"));
            let info = client.info();
            let acquire = client.enter_focus().unwrap();
            let mut waiting = Box::pin(rx.changed());
            assert!(waiting.as_mut().poll(&mut cx).is_pending());
            let HostFrame::Next(Some(ack)) = runtime
                .receive_trial_turn(
                    || state.lock().unwrap(),
                    token,
                    receipt_record(INITIAL_GENERATION, 0, acquire),
                    &mut guard,
                    &mut trial,
                    || None,
                )
                .unwrap()
            else {
                panic!("grant")
            };
            assert_eq!(
                ack,
                Control::AcquireAck {
                    session: info.session,
                    request_id: 1,
                    lease_id: 1
                }
            );
            assert!(matches!(
                waiting.as_mut().poll(&mut cx),
                Poll::Ready(Ok(()))
            ));
            drop(waiting);
            let status = *rx.borrow_and_update();
            assert_eq!(
                (
                    status.info,
                    status.lease_id,
                    status.heartbeats,
                    status.last_ignored
                ),
                (info, Some(1), 0, None)
            );
            let mut waiting = Box::pin(rx.changed());
            assert!(waiting.as_mut().poll(&mut cx).is_pending());
            assert!(matches!(
                runtime
                    .receive_trial_turn(
                        || state.lock().unwrap(),
                        token,
                        receipt_record(
                            INITIAL_GENERATION,
                            1,
                            Control::Heartbeat {
                                session: info.session,
                                lease_id: 1
                            }
                        ),
                        &mut guard,
                        &mut trial,
                        || None
                    )
                    .unwrap(),
                HostFrame::Next(None)
            ));
            assert!(matches!(
                waiting.as_mut().poll(&mut cx),
                Poll::Ready(Ok(()))
            ));
            drop(waiting);
            let status = *rx.borrow_and_update();
            assert_eq!(
                (
                    status.info,
                    status.lease_id,
                    status.heartbeats,
                    status.last_ignored
                ),
                (info, Some(1), 1, None)
            );
            let mut waiting = Box::pin(rx.changed());
            assert!(waiting.as_mut().poll(&mut cx).is_pending());
            if watchdog {
                tokio::time::advance(Duration::from_millis(LEASE_TIMEOUT_MS)).await;
                runtime.watchdog(state.lock().unwrap(), token).unwrap();
            } else {
                assert!(matches!(
                    runtime
                        .receive_trial_turn(
                            || state.lock().unwrap(),
                            token,
                            receipt_record(
                                INITIAL_GENERATION,
                                2,
                                Control::Release {
                                    session: info.session,
                                    lease_id: 1
                                }
                            ),
                            &mut guard,
                            &mut trial,
                            || None
                        )
                        .unwrap(),
                    HostFrame::End(KeyTrialEnd::OrderedRelease)
                ));
            }
            assert!(matches!(
                waiting.as_mut().poll(&mut cx),
                Poll::Ready(Ok(()))
            ));
            drop(waiting);
            let status = *rx.borrow_and_update();
            assert_eq!(
                (
                    status.info,
                    status.lease_id,
                    status.heartbeats,
                    status.last_ignored
                ),
                (info, None, 1, None)
            );
            assert!(runtime.deadline.is_none());
            assert_eq!(*probe.wakes.lock().unwrap(), [true, true, true]);
        }
    }
    // Inline fixture invokes the same in-process admission/Down accounting as the driver.
    fn confirm_fixture(
        down: Option<KeyDownEffect>,
    ) -> (ReceiptHost, KeyTrialReceipt, KeyReleaseAttestor) {
        confirm_fixture_for(RECEIPT_KEY, down)
    }

    fn confirm_fixture_for(
        key: Key,
        down: Option<KeyDownEffect>,
    ) -> (ReceiptHost, KeyTrialReceipt, KeyReleaseAttestor) {
        let mut host = ReceiptHost::new(CAP_INPUT);
        host.acquire_trial();
        let (receipt, request, owner) = KeyTrialRun::for_owned_key(key);
        host.state
            .get_mut()
            .unwrap()
            .bind_key_trial(host.token, &request.0)
            .unwrap();
        if let Some(down) = down {
            let mut trial = KeyReceiptTrial {
                key,
                record: Some(request.0),
                ..receipt_trial(|_| down)
            };
            let frame = host.input(InputEvent::Down(HeldInput::Key(key)));
            host.receive(
                INITIAL_GENERATION,
                1,
                frame,
                Some(&mut HostInputGuard::new(|| true)),
                &mut trial,
            )
            .unwrap();
        }
        (host, receipt, owner)
    }

    #[tokio::test(start_paused = true)]
    async fn confirm_once_accepted_does_not_clear_debt() {
        let (mut host, receipt, owner) = confirm_fixture(Some(KeyDownEffect::Inserted));
        let open = host.open;
        let token = host.token;
        assert!(matches!(
            host.state
                .get_mut()
                .unwrap()
                .attempt_key_release(&receipt, |_| -> KeyUpAttempt<()> {
                    panic!("up while live")
                }),
            Err(KeyCleanupError::NotRetired)
        ));
        let state = retire_key_trial(&mut host);
        let mut trace = Vec::new();
        let attempt = state.attempt_key_release(&receipt, |key| {
            assert_eq!(key, RECEIPT_KEY);
            trace.push("attempt");
            KeyUpAttempt::<()>::Accepted
        });
        assert!(state.has_debt(), "insertion alone lost custody");
        let Ok(KeyReleaseAttempt::Pending(pending)) = attempt else {
            panic!("missing exact pending capability")
        };
        let mut moved = host.state.into_inner().unwrap();
        assert!(matches!(
            moved.admit(&open.0, open.1, || panic!(
                "readmission while awaiting evidence"
            )),
            Err(SessionFailure::Rejected(Reject::Busy))
        ));
        assert!(matches!(
            moved.attempt_key_release(&receipt, |_| -> KeyUpAttempt<()> { panic!("second up") }),
            Err(KeyCleanupError::Spent)
        ));
        trace.push("observed owned delivery");
        let delivery = owner.attest_delivery(pending).unwrap(); // qualified delivery double
        assert!(moved.has_debt(), "attestation alone is not settlement");
        assert_eq!(moved.confirm_key_release(delivery), Ok(()));
        trace.push("settled");
        assert_eq!(trace, ["attempt", "observed owned delivery", "settled"]);
        assert!(!moved.has_debt());
        assert_ne!(
            moved.admit(&open.0, open.1, || Ok([3; 16])).unwrap().token,
            token
        );
    }

    #[tokio::test(start_paused = true)]
    async fn confirm_once_foreign_or_dropped_claim_cannot_settle() {
        for mode in 0..4 {
            let (mut host, receipt, owner) = confirm_fixture(Some(KeyDownEffect::Inserted));
            let (mut alien, wrong, wrong_owner) = confirm_fixture(Some(KeyDownEffect::Inserted));
            assert_eq!(host.token, alien.token, "colliding admission token fixture");
            let open = host.open;
            let state = retire_key_trial(&mut host);
            let replacement = retire_key_trial(&mut alien);
            assert!(matches!(
                state.attempt_key_release(&wrong, |_| -> KeyUpAttempt<()> {
                    panic!("foreign trial")
                }),
                Err(KeyCleanupError::WrongTrial)
            ));
            let Ok(KeyReleaseAttempt::Pending(pending)) =
                state.attempt_key_release(&receipt, |_| KeyUpAttempt::<()>::Accepted)
            else {
                panic!("accepted requires pending")
            };
            match mode {
                0 => {
                    let _abandoned_claim = pending;
                }
                1 => {
                    let _abandoned_delivery = owner.attest_delivery(pending).unwrap();
                }
                2 => {
                    assert!(matches!(
                        wrong_owner.attest_delivery(pending),
                        Err(KeyReleaseConfirmError::WrongAttestor)
                    ));
                }
                _ => {
                    let Ok(KeyReleaseAttempt::Pending(_wrong_pending)) =
                        replacement.attempt_key_release(&wrong, |_| KeyUpAttempt::<()>::Accepted)
                    else {
                        panic!("foreign accepted requires pending")
                    };
                    let delivery = owner.attest_delivery(pending).unwrap();
                    assert_eq!(
                        replacement.confirm_key_release(delivery),
                        Err(KeyReleaseConfirmError::WrongClaim)
                    );
                }
            }
            assert!(replacement.has_debt());
            assert!(state.has_debt());
            assert!(matches!(
                state.admit(&open.0, open.1, || panic!("claim loss is not recovery")),
                Err(SessionFailure::Rejected(Reject::Busy))
            ));
            assert!(matches!(
                state.attempt_key_release(&receipt, |_| -> KeyUpAttempt<()> {
                    panic!("lost claim replay")
                }),
                Err(KeyCleanupError::Spent)
            ));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn confirm_once_empty_uncertain_refused_and_unwound_never_yield_pending() {
        for effect in [
            None,
            Some(KeyDownEffect::NoEffect),
            Some(KeyDownEffect::Uncertain),
            Some(KeyDownEffect::Inserted),
        ] {
            for mode in 0..3 {
                let (mut host, receipt, _) = confirm_fixture(effect);
                let open = host.open;
                let state = retire_key_trial(&mut host);
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    state.attempt_key_release(&receipt, |_| {
                        assert_eq!(effect, Some(KeyDownEffect::Inserted));
                        match mode {
                            0 => KeyUpAttempt::Refused("refusal"),
                            1 => KeyUpAttempt::Uncertain("unknown"),
                            _ => panic!("attempt interrupted"),
                        }
                    })
                }));
                match (effect, mode) {
                    (None | Some(KeyDownEffect::NoEffect), _) => {
                        assert!(matches!(result, Ok(Ok(KeyReleaseAttempt::NoEffectOwed))))
                    }
                    (Some(KeyDownEffect::Uncertain), _) => {
                        assert!(matches!(result, Ok(Err(KeyCleanupError::Unresolved))))
                    }
                    (_, 0) => assert!(matches!(
                        result,
                        Ok(Err(KeyCleanupError::UpRefused("refusal")))
                    )),
                    (_, 1) => assert!(matches!(
                        result,
                        Ok(Err(KeyCleanupError::UpUncertain("unknown")))
                    )),
                    _ => assert_eq!(
                        result.err().unwrap().downcast_ref::<&str>(),
                        Some(&"attempt interrupted")
                    ),
                }
                assert!(matches!(
                    state
                        .attempt_key_release(&receipt, |_| -> KeyUpAttempt<()> { panic!("retry") }),
                    Err(KeyCleanupError::Spent)
                ));
                if matches!(effect, None | Some(KeyDownEffect::NoEffect)) {
                    let successor = state.admit(&open.0, open.1, || Ok([5; 16])).unwrap();
                    assert!(matches!(
                        state.attempt_key_release(&receipt, |_| -> KeyUpAttempt<()> {
                            panic!("stale")
                        }),
                        Err(KeyCleanupError::WrongTrial)
                    ));
                    assert!(state.authority.info(successor.token).is_ok());
                } else {
                    assert!(matches!(
                        state.admit(&open.0, open.1, || panic!("unsafe readmission")),
                        Err(SessionFailure::Rejected(Reject::Busy))
                    ));
                }
            }
        }
    }
}
