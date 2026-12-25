//! Drag-specific authorization around the same admitted file lane and engine.
//! No clipboard source or output operation is available on this adapter.
use std::{num::NonZeroU64, path::PathBuf};

use tokio::time::Instant;
use union_core::{
    clipboard::Directions,
    drag::{
        Binding, Drag, Event, Gesture, LocalDirection, Origin, Outcome, Position, Signal, Ticket,
    },
};

use super::{
    Destination, FileEngine, FileError, FileLane, Manifest, Offer, Phase, Snapshot, Source,
    codec::Record, lane::TURN,
};

pub struct DragCopy {
    lane: FileLane,
    transfer: DragTransfer,
}

impl DragCopy {
    pub async fn negotiate(mut lane: FileLane) -> Result<Self, FileError> {
        let (info, origin) = lane.drag_info().ok_or(FileError::Unavailable)?;
        let permissions = lane.negotiate().await?;
        Ok(Self {
            lane,
            transfer: DragTransfer {
                files: FileEngine::new(permissions),
                drag: Drag::new(info.session, info.generation, permissions, origin),
                origin,
                release_deadline: None,
            },
        })
    }

    /// The caller obtained this selection from the current original source gesture.
    pub fn offer_selection(
        &mut self,
        current: Gesture,
        source: Box<dyn Source>,
    ) -> Result<Ticket, FileError> {
        if !self.lane.drag_live() || !self.transfer.drag.idle() {
            self.cancel();
            return Err(FileError::Unavailable);
        }
        let offer = self.transfer.files.send(source)?;
        if let Some(ticket) = self
            .transfer
            .drag
            .offer(current, NonZeroU64::new(offer).unwrap())
        {
            Ok(ticket)
        } else {
            self.cancel();
            Err(FileError::Unavailable)
        }
    }

    pub fn pending(&self) -> Option<(Binding, Offer<'_>)> {
        if !self.lane.drag_live() || !self.transfer.drag.awaiting_review() {
            return None;
        }
        Some((self.transfer.drag.binding()?, self.transfer.files.offer()?))
    }

    /// Affirmative local review of this exact wire offer in the current native
    /// gesture. The destination must be private staging, not a native target.
    pub fn accept(
        &mut self,
        current: Gesture,
        binding: Binding,
        make: impl FnOnce(&Manifest) -> std::io::Result<Box<dyn Destination>>,
    ) -> Result<Ticket, FileError> {
        if self.pending().is_none_or(|(bound, _)| bound != binding) {
            self.cancel();
            return Err(FileError::Unavailable);
        }
        let Some(ticket) = self.transfer.drag.approve(binding, current) else {
            self.cancel();
            return Err(FileError::Unavailable);
        };
        if let Err(error) = self.transfer.files.accept(binding.offer.get(), make) {
            self.cancel();
            return Err(error);
        }
        Ok(ticket)
    }

    /// One-time preparation with verified private roots. This doesn't tell the
    /// source the native target is ready and does not authorize publication.
    pub fn begin_native(&mut self, ticket: Ticket, current: Gesture) -> Option<&[PathBuf]> {
        if !self.current(ticket, current, LocalDirection::Receive)
            || self.transfer.files.download().phase != Phase::Verified
            || !self.transfer.drag.begin_native()
        {
            return None;
        }
        self.transfer.files.received()
    }

    /// Call only after native readiness is observed, not when staging finishes.
    /// Explorer requires an applied position from this offer. Finder requires
    /// its own still-live local gesture, not a position supplied by the peer.
    pub fn native_ready(&mut self, ticket: Ticket, current: Gesture) -> bool {
        self.current(ticket, current, LocalDirection::Receive) && self.transfer.drag.native_ready()
    }

    pub fn source_ready(&mut self, ticket: Ticket, current: Gesture) -> bool {
        self.current(ticket, current, LocalDirection::Send) && self.transfer.drag.source_ready()
    }

