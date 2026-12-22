//! STA-local binding of an authenticated drag lane to OLE callbacks. No
//! window discovery, pointer injection, clipboard or shell operation lives here.
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use union_core::drag::{Gesture, Position, Ticket};
use union_net::files::{FileError, drag::DragCopy};
use windows::Win32::{
    Foundation::{DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, HWND, S_OK},
    System::{
        Com::IDataObject,
        Ole::*,
        SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS},
    },
    UI::WindowsAndMessaging::IsWindow,
};
use windows_core::HRESULT;

use super::{COMMIT, DragData, DropSource, Intent, encode_roots};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct Target {
    pub(crate) window: HWND,
    pub(crate) position: Position,
}

/// The owner updates the local observation on its STA, and calls the OLE
/// interfaces from that apartment. Taking an observation is not a drop.
pub(crate) struct LaneDrop {
    authority: Rc<Authority>,
    pub(crate) data: IDataObject,
    pub(crate) source: IDropSource,
}

impl LaneDrop {
    pub(crate) fn prepare(mut lane: DragCopy, ticket: Ticket, current: Gesture) -> Option<Self> {
        let payload = encode_roots(lane.begin_native(ticket, current)?)?;
        let intent = Intent::new();
        let authority = Rc::new(Authority {
            lane: RefCell::new(Some(lane)),
            ticket,
            observed: Cell::new((current, None)),
            applied: Cell::new(None),
            ready: Cell::new(false),
            revoked: Cell::new(false),
            intent: intent.clone(),
        });
        Some(Self {
            data: DragData {
                payload,
                intent: intent.clone(),
                authority: Some(authority.clone()),
            }
            .into(),
            source: DropSource {
                intent,
                authority: Some(authority.clone()),
            }
            .into(),
            authority,
        })
    }

    pub(crate) fn observe(&self, current: Gesture, target: Option<Target>) {
        self.authority.observed.set((current, target));
        self.authority.live();
    }

    /// Confirm the lane's exact position at the observed local target. The
    /// caller supplies the native positioning/mapping step, not the peer.
    pub(crate) fn apply_position(&self, apply: impl FnOnce(Position) -> Option<Target>) -> bool {
        let gate = &self.authority;
        if !gate.live() {
            return false;
        }
        let current = gate.observed.get().0;
        let mut applied = None;
        gate.access(|lane| {
            lane.apply_position(gate.ticket, current, |requested| {
                applied = apply(requested)
                    .filter(|target| target.position == requested && live_window(target.window));
                applied.is_some()
            })
        });
        let Some(target) = applied else { return false };
        gate.applied.set(Some(target));
        gate.ready.set(false);
        self.observe(current, Some(target));
        gate.live()
    }

    pub(crate) async fn exchange(&self, allowed: impl Fn() -> bool) -> Result<(), FileError> {
        let gate = &self.authority;
        let mut lane = gate
            .lane
            .try_borrow_mut()
            .ok()
            .and_then(|mut slot| slot.take())
            .ok_or(FileError::Unavailable)?;
        // Never hold a RefCell loan across a turn. A reentrant native callback
        // that cannot prove authority with the lane absent revokes the drag.
        let revoked = gate.revoked.get();
        let result = lane
            .exchange(|| allowed() && gate.revoked.get() == revoked)
            .await;
        if gate.revoked.get() {
            lane.cancel();
        }
        gate.lane.replace(Some(lane));
        if result.is_err() {
            gate.cancel();
        }
        result
    }
}

impl Drop for LaneDrop {
    fn drop(&mut self) {
        // COM may retain either interface beyond the owner's lifetime.
        self.authority.cancel();
    }
}

pub(super) struct Authority {
    lane: RefCell<Option<DragCopy>>,
    ticket: Ticket,
    observed: Cell<(Gesture, Option<Target>)>,
    applied: Cell<Option<Target>>,
    ready: Cell<bool>,
    revoked: Cell<bool>,
    intent: Intent,
}

fn live_window(target: HWND) -> bool {
    // SAFETY: presence check only on the caller's observed HWND. The caller
    // is responsible for revoking the observation on native target loss.
    unsafe { IsWindow(Some(target)).as_bool() }
}

impl Authority {
    fn access<T>(&self, action: impl FnOnce(&mut DragCopy) -> T) -> Option<T> {
        self.lane.try_borrow_mut().ok()?.as_mut().map(action)
    }

    fn cancel(&self) {
        self.revoked.set(true);
        self.intent.cancel();
        self.access(DragCopy::cancel);
    }

    pub(super) fn live(&self) -> bool {
        if self.revoked.get() {
            return false;
        }
        let (current, observed) = self.observed.get();
        if current == self.ticket.gesture
            && self
                .applied
                .get()
                .is_none_or(|target| observed == Some(target) && live_window(target.window))
            && self.access(|lane| !lane.is_cancelled()) == Some(true)
        {
            true
        } else {
            self.cancel();
            false
        }
    }

    pub(super) fn feedback(&self, effect: DROPEFFECT) {
        if !self.live() || self.applied.get().is_none() {
            return;
        }
        if effect.0 & !DROPEFFECT_SCROLL.0 != DROPEFFECT_COPY.0 {
            if self.ready.get() {
                self.cancel();
            }
        } else if !self.ready.get() {
            let current = self.observed.get().0;
            self.ready
                .set(self.access(|lane| lane.native_ready(self.ticket, current)) == Some(true));
        }
    }

    pub(super) fn query(&self, escape: bool, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape || keys.0 & !MK_LBUTTON.0 != 0 || !self.live() {
            self.cancel();
            return DRAGDROP_S_CANCEL;
        }
        // A raw button edge does not change drag intent. Only the exact
        // transport release, consumed here with the live native target, can.
        if self.ready.get() && self.intent.status() != COMMIT {
            let current = self.observed.get().0;
            let granted = self.access(|lane| lane.request_drop(self.ticket, current)) == Some(true);
            if !self.live() {
                return DRAGDROP_S_CANCEL;
            }
            if granted && self.intent.commit() {
                return DRAGDROP_S_DROP;
            }
        }
        S_OK
    }
}
