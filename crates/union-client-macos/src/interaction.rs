//! Single-owner interaction with a local logical desktop or paired viewer.
//! The producer and driver never retain a native app or an activation callback.

use std::{cell::RefCell, rc::Rc, time::Duration};
use tokio::{sync::Notify, time::Instant};
use union_core::{
    focus::{LocalFocus, LocalFocusEpisode},
    lease::LEASE_TIMEOUT_MS,
    session::InputEvent,
    video::VideoScope,
    wire::PasteStamp,
};

use union_net::{ClientConnection, PresentationAuthority, SessionFailure};

mod driver;
pub use driver::Driver;
pub(crate) use driver::Session;
mod events;
use events::Queue;
pub use events::{Event, Modifiers};

#[cfg(test)]
mod tests;

// Host time is measured in whole milliseconds. Allow for rounding at the
// start, and only advance this floor from a positively confirmed send.
const FLOOR: Duration = Duration::from_millis(LEASE_TIMEOUT_MS - 1);
const RENEW_INTERVAL: Duration = Duration::from_millis(LEASE_TIMEOUT_MS / 3);

struct Watchdog {
    lease: u64,
    confirmed: Instant,
    outstanding: Option<Instant>,
}

impl Watchdog {
    fn cutoff(&self) -> Instant {
        self.confirmed + FLOOR
    }

    fn wake(&self) -> Instant {
        if self.outstanding.is_some() {
            self.cutoff()
        } else {
            self.confirmed + RENEW_INTERVAL
        }
    }

