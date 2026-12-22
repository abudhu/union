//! Explicit, in-process input receiver. Its only effect is the current state of
//! a logical desktop. Never call native code or wake consumers under host lock.
use super::*;
use std::collections::BTreeSet;
use union_core::session::InputPermit;

// A script cannot make an authenticated test endpoint accumulate an unbounded
// pressed ledger. Repeated keydowns count as events but owe just one release.
const MAX_HELD: usize = 64;

/// Logical receiver state, not a claim about the Windows input queue.
/// No history of text or released keys is retained.
#[derive(Clone, Default)]
pub struct InputSnapshot {
    pub pointer: Option<(i32, i32)>,
    pub last_button_position: Option<(i32, i32)>,
    pub events: u64,
    pub text_scalars: u64,
    /// Cumulative horizontal and vertical motion in 1/120-notch units.
    pub wheel: (i64, i64),
    pub presses: u64,
    pub releases: u64,
    pub cleanup_releases: u64,
    /// Last accepted Release, never inferred from timeout or other cleanup.
    pub last_release: Option<(SessionInfo, u64)>,
    held: BTreeSet<HeldInput>,
}

impl InputSnapshot {
    pub fn is_held(&self, input: HeldInput) -> bool {
        self.held.contains(&input)
    }

    pub fn held_count(&self) -> usize {
        self.held.len()
    }
}

/// Shares only a read-only snapshot API, never authority to send events.
#[derive(Clone, Default)]
pub struct InputObserver(Arc<Mutex<InputSnapshot>>);

impl InputObserver {
    pub fn snapshot(&self) -> InputSnapshot {
        self.0.lock().expect("logical receiver").clone()
    }

    pub(super) fn apply(&self, permit: InputPermit<'_>) -> Result<(), SessionFailure> {
        let mut state = self.0.lock().expect("logical receiver");
        let event = permit.event();
        if let InputEvent::Down(input) = event
            && state.held.len() == MAX_HELD
            && !state.is_held(input)
        {
            return Err(SessionError::InputBusy.into());
        }
        // The sink and the lease ledger share one synchronous owner turn.
        // This updates logical state only, never an OS key or button.
        match event {
            InputEvent::Paste(_) => return Err(SessionError::CapabilityDenied.into()),
            InputEvent::Pointer { x, y } => state.pointer = Some((x, y)),
            InputEvent::Text(_) => state.text_scalars += 1,
            InputEvent::Wheel { dx, dy } => {
                state.wheel = (
                    state.wheel.0.saturating_add(i64::from(dx)),
                    state.wheel.1.saturating_add(i64::from(dy)),
                );
            }
            InputEvent::Down(input) => {
                if matches!(input, HeldInput::Button(_)) {
                    state.last_button_position = state.pointer;
                }
                if state.held.insert(input) {
                    state.presses += 1;
                }
            }
            InputEvent::Up(input) => {
                if state.held.remove(&input) {
                    state.releases += 1;
                }
            }
        }
        state.events += 1;
        permit.record_injected().map_err(SessionError::Lease)?;
        Ok(())
    }

    pub(super) fn release(
        &self,
        cleanup: Vec<HeldInput>,
        ordered_release: Option<(SessionInfo, u64)>,
    ) {
        let mut state = self.0.lock().expect("logical receiver");
        for input in cleanup {
            if state.held.remove(&input) {
                state.cleanup_releases += 1;
            }
        }
        debug_assert!(state.held.is_empty());
        state.last_release = ordered_release;
    }
}

/// Owned, non-injecting receiver for exactly one input exercise.
#[derive(Default)]
pub struct LogicalDesktop {
    observer: InputObserver,
    attached: bool,
}

impl LogicalDesktop {
    pub fn observer(&self) -> InputObserver {
        self.observer.clone()
    }

    pub(super) fn attach(&mut self) -> Result<InputObserver, SessionFailure> {
        // An old observer must never become a window into a new session.
        if self.attached {
            return Err(SessionError::InputBusy.into());
        }
        self.attached = true;
        Ok(self.observer())
    }
}

impl HostConnection<'_> {
    /// Consume an isolated input-lab admission only. While a lease is live,
    /// a failed eligibility observation retires the session. Authority loss,
    /// owner drop and cancellation use the same synchronous cleanup path.
    pub async fn run_logical(
        mut self,
        desktop: &mut LogicalDesktop,
        stop: impl Future<Output = ()>,
        eligible: impl FnMut() -> bool,
    ) -> Result<HostRunOutcome, SessionFailure> {
        if !matches!(self.owner.listener.control_idle, ControlIdle::InputLab)
            || self.info().capabilities != (CAP_VIDEO | CAP_INPUT)
        {
            return Err(SessionError::CapabilityDenied.into());
        }
        self.owner.listener.state().logical = Some(desktop.attach()?);
        let connection = self.owner.link.0.clone();
        let result = drive_until_guarded_stop(
            stop,
            self.drive_with_guard(false, pending(), Some(HostInputGuard::new(eligible))),
            || connection.close_reason(),
        )
        .await;
        self.retire(result.as_ref().err());
        result
    }
}
