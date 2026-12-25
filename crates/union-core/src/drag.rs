//! Authority for an experimental copy gesture, separate from file staging.
use std::num::NonZeroU64;

use crate::{clipboard::Directions, wire::SessionId};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalDirection {
    Send,
    Receive,
}

/// Session, displayed generation and monotonically allocated local gesture.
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
pub enum Origin {
    Host,
    Client,
}

impl Origin {
    // Finder supplies a mapped point for Explorer; the reverse direction
    // uses the destination Mac's own live AppKit gesture.
    fn sends_position(self) -> bool {
        matches!(self, Self::Client)
    }
}

/// The source's gesture, not a surrogate allocated by the receiver.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Binding {
    pub source: Gesture,
    pub offer: NonZeroU64,
    pub origin: Origin,
}

/// Position in the displayed viewport, normalized to the full u16 range.
/// No input action, buttons, modifiers, window selectors or absolute coordinates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Position {
    pub x: u16,
    pub y: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Copied,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event {
    Bind,
    Position(Position),
    /// Acknowledge the exact source position turn approved by the native target.
    /// `None` is reserved for Explorer → Finder's local AppKit target.
    Ready(Option<u64>),
    Release,
    Cancel,
    Complete(Outcome),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Signal {
    pub binding: Binding,
    pub event: Event,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Binding,
    Offered,
    Preparing,
    Native,
    ReadyQueued,
    Ready(u64),
    ReleaseQueued,
    Released(u64),
    Committing,
    Complete(Outcome),
}

struct Active {
    binding: Binding,
    ticket: Option<Ticket>,
    phase: Phase,
    // Sent or received turn and point for this offer. The pending point
    // must also be cleared by send/application before release.
    latest: Option<(u64, Position)>,
}

pub struct Drag {
    session: SessionId,
    generation: u64,
    directions: Directions,
    origin: Origin,
    last_local: u64,
    last_peer: u64,
    active: Option<Active>,
    position: Option<Position>,
    outcome: Option<(Ticket, Outcome)>,
    cancelled: bool,
    cancel_pending: Option<Binding>,
}

impl Drag {
    /// `directions` is the negotiated drag-copy intersection, never clipboard permission.
    pub fn new(
        session: SessionId,
        generation: u64,
        directions: Directions,
        origin: Origin,
    ) -> Self {
        Self {
            session,
            generation,
            directions,
            origin,
            last_local: 0,
            last_peer: 0,
            active: None,
            position: None,
            outcome: None,
            cancelled: false,
            cancel_pending: None,
        }
    }

    pub fn binding(&self) -> Option<Binding> {
        self.active.as_ref().map(|active| active.binding)
    }

    pub fn cancelled(&self) -> bool {
        self.cancelled
    }

    pub fn idle(&self) -> bool {
        !self.cancelled && self.active.is_none()
    }

    fn in_scope(&self, gesture: Gesture) -> bool {
        gesture.session == self.session && gesture.generation == self.generation
    }

    pub fn offer(&mut self, current: Gesture, offer: NonZeroU64) -> Option<Ticket> {
        if !self.idle()
            || !self.directions.send
            || !self.in_scope(current)
            || current.serial.get() <= self.last_local
        {
            return None;
        }
        let ticket = Ticket {
            gesture: current,
            offer,
            direction: LocalDirection::Send,
        };
        self.last_local = current.serial.get();
        self.outcome = None;
        self.active = Some(Active {
            binding: Binding {
                source: current,
                offer,
                origin: self.origin,
            },
            ticket: Some(ticket),
            phase: Phase::Binding,
            latest: None,
        });
        Some(ticket)
    }

    fn bind_peer(&mut self, binding: Binding) -> bool {
        if !self.idle()
            || !self.directions.receive
            || binding.origin == self.origin
            || !self.in_scope(binding.source)
            || binding.source.serial.get() <= self.last_peer
        {
            return false;
        }
        self.last_peer = binding.source.serial.get();
        self.active = Some(Active {
            binding,
            ticket: None,
            phase: Phase::Offered,
            latest: None,
        });
        true
    }

    /// Called only on affirmative local review of this exact wire offer.
    pub fn approve(&mut self, binding: Binding, current: Gesture) -> Option<Ticket> {
        if !self.in_scope(current) || current.serial.get() <= self.last_local {
            return None;
        }
        let active = self.active.as_mut()?;
        if active.binding != binding
            || binding.origin == self.origin
            || active.phase != Phase::Offered
        {
            return None;
        }
        let ticket = Ticket {
            gesture: current,
            offer: binding.offer,
            direction: LocalDirection::Receive,
        };
        self.last_local = current.serial.get();
        active.ticket = Some(ticket);
        active.phase = Phase::Preparing;
        Some(ticket)
    }

    pub fn matches(&self, ticket: Ticket, current: Gesture) -> bool {
        ticket.gesture == current
            && self
                .active
                .as_ref()
                .is_some_and(|a| a.ticket == Some(ticket))
    }

    pub fn awaiting_review(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.binding.origin != self.origin && a.phase == Phase::Offered)
    }

    fn advance(&mut self, from: Phase, to: Phase) -> bool {
        if let Some(active) = self.active.as_mut().filter(|a| a.phase == from) {
            active.phase = to;
            return true;
        }
        false
    }

    /// The file engine has verified private roots. The native target isn't ready yet.
    pub fn begin_native(&mut self) -> bool {
        self.advance(Phase::Preparing, Phase::Native)
    }

    pub fn native_ready(&mut self) -> bool {
        let Some(active) = self.active.as_mut().filter(|a| {
            a.phase == Phase::Native
                && self.position.is_none()
                && (!a.binding.origin.sends_position() || a.latest.is_some())
        }) else {
            return false;
        };
        active.phase = Phase::ReadyQueued;
        true
    }

    pub fn source_ready(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.binding.origin == self.origin && matches!(a.phase, Phase::Ready(_)))
    }

    pub fn position(&mut self, position: Position) -> bool {
        let Some(active) = self.active.as_mut().filter(|a| {
            self.origin.sends_position()
                && a.binding.origin == self.origin
                && matches!(a.phase, Phase::Binding | Phase::Offered | Phase::Ready(_))
        }) else {
            return false;
        };
        if matches!(active.phase, Phase::Ready(_)) {
            active.phase = Phase::Offered;
        }
        self.position = Some(position);
        true
    }

    /// Confirm the latest position synchronously at the exact native target.
    /// Reading coordinates without applying them must not grant readiness.
    pub fn apply_position(&mut self, apply: impl FnOnce(Position) -> bool) -> bool {
        if !self
            .active
            .as_ref()
            .is_some_and(|a| a.binding.origin != self.origin && a.phase == Phase::Native)
        {
            return false;
        }
        let Some(position) = self.position.take() else {
            return false;
        };
        if apply(position) {
            true
        } else {
            self.cancel();
            false
        }
    }

    /// A genuine early release retires this lane; it is never deferred. Nor may
    /// release overtake a position update that has not been sent yet.
    /// Finder's drop callback must sample the final location independently
    /// of the last move. Explorer-originated drags have no remote point.
    pub fn release(&mut self, drop_at: Option<Position>) -> bool {
        if self.active.as_ref().is_some_and(|a| {
            a.binding.origin == self.origin
                && matches!(a.phase, Phase::ReleaseQueued | Phase::Released(_))
        }) {
            return false;
        }
        let Some(active) = self.active.as_mut().filter(|a| {
            a.binding.origin == self.origin
                && matches!(a.phase, Phase::Ready(_))
                && self.position.is_none()
                && a.latest.map(|(_, p)| p) == drop_at
        }) else {
            self.cancel();
            return false;
        };
        active.phase = Phase::ReleaseQueued;
        true
    }

    /// One-shot authority. A newer position must not be skipped at the target.
    pub fn request_drop(&mut self) -> bool {
        let Some(active) = self.active.as_mut() else {
            return false;
        };
        if active.binding.origin == self.origin
            || !matches!(active.phase, Phase::Released(_))
            || self.position.is_some()
        {
            return false;
        }
        active.phase = Phase::Committing;
        true
    }

    pub fn finish(&mut self, outcome: Outcome) -> bool {
        self.advance(Phase::Committing, Phase::Complete(outcome))
    }

    pub fn take_outcome(&mut self, ticket: Ticket) -> Option<Outcome> {
        if self.outcome.is_some_and(|(active, _)| active == ticket) {
            self.outcome.take().map(|(_, outcome)| outcome)
        } else {
            None
        }
    }

    pub fn cancel(&mut self) {
        if let Some(active) = self.active.take().filter(|a| a.phase != Phase::Binding) {
            self.cancel_pending = Some(active.binding);
        }
        self.invalidate();
    }

    fn invalidate(&mut self) {
        self.active = None;
        self.position = None;
        self.outcome = None;
        self.cancelled = true;
    }

    pub fn outbound(&mut self, turn: u64) -> Option<Signal> {
        if let Some(binding) = self.cancel_pending.take() {
            return Some(Signal {
                binding,
                event: Event::Cancel,
            });
        }
        let active = self.active.as_mut()?;
        let binding = active.binding;
        let event = match active.phase {
            Phase::Binding => {
                active.phase = Phase::Offered;
                Event::Bind
            }
            Phase::ReadyQueued => {
                active.phase = Phase::Ready(turn);
                Event::Ready(active.latest.map(|(turn, _)| turn))
            }
            Phase::ReleaseQueued => {
                active.phase = Phase::Released(turn);
                Event::Release
            }
            Phase::Complete(outcome) => {
                self.active = None;
                Event::Complete(outcome)
            }
            _ if binding.origin == self.origin => {
                let position = self.position.take()?;
                active.latest = Some((turn, position));
                Event::Position(position)
            }
            _ => return None,
        };
        Some(Signal { binding, event })
    }

    /// The lane supplies its authenticated origin and exact, ordered turn.
    /// A release cannot share the turn that first advertised readiness.
    pub fn inbound(&mut self, signal: Signal, turn: u64) -> bool {
        let Signal { binding, event } = signal;
        if event == Event::Bind {
            return self.bind_peer(binding);
        }
        let Some(active) = self.active.as_mut().filter(|a| a.binding == binding) else {
            return false;
        };
        let from_source = binding.origin != self.origin;
        match (from_source, active.phase, event) {
            (_, _, Event::Cancel) => self.invalidate(),
            (
                true,
                Phase::Offered
                | Phase::Preparing
                | Phase::Native
                | Phase::ReadyQueued
                | Phase::Ready(_),
                Event::Position(position),
            ) if binding.origin.sends_position() => {
                active.latest = Some((turn, position));
                self.position = Some(position);
                if matches!(active.phase, Phase::ReadyQueued | Phase::Ready(_)) {
                    active.phase = Phase::Native;
                }
            }
            (false, Phase::Offered, Event::Ready(after)) => {
                let latest_turn = active.latest.map(|(turn, _)| turn);
                if after.is_some() != binding.origin.sends_position()
                    || after > latest_turn
                    || after.is_some_and(|position| position > turn)
                {
                    return false;
                }
                // A ready message can cross a new local position in flight.
                // Accept that ordered turn without authorizing the stale target.
                if after == latest_turn && self.position.is_none() {
                    active.phase = Phase::Ready(turn);
                }
            }
            (true, Phase::Ready(ready), Event::Release) if turn > ready => {
                active.phase = Phase::Released(turn);
            }
            (false, Phase::Released(released), Event::Complete(outcome)) if turn > released => {
                self.outcome = Some((active.ticket.unwrap(), outcome));
                self.active = None;
            }
            _ => return false,
        }
        true
    }
}