    fn renewed(&mut self, lease: u64, now: Instant) {
        if self.lease == lease
            && now < self.cutoff()
            && let Some(sent) = self.outstanding.take()
        {
            self.confirmed = sent;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Renewal {
    Picture,
    Restart,
}

#[derive(Default)]
struct Route {
    closed: bool,
    last: Option<u64>,
    ordered: Option<(LocalFocusEpisode, u64)>,
    requested: Option<LocalFocus>,
    // A gap can retain local hover intent, never a grant or an input edge.
    quiet: Option<LocalFocusEpisode>,
    // A second gap may interrupt the next acquire. Bound this exception
    // from the local request, never later than the driver's ACK cutoff.
    renewal: Option<(Renewal, Instant)>,
    // Only an explicit picture refusal paces subsequent automatic requests.
    retry_after: Option<Instant>,
    grant: Option<Watchdog>,
    queue: Queue,
}

impl Route {
    fn episode(&self) -> Option<LocalFocusEpisode> {
        self.requested?.owned_episode
    }

    fn suspend_picture(&mut self) {
        // A reset, a host suspension and the verified notice can all arrive
        // on different turns. Only the first may inspect a still-live grant.
        if self.quiet.is_some() {
            return;
        }
        let now = Instant::now();
        let eligible = match &self.grant {
            Some(grant) => now < grant.cutoff(),
            None => self.renewal.is_some_and(|(_, end)| now < end),
        };
        let quiet = self
            .episode()
            .filter(|_| eligible && self.queue.neutral_hover());
        self.leave();
        self.quiet = quiet;
    }

    fn leave(&mut self) {
        self.quiet = None;
        self.renewal = None;
        self.retry_after = None;
        self.requested = None;
        self.grant = None;
        self.queue.clear();
    }

    fn retire_generation(&mut self, video_restart: bool) {
        self.ordered = None;
        if video_restart {
            self.suspend_picture();
        } else {
            self.leave();
        }
    }

    fn enter(&mut self, local: LocalFocus, renewal: Option<Renewal>) -> bool {
        let Some(episode) = local.owned_episode else {
            self.leave();
            return false;
        };
        if self.closed || !local.inside_video || local.native_drag {
            self.leave();
            return false;
        }
        if self.last.is_some_and(|last| episode.0 <= last) {
            self.observe(local);
            return false;
        }
        if renewal.is_some()
            && (self.quiet.and_then(|old| old.0.checked_add(1)) != Some(episode.0)
                || !self.resume_due())
        {
            self.leave();
            return false;
        }
        self.leave();
        self.renewal = renewal.map(|kind| (kind, Instant::now() + FLOOR));
        self.last = Some(episode.0);
        self.ordered = None;
        self.requested = Some(local);
        true
    }

    fn resume_due(&self) -> bool {
        self.retry_after.is_none_or(|at| Instant::now() >= at)
    }

    fn observe(&mut self, local: LocalFocus) {
        if !local.inside_video || local.native_drag || local.owned_episode != self.episode() {
            self.leave();
        }
    }

    fn ready(&self, now: Instant) -> bool {
        self.grant
            .as_ref()
            .is_some_and(|grant| now < grant.cutoff())
    }

    fn submit(
        &mut self,
        local: LocalFocus,
        modifiers: Modifiers,
        event: Event,
        paste: Option<PasteStamp>,
        now: Instant,
    ) -> bool {
        self.observe(local);
        if event.pause(modifiers) {
            self.leave();
            return false;
        }
        if !self.ready(now) {
            return false;
        }
        match self.queue.submit(modifiers, event, paste) {
            Ok(accepted) => accepted,
            Err(()) => {
                self.leave();
                false
            }
        }
    }
}

#[derive(Default)]
struct Shared {
    route: RefCell<Route>,
    changed: Notify,
}

impl Shared {
    fn close(&self) {
        {
            let mut route = self.route.borrow_mut();
            route.closed = true;
            route.leave();
        }
        self.changed.notify_one();
    }
}

/// Split one authenticated logical session. Neither end is cloneable or
/// transferable across threads; drive them together, e.g. with `tokio::join!`.
pub fn interaction(client: ClientConnection) -> Result<(Input, Driver), SessionFailure> {
    if !client.is_fresh_input_lab() {
        return Err(SessionFailure::LocalInputVeto);
    }
    let input = Input::new(&client)?;
    let driver = Driver::new(client, Rc::clone(&input.shared));
    Ok((input, driver))
}

/// One synchronous event source for the exact window. Supply fresh observations
/// and never retain events for replay. Dropping it requests driver shutdown.
pub struct Input {
    shared: Rc<Shared>,
    authority: PresentationAuthority,
}

impl Drop for Input {
    fn drop(&mut self) {
        self.shared.close();
    }
}

impl Input {
    fn new(client: &ClientConnection) -> Result<Self, SessionFailure> {
        client.live_info().ok_or(SessionFailure::Closed)?;
        Ok(Self {
            shared: Rc::new(Shared::default()),
            authority: client.presentation_authority(),
        })
    }

    pub(crate) fn paired(client: &ClientConnection) -> Result<Self, SessionFailure> {
        if !client.is_fresh_interactive() {
            return Err(SessionFailure::LocalInputVeto);
        }
        Self::new(client)
    }

    /// A fresh crossing of the image boundary, already owned. Use a strictly
    /// increasing episode for each entry, even if the window remained key.
    /// `true` records intent only, not permission to forward.
    pub fn hover_enter(&mut self, local: LocalFocus) -> bool {
        self.request_hover(local, None)
    }

    pub(crate) fn request_hover(&mut self, local: LocalFocus, renewal: Option<Renewal>) -> bool {
        if self.authority.current_scope().is_none() {
            self.shared.close();
            return false;
        }
        let requested = self.shared.route.borrow_mut().enter(local, renewal);
        self.shared.changed.notify_one();
        requested
    }

    /// Report any ownership, image-hit or drag change immediately. A positive
    /// sample cannot reopen a route; use `leave` for pause or uncertainty.
    pub fn observe(&mut self, local: LocalFocus) {
        self.shared.route.borrow_mut().observe(local);
        self.shared.changed.notify_one();
    }

    /// Synchronously revoke before any ordered network cleanup.
    pub fn leave(&mut self) {
        self.shared.route.borrow_mut().leave();
        self.shared.changed.notify_one();
    }

    pub(crate) fn scope_for(&self, client: &ClientConnection) -> Option<VideoScope> {
        if self.authority != client.presentation_authority() {
            return None;
        }
        self.authority.current_scope()
    }

    pub(crate) fn belongs_to(&self, client: &ClientConnection) -> bool {
        self.scope_for(client).is_some()
    }

    pub(crate) fn pause_picture(&mut self) {
        self.shared.route.borrow_mut().suspend_picture();
        self.shared.changed.notify_one();
    }

    pub(crate) fn requested_hover(&self) -> Option<LocalFocusEpisode> {
        self.shared.route.borrow().episode()
    }

    pub(crate) fn paused_hover(&self) -> Option<LocalFocusEpisode> {
        self.shared.route.borrow().quiet
    }

    pub(crate) fn resume_due(&self) -> bool {
        self.shared.route.borrow().resume_due()
    }

    pub(crate) fn ordered_release(&self) -> Option<(LocalFocusEpisode, u64)> {
        self.shared.route.borrow().ordered
    }

    /// Local indication, not permission to retain an event or proof of delivery.
    pub fn ready(&self) -> bool {
        self.authority.current_scope().is_some() && self.shared.route.borrow().ready(Instant::now())
    }

    /// `true` means queued, not delivered. Pre-ACK input is discarded. An
    /// ownership cut, pause chord, modifier disagreement, unsupported key or
    /// queue overflow revokes the entire route, not just the triggering edge.
    pub fn submit(&mut self, local: LocalFocus, modifiers: Modifiers, event: Event) -> bool {
        self.submit_native(local, modifiers, event, None)
    }

    pub(crate) fn submit_native(
        &mut self,
        local: LocalFocus,
        modifiers: Modifiers,
        event: Event,
        paste: Option<PasteStamp>,
    ) -> bool {
        if self.authority.current_scope().is_none() {
            self.shared.close();
            return false;
        }
        let accepted =
            self.shared
                .route
                .borrow_mut()
                .submit(local, modifiers, event, paste, Instant::now());
        self.shared.changed.notify_one();
        accepted
    }
}