    /// Only Finder → Explorer sends a position; no input effect is attached.
    pub fn update_position(
        &mut self,
        ticket: Ticket,
        current: Gesture,
        position: Position,
    ) -> bool {
        self.current(ticket, current, LocalDirection::Send) && self.transfer.drag.position(position)
    }

    /// Apply only to the still-owned native target. A rejection retires the
    /// gesture instead of leaving a previous destination eligible for release.
    pub fn apply_position(
        &mut self,
        ticket: Ticket,
        current: Gesture,
        apply: impl FnOnce(Position) -> bool,
    ) -> bool {
        if !self.current(ticket, current, LocalDirection::Receive) {
            return false;
        }
        let applied = self.transfer.drag.apply_position(apply);
        if self.transfer.drag.cancelled() {
            self.transfer.cancel();
        }
        applied
    }

    /// Call only for the explicit drop of the original source gesture. A
    /// generic button-up or loss of the gesture must call `cancel` instead.
    /// Supply the final mapped Finder point, or `None` for an Explorer source.
    pub fn release_source(
        &mut self,
        ticket: Ticket,
        current: Gesture,
        drop_at: Option<Position>,
    ) -> bool {
        if !self.current(ticket, current, LocalDirection::Send) {
            return false;
        }
        if !self.transfer.drag.release(drop_at) {
            if self.transfer.drag.cancelled() {
                self.transfer.cancel();
            }
            return false;
        }
        self.transfer.release_deadline = Some(Instant::now() + TURN);
        true
    }

    /// Consume the peer's explicit release at the native decision point, never
    /// as a queued action. A staging receipt or local release cannot grant it.
    pub fn request_drop(&mut self, ticket: Ticket, current: Gesture) -> bool {
        if !self.current(ticket, current, LocalDirection::Receive)
            || !self.transfer.drag.request_drop()
        {
            return false;
        }
        self.transfer.release_deadline = None;
        true
    }

    /// Report the actual native destination outcome after the authorized drop.
    pub fn finish(&mut self, ticket: Ticket, current: Gesture, outcome: Outcome) -> bool {
        if !self.current(ticket, current, LocalDirection::Receive)
            || !self.transfer.drag.finish(outcome)
        {
            return false;
        }
        self.transfer.files.take_received();
        true
    }

    pub fn take_outcome(&mut self, ticket: Ticket) -> Option<Outcome> {
        if !self.lane.drag_live() {
            self.cancel();
            return None;
        }
        self.transfer.drag.take_outcome(ticket)
    }

    fn current(&mut self, ticket: Ticket, current: Gesture, direction: LocalDirection) -> bool {
        self.transfer.expire_release();
        if self.lane.drag_live()
            && self.transfer.drag.matches(ticket, current)
            && ticket.direction == direction
        {
            return true;
        }
        if self.transfer.drag.binding().is_some() {
            self.cancel();
        }
        false
    }

    pub fn progress(&self) -> (Snapshot, Snapshot) {
        (self.transfer.files.upload(), self.transfer.files.download())
    }

    pub fn is_cancelled(&self) -> bool {
        !self.lane.drag_live() || self.transfer.drag.cancelled()
    }

    /// Synchronously revoke local drag effects. While the lane remains live,
    /// the next exchange sends the bound cancellation; otherwise reset closes it.
    pub fn cancel(&mut self) {
        self.transfer.cancel();
    }

    /// `allowed` is the current view/admission guard, not a generic input grant.
    /// If it is revoked, do not flush queued authority, even for an old gesture.
    pub async fn exchange(&mut self, allowed: impl Fn() -> bool) -> Result<(), FileError> {
        let result = self.lane.exchange_drag(&mut self.transfer, allowed).await;
        if result.is_err() {
            self.lane.retire();
            self.cancel();
        }
        result
    }
}

pub(super) struct DragTransfer {
    files: FileEngine,
    drag: Drag,
    origin: Origin,
    // Bound a queued source release and the receiver's native decision window.
    release_deadline: Option<Instant>,
}

