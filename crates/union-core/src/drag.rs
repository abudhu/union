//! Decisions for one cross-desktop copy. Native adapters remain responsible
//! for identifying the current original gesture and revoking it synchronously.
use std::num::NonZeroU64;

use crate::{clipboard::Directions, wire::SessionId};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalDirection {
    Send,
    Receive,
}

/// The session, displayed generation and monotonically allocated local
/// gesture. A native event or pointer position is never retained here.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Gesture {
    pub session: SessionId,
    pub generation: u64,
    pub serial: NonZeroU64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Ticket {
    pub gesture: Gesture,
    pub offer: NonZeroU64,
    pub direction: LocalDirection,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Offered,
    Preparing,
    Ready,
    Native,
    Committing,
}

pub struct Drag {
    session: SessionId,
    generation: u64,
    directions: Directions,
    last: u64,
    active: Option<(Ticket, Phase)>,
}

impl Drag {
    /// `directions` must be the bilateral intersection for drag-copy, never
    /// permission to read the clipboard. Retire this guard on display change.
    pub fn new(session: SessionId, generation: u64, directions: Directions) -> Self {
        Self {
            session,
            generation,
            directions,
            last: 0,
            active: None,
        }
    }

    pub fn offer(&mut self, ticket: Ticket) -> bool {
        let gesture = ticket.gesture;
        let permitted = match ticket.direction {
            LocalDirection::Send => self.directions.send,
            LocalDirection::Receive => self.directions.receive,
        };
        if !permitted
            || self.active.is_some()
            || gesture.session != self.session
            || gesture.generation != self.generation
            || gesture.serial.get() <= self.last
        {
            return false;
        }
        self.last = gesture.serial.get();
        self.active = Some((ticket, Phase::Offered));
        true
    }

    fn advance(&mut self, ticket: Ticket, from: Phase, to: Phase) -> bool {
        if self.active != Some((ticket, from)) {
            return false;
        }
        self.active = Some((ticket, to));
        true
    }

    /// Called only on affirmative review of this offer, never on hover.
    pub fn approve(&mut self, ticket: Ticket) -> bool {
        self.advance(ticket, Phase::Offered, Phase::Preparing)
    }

    /// Receiving roots must already have been verified by the file engine.
    pub fn verified(&mut self, ticket: Ticket) -> bool {
        self.advance(ticket, Phase::Preparing, Phase::Ready)
    }

    pub fn begin_native(&mut self, ticket: Ticket, current: Gesture) -> bool {
        current == ticket.gesture && self.advance(ticket, Phase::Ready, Phase::Native)
    }

    /// The original gesture has ended. A premature genuine release cancels
    /// rather than queuing an action against a later native target.
    pub fn request_drop(&mut self, ticket: Ticket, current: Gesture) -> bool {
        if current != ticket.gesture || !self.active.is_some_and(|(active, _)| active == ticket) {
            return false;
        }
        if self.advance(ticket, Phase::Native, Phase::Committing) {
            true
        } else {
            if self.active != Some((ticket, Phase::Committing)) {
                self.cancel();
            }
            false
        }
    }

    /// Positive outcome from the native target, not a local send or staging receipt.
    pub fn finish(&mut self, ticket: Ticket) -> bool {
        if self.active != Some((ticket, Phase::Committing)) {
            return false;
        }
        self.cancel();
        true
    }

    pub fn cancel(&mut self) {
        self.active = None;
    }
}
