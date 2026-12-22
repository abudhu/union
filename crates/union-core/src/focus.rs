//! Local intent for one window and its exact control connection, not a lease.
//!
//! One owner serializes gestures, native observations, control updates and
//! effects. Supply fresh observations from that owner only, never from wire
//! messages or retained snapshots. Dispatch the indicated effects on the same
//! connection: nothing else should enter or leave its session focus. Drive
//! [`FocusPolicy::leave`] on observed exit, focus loss or connection/generation
//! invalidation. Report native drag starts through
//! [`FocusPolicy::native_drag_started`] even during in-flight cleanup. A route
//! check alone does not dispatch cleanup. Close the policy before replacing
//! its connection or window. Do not retain a route decision across a yield or
//! event dispatch.

use crate::session::SessionInfo;
use crate::wire::CAP_INPUT;
use std::rc::Rc;

#[derive(Clone, Copy, Debug, Default)]
pub enum FocusMode {
    Click,
    /// Entry into the video can request control. Focus and the host's
    /// acknowledgment are still required, and view-only never acquires.
    #[default]
    Hover,
}

#[derive(Clone, Copy, Debug)]
pub enum Gesture {
    Click,
    HoverEnter,
}

/// Adapter-local identity of one uninterrupted native ownership episode.
/// Never reuse it, including after any interval of unknown ownership.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalFocusEpisode(pub u64);

#[derive(Clone, Copy, Debug)]
pub struct LocalFocus {
    /// Inside the video image, not its surrounding chrome or letterbox.
    pub inside_video: bool,
    /// `Some` only when this app and this exact window own native focus.
    pub owned_episode: Option<LocalFocusEpisode>,
    pub native_drag: bool,
}

/// Sample from the exact current connection within this serialized turn.
/// Use `live_info()` (no sample if disconnected) and `lease_id().is_some()`,
/// not a remembered acknowledgement. This observation is not a permit.
#[derive(Clone, Copy, Debug)]
pub struct LiveSession {
    pub info: SessionInfo,
    pub acknowledged_lease: bool,
}

/// Successful local handoff only. On failure, retire the exact connection
/// before reporting completion. Neither outcome is a remote Release ACK.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupHandoff {
    /// Cancel or release was written in order on the owner connection.
    Ordered,
    /// The owner retired that connection instead of completing the write.
    Retired,
}

/// Dispatch the current connection's `leave_focus` once for this effect.
/// The identity is only for matching its completion, never for restoring.
#[must_use = "hand off focus cleanup or retire the connection"]
pub struct LeaveHandoff(Rc<()>);

enum Intent {
    Idle,
    Engaged {
        info: SessionInfo,
        episode: LocalFocusEpisode,
    },
    Leaving {
        handoff: Rc<()>,
        episode: LocalFocusEpisode,
        restore_eligible: bool,
    },
}

pub struct FocusPolicy {
    mode: FocusMode,
    view_only: bool,
    closed: bool,
    intent: Intent,
}

impl FocusPolicy {
    pub fn new(mode: FocusMode, view_only: bool) -> Self {
        Self {
            mode,
            view_only,
            closed: false,
            intent: Intent::Idle,
        }
    }

    /// `true` requests `enter_focus` on the owner connection. This policy
    /// does not activate the window: the gesture must already be accompanied
    /// by confirmed local ownership. A focus notification is not a gesture.
    /// If enter fails, leave and settle cleanup or retire before re-entry.
    #[must_use]
    pub fn gesture(
        &mut self,
        gesture: Gesture,
        live: Option<LiveSession>,
        local: LocalFocus,
    ) -> bool {
        let (Some(live), Some(episode)) = (live, local.owned_episode) else {
            return false;
        };
        if self.view_only
            || self.closed
            || !matches!(self.intent, Intent::Idle)
            || !local.inside_video
            || local.native_drag
            || (matches!(gesture, Gesture::HoverEnter) && !matches!(self.mode, FocusMode::Hover))
            || live.info.capabilities & CAP_INPUT == 0
            || live.acknowledged_lease
        {
            return false;
        }
        self.intent = Intent::Engaged {
            info: live.info,
            episode,
        };
        true
    }

    /// Requires current intent, native ownership and the live session's lease.
    pub fn route_ready(&self, live: Option<LiveSession>, local: LocalFocus) -> bool {
        let Intent::Engaged { info, episode } = self.intent else {
            return false;
        };
        local.inside_video
            && !local.native_drag
            && local.owned_episode == Some(episode)
            && live.is_some_and(|live| live.info == info && live.acknowledged_lease)
    }

    /// Close the route gate synchronously, before writing or awaiting ordinary
    /// cleanup. Report a drag start through [`Self::native_drag_started`].
    pub fn leave(&mut self) -> Option<LeaveHandoff> {
        self.begin_leave(true)
    }

    /// Report a trusted local drag start on the serialized owner, never from
    /// a wire event. Drag starts must use this handler even during cleanup.
    /// It vetoes restoration for the handoff it starts or the one already in
    /// flight, even if the drag ends before completion, without duplicating it.
    pub fn native_drag_started(&mut self) -> Option<LeaveHandoff> {
        self.begin_leave(false)
    }

    fn begin_leave(&mut self, restore_eligible: bool) -> Option<LeaveHandoff> {
        match &mut self.intent {
            Intent::Idle => None,
            Intent::Engaged { episode, .. } => {
                let handoff = Rc::new(());
                self.intent = Intent::Leaving {
                    handoff: Rc::clone(&handoff),
                    episode: *episode,
                    restore_eligible,
                };
                Some(LeaveHandoff(handoff))
            }
            Intent::Leaving {
                restore_eligible: pending_restore,
                ..
            } => {
                *pending_restore &= restore_eligible;
                None
            }
        }
    }

    /// Permanently inhibit acquisition and restoration. Still hand off any
    /// cleanup not already in flight; this does not close the connection itself.
    pub fn close(&mut self) -> Option<LeaveHandoff> {
        self.closed = true;
        self.leave()
    }

    /// Settle the exact outstanding cleanup. If restoration is eligible, observe
    /// focus *now* and resolve the previous-app target captured for this episode,
    /// then restore inline only if still safe. The two callbacks must not yield,
    /// pump events, reenter the owner, or defer the effect. No restore token is
    /// returned.
    pub fn complete_leave<T>(
        &mut self,
        handoff: LeaveHandoff,
        outcome: CleanupHandoff,
        observe: impl FnOnce(LocalFocusEpisode) -> (LocalFocus, Option<T>),
        restore: impl FnOnce(T),
    ) {
        let Intent::Leaving {
            handoff: expected,
            episode,
            restore_eligible,
        } = &self.intent
        else {
            return;
        };
        if !Rc::ptr_eq(expected, &handoff.0) {
            return;
        }
        let episode = *episode;
        let may_restore = !self.closed && *restore_eligible;
        self.intent = Intent::Idle;
        self.closed |= outcome == CleanupHandoff::Retired;
        if may_restore {
            let (now, previous) = observe(episode);
            if now.owned_episode == Some(episode)
                && !now.native_drag
                && let Some(target) = previous
            {
                restore(target);
            }
        }
    }
}