impl DragTransfer {
    pub(super) fn directions(&self) -> Directions {
        self.files.directions()
    }

    fn cancel(&mut self) {
        self.drag.cancel();
        self.discard_transfer();
    }

    fn discard_transfer(&mut self) {
        self.release_deadline = None;
        self.files.cancel_download();
        self.files.cancel_upload();
        self.files.take_received();
    }

    fn expire_release(&mut self) {
        if self
            .release_deadline
            .is_some_and(|end| Instant::now() >= end)
        {
            self.cancel();
        }
    }

    fn check_transfer(&mut self) {
        if let Some(binding) = self.drag.binding() {
            let phase = if binding.origin == self.origin {
                self.files.upload().phase
            } else {
                self.files.download().phase
            };
            if matches!(phase, Phase::Cancelled | Phase::Failed) {
                self.cancel();
            }
        }
    }

    pub(super) fn outbound(&mut self, turn: u64) -> (Record, Option<Signal>) {
        self.expire_release();
        let file = if self.drag.cancelled() {
            Record::Idle
        } else {
            let file = self.files.outbound();
            self.check_transfer();
            if self.drag.cancelled() {
                Record::Idle
            } else {
                file
            }
        };
        let signal = self.drag.outbound(turn);
        if signal.is_some_and(|s| s.event == Event::Release) {
            self.release_deadline = None;
        }
        (file, signal)
    }

    pub(super) fn inbound(
        &mut self,
        file: Record,
        signal: Option<Signal>,
        turn: u64,
    ) -> Result<(), FileError> {
        self.expire_release();
        if self.drag.cancelled() {
            // Nothing on this lane can revive the cancelled gesture.
            return Ok(());
        }
        let begin = matches!(file, Record::Begin { .. });
        if begin != signal.is_some_and(|s| s.event == Event::Bind) {
            return Err(FileError::Protocol);
        }
        if let Some(signal) = signal {
            if begin {
                if !self.drag.inbound(signal, turn) {
                    return Err(FileError::Protocol);
                }
            } else if self.drag.binding() != Some(signal.binding) {
                return Err(FileError::Protocol);
            }
            match signal.event {
                Event::Release | Event::Cancel | Event::Complete(_) if !file.idle() => {
                    return Err(FileError::Protocol);
                }
                Event::Ready(_) if !matches!(file, Record::Idle | Record::Verified(_)) => {
                    return Err(FileError::Protocol);
                }
                _ => {}
            }
        }
        self.check_file(&file)?;
        self.files.inbound(file)?;
        if let Some(signal) = signal.filter(|_| !begin) {
            if (matches!(signal.event, Event::Ready(_))
                && self.files.upload().phase != Phase::Verified)
                || !self.drag.inbound(signal, turn)
            {
                return Err(FileError::Protocol);
            }
            if signal.event == Event::Release {
                self.release_deadline = Some(Instant::now() + TURN);
            }
        }
        if self.drag.cancelled() {
            self.discard_transfer();
        } else {
            self.check_transfer();
        }
        Ok(())
    }

    fn check_file(&self, file: &Record) -> Result<(), FileError> {
        let (offer, from_source) = match *file {
            Record::Idle => return Ok(()),
            Record::Begin { offer, .. }
            | Record::Entries { offer, .. }
            | Record::End { offer, .. }
            | Record::Chunk { offer, .. }
            | Record::FileEnd { offer, .. }
            | Record::Finish(offer)
            | Record::SenderCancel(offer) => (offer, true),
            Record::Accept(offer) | Record::ReceiverCancel(offer) | Record::Verified(offer) => {
                (offer, false)
            }
        };
        if self
            .drag
            .binding()
            .is_some_and(|b| b.offer.get() == offer && (b.origin != self.origin) == from_source)
        {
            Ok(())
        } else {
            Err(FileError::Protocol)
        }
    }
}
