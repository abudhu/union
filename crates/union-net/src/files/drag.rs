//! Drag-specific authorization around the same admitted file lane and engine.
//! No clipboard source or output operation is available on this adapter.
use std::{num::NonZeroU64, path::PathBuf};

use union_core::drag::{Drag, Gesture, LocalDirection, Ticket};

use super::{
    Destination, FileEngine, FileError, FileLane, Manifest, Offer, Phase, Snapshot, Source,
};

pub struct DragCopy {
    lane: FileLane,
    files: FileEngine,
    drag: Drag,
    active: Option<Ticket>,
    drop_requested: bool,
}

impl DragCopy {
    pub async fn negotiate(mut lane: FileLane) -> Result<Self, FileError> {
        let info = lane.drag_info().ok_or(FileError::Unavailable)?;
        let permissions = lane.negotiate().await?;
        Ok(Self {
            lane,
            files: FileEngine::new(permissions),
            drag: Drag::new(info.session, info.generation, permissions),
            active: None,
            drop_requested: false,
        })
    }

    /// The caller obtained the selection from the exact live native gesture,
    /// with local permission to offer it. This does not open a destination.
    pub fn offer_selection(
        &mut self,
        current: Gesture,
        source: Box<dyn Source>,
    ) -> Result<Ticket, FileError> {
        if !self.lane.is_live() || self.active.is_some() || self.files.offer().is_some() {
            return Err(FileError::Unavailable);
        }
        let id = self.files.send(source)?;
        let ticket = Ticket {
            gesture: current,
            offer: NonZeroU64::new(id).unwrap(),
            direction: LocalDirection::Send,
        };
        if !self.drag.offer(ticket) {
            self.files.cancel_upload();
            return Err(FileError::Unavailable);
        }
        self.active = Some(ticket);
        Ok(ticket)
    }

    pub fn pending(&self) -> Option<Offer<'_>> {
        if !self.lane.is_live() || self.active.is_some() {
            return None;
        }
        self.files.offer()
    }

    /// Called only on affirmative local review of this exact offer, while the
    /// view and gesture remain current. Stage creation is still engine-owned.
    pub fn accept(
        &mut self,
        current: Gesture,
        id: NonZeroU64,
        make: impl FnOnce(&Manifest) -> std::io::Result<Box<dyn Destination>>,
    ) -> Result<Ticket, FileError> {
        if !self.pending().is_some_and(|offer| offer.id == id.get()) {
            return Err(FileError::Unavailable);
        }
        let ticket = Ticket {
            gesture: current,
            offer: id,
            direction: LocalDirection::Receive,
        };
        if !self.drag.offer(ticket) || !self.drag.approve(ticket) {
            return Err(FileError::Unavailable);
        }
        if let Err(error) = self.files.accept(id.get(), make) {
            self.drag.cancel();
            return Err(error);
        }
        self.active = Some(ticket);
        Ok(ticket)
    }

    /// No consumer may cache a stale pointer: only the current native dispatch
    /// can turn verified roots into a drag source. This succeeds at most once.
    pub fn begin_native(&mut self, ticket: Ticket, current: Gesture) -> Option<&[PathBuf]> {
        if !self.lane.is_live()
            || self.active != Some(ticket)
            || ticket.direction != LocalDirection::Receive
            || self.files.download().phase != Phase::Verified
        {
            return None;
        }
        if current == ticket.gesture {
            self.drag.verified(ticket);
        }
        if self.drag.begin_native(ticket, current) {
            self.files.received()
        } else {
            None
        }
    }

    pub fn request_drop(&mut self, ticket: Ticket, current: Gesture) -> bool {
        if !self.lane.is_live()
            || self.active != Some(ticket)
            || current != ticket.gesture
            || self.drop_requested
        {
            return false;
        }
        if !self.drag.request_drop(ticket, current) {
            self.cancel();
            return false;
        }
        self.drop_requested = true;
        true
    }

    pub fn finish(&mut self, ticket: Ticket) -> bool {
        if !self.lane.is_live() || self.active != Some(ticket) || !self.drag.finish(ticket) {
            return false;
        }
        self.files.take_received();
        self.active = None;
        self.drop_requested = false;
        true
    }

    pub fn progress(&self) -> (Snapshot, Snapshot) {
        (self.files.upload(), self.files.download())
    }

    /// Losing the gesture permanently retires the optional drag lane. It cannot
    /// replay the old commit after re-entry. No effect on base control/video.
    pub fn cancel(&mut self) {
        self.lane.retire();
        self.active = None;
        self.drop_requested = false;
        self.drag.cancel();
        self.files.cancel_download();
        self.files.cancel_upload();
        self.files.take_received();
    }

    pub async fn exchange(&mut self, allowed: impl Fn() -> bool) -> Result<(), FileError> {
        let result = self.lane.exchange(&mut self.files, allowed).await;
        if result.is_err() {
            self.cancel();
        }
        result
    }

    /// The source no longer owns the original gesture. A successful staging
    /// receipt permits releasing that local selection, but is not a native
    /// destination success receipt. Releasing early cancels the optional lane.
    pub fn release_source(&mut self, ticket: Ticket, current: Gesture) -> bool {
        if !self.lane.is_live()
            || self.active != Some(ticket)
            || ticket.direction != LocalDirection::Send
            || current != ticket.gesture
        {
            return false;
        }
        if self.files.upload().phase != Phase::Verified {
            self.cancel();
            return false;
        }
        self.active = None;
        self.drag.cancel();
        true
    }
}
