//! Serial encoder-to-transport handoff for one authenticated generation.
use crate::stream::{Produced, Stamp};
use std::fmt;
use union_core::video::{
    AccessUnit, FRAME_AGE_LIMIT_US, Submission, VideoError, VideoScope, VideoSender,
};
use union_net::{DataWriter, VideoClock, VideoFailure, VideoWriteAgeEdge, VideoWriter};

#[derive(Debug)]
pub enum WriterError {
    State(&'static str),
    Core(VideoError),
    Transport(VideoFailure),
}
impl fmt::Display for WriterError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::State(detail) => out.write_str(detail),
            Self::Core(error) => write!(out, "core video sender: {error:?}"),
            Self::Transport(error) => error.fmt(out),
        }
    }
}
impl std::error::Error for WriterError {}
impl From<VideoFailure> for WriterError {
    fn from(error: VideoFailure) -> Self {
        Self::Transport(error)
    }
}
impl From<VideoError> for WriterError {
    fn from(error: VideoError) -> Self {
        Self::Core(error)
    }
}

type Result<T> = std::result::Result<T, WriterError>;

/// The rejecting operation on a sequence-zero publish that returned FrameAge.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FirstAuPublishAgeEdge {
    WriterAgeCheck,
    ConfigPollWrite,
    ConfigCommit,
    SequenceZeroReservation,
    AuPollWrite,
    AuFencedCommit,
}

/// The writer and its core FIFO stay with the serial production driver. It
/// may hand off at most one frame to the encoder, only after `begin`, and
/// must wait for `publish` to complete before preparing/submitting another.
/// Never replay a submission or publish. Only an expired, still private
/// successor bootstrap can yield its slot after verified encoder shutdown.
/// Otherwise cancel the binding, quiesce hardware and release the ticket.
pub struct ProducerWriter {
    writer: Option<VideoWriter>,
    order: Order,
    clock: VideoClock,
}
impl ProducerWriter {
    /// Capture the verified scope and use the exact same epoch as frame creation.
    pub fn bind(lane: DataWriter, clock: VideoClock) -> Result<Self> {
        let writer = lane.into_video(clock)?;
        let order = Order::new(writer.scope())?;
        Ok(Self {
            writer: Some(writer),
            order,
            clock,
        })
    }

    pub fn scope(&self) -> VideoScope {
        self.order.scope
    }

    /// Give the already-created frame's stamp, not an output-time stamp.
    /// Only sequence zero can enter native work before configuration: some
    /// hardware exposes its SPS/PPS only with the first output sample.
    pub fn begin(&mut self, stamp: Stamp) -> Result<u64> {
        self.order.begin(stamp, self.clock.now_us()?)
    }

    /// Recheck the local reservation and original capture age immediately
    /// before the native call. The owner separately checks live authority.
    pub fn check_submission(&self) -> Result<()> {
        self.order.check_submission(self.clock.now_us()?)
    }

    /// After verified discard-close only. The sender has not even installed
    /// a config yet. Preserve both the lane deadline and capture watermark.
    pub fn discard_expired_bootstrap(&mut self) -> Result<()> {
        self.order.discard_bootstrap(self.clock.now_us()?)
    }

    /// Local fragment progress after dropping a pending AU, before cancel.
    /// Not an acknowledgment from the peer.
    pub fn pending_au_progress(&self) -> Option<union_net::VideoAuProgress> {
        self.writer.as_ref()?.pending_au_progress()
    }

    /// Consume the exact checked hardware output. Config always precedes the
    /// bootstrap AU. Neither a dropped future nor an error permits replay.
    pub async fn publish(&mut self, produced: Produced) -> Result<()> {
        self.publish_with_age_edge(produced, None).await
    }

    /// Same publish, optionally recording a rejecting sequence-zero age edge.
    /// Call with an empty slot and use it only with this call's FrameAge error.
    pub async fn publish_with_age_edge(
        &mut self,
        produced: Produced,
        observed: Option<&mut Option<FirstAuPublishAgeEdge>>,
    ) -> Result<()> {
        let mut observed = observed.filter(|_| self.order.next == 0);
        let observe = observed.is_some();
        let mut record = |edge| {
            if let Some(slot) = observed.as_deref_mut() {
                *slot = Some(edge);
            }
        };
        let pending = self
            .order
            .start_publish(self.clock.now_us()?)
            .inspect_err(|error| {
                if matches!(error, WriterError::Transport(VideoFailure::FrameAge)) {
                    record(FirstAuPublishAgeEdge::WriterAgeCheck);
                }
            })?;
        let mut write_edge = None;
        let writer = self
            .writer
            .as_mut()
            .ok_or(WriterError::State("video writer retired"))?;
        let au = match &produced {
            Produced::Bootstrap { config, first } if pending.sequence == 0 => {
                let config = config.record().map_err(WriterError::State)?;
                let au = first.record().map_err(WriterError::State)?;
                self.order.match_output(au)?;
                if config.meta().generation != self.order.scope.video_generation
                    || config.meta().config_id != au.meta().config_id
                    || config.codec() != au.codec()
                    || !au.meta().keyframe
                {
                    return Err(WriterError::State(
                        "config and first IDR do not match bound bootstrap",
                    ));
                }
                // The bootstrap reservation cannot precede this send. Bound
                // that exceptional wait by the same original age as the AU.
                let sent = writer
                    .send_bootstrap_config_with_age_edge(
                        &mut self.order.sender,
                        config,
                        pending.stamp.capture_us,
                        observe.then_some(&mut write_edge),
                    )
                    .await;
                if let Some(edge) = write_edge {
                    record(match edge {
                        VideoWriteAgeEdge::PollWrite => FirstAuPublishAgeEdge::ConfigPollWrite,
                        VideoWriteAgeEdge::Commit => FirstAuPublishAgeEdge::ConfigCommit,
                    });
                }
                sent?;
                let ticket = writer
                    .reserve_bootstrap(&mut self.order.sender, pending.stamp.capture_us)
                    .inspect_err(|error| {
                        if matches!(error, VideoFailure::FrameAge) {
                            record(FirstAuPublishAgeEdge::SequenceZeroReservation);
                        }
                    })
                    .map_err(|error| match error {
                        VideoFailure::Codec(error) => WriterError::Core(error),
                        error => WriterError::Transport(error),
                    })?
                    .ok_or(WriterError::State("core refused native reservation"))?;
                // Custody starts with the reservation, not the AU write.
                // Keep the ticket even if the lane is revoked before send.
                self.order.attach_ticket(ticket)?;
                au
            }
            Produced::Frame(frame) if pending.sequence != 0 => {
                let au = frame.record().map_err(WriterError::State)?;
                self.order.match_output(au)?;
                au
            }
            _ => return Err(WriterError::State("unexpected native bootstrap/AU order")),
        };
        let ticket = self.order.ticket()?;
        // send_au reconciles the actual AU with this FIFO head and checks age
        // at each write poll and commit. The ticket stays held until delivery.
        let sent = writer
            .send_au_with_age_edge(
                &mut self.order.sender,
                ticket,
                au,
                observe.then_some(&mut write_edge),
            )
            .await;
        if let Some(edge) = write_edge {
            record(match edge {
                VideoWriteAgeEdge::PollWrite => FirstAuPublishAgeEdge::AuPollWrite,
                VideoWriteAgeEdge::Commit => FirstAuPublishAgeEdge::AuFencedCommit,
            });
        }
        sent.map_err(|error| pending.au_failure(error, || self.clock.now_us()))?;
        self.order.delivered()
    }

    /// Reset the bound lane and retire the reference chain, keeping its ticket.
    pub fn cancel(&mut self) -> Result<()> {
        drop(self.writer.take());
        self.order.cancel()
    }

    /// Call only after native input/output work and the encoder are closed.
    /// A failed/unverified native close must not authorize ticket release.
    pub fn release_after_native_close(&mut self) -> Result<()> {
        self.order.release_after_native_close()
    }

    /// Clean EOF after a complete chain and native drain, never a partial AU.
    pub async fn finish(mut self) -> Result<()> {
        if self.order.next == 0 || self.order.pending.is_some() || self.order.retired {
            return Err(WriterError::State(
                "cannot finish an incomplete or retired video chain",
            ));
        }
        Ok(self
            .writer
            .take()
            .ok_or(WriterError::State("video writer retired"))?
            .finish()
            .await?)
    }
}

#[derive(Clone, Copy)]
struct Pending {
    stamp: Stamp,
    sequence: u64,
    ticket: Option<Submission>,
    publishing: bool,
}
impl Pending {
    fn au_failure(
        self,
        error: VideoFailure,
        now: impl FnOnce() -> std::result::Result<u64, VideoError>,
    ) -> WriterError {
        // Only this serialized send holds the just-reserved active head.
        // check_output can retire it on age before the transport age fence
        // runs. Never infer that from an arbitrary lane or bootstrap error.
        if self.sequence != 0
            && matches!(error, VideoFailure::Codec(VideoError::Retired))
            && let Ok(at) = now()
            && matches!(
                self.check_age(at),
                Err(WriterError::Transport(VideoFailure::FrameAge))
            )
        {
            return VideoFailure::FrameAge.into();
        }
        error.into()
    }

    fn check_age(self, now: u64) -> Result<()> {
        let age = now
            .checked_sub(self.stamp.capture_us)
            .ok_or(VideoError::Timestamp)?;
        if age > FRAME_AGE_LIMIT_US {
            return Err(VideoFailure::FrameAge.into());
        }
        Ok(())
    }
}

struct Order {
    sender: VideoSender<()>,
    scope: VideoScope,
    next: u64,
    last_capture: Option<u64>,
    pending: Option<Pending>,
    retired: bool,
    replaced_bootstrap: bool,
}
impl Order {
    fn new(scope: VideoScope) -> Result<Self> {
        Ok(Self {
            sender: VideoSender::new(scope)?,
            scope,
            next: 0,
            last_capture: None,
            pending: None,
            retired: false,
            replaced_bootstrap: false,
        })
    }

    fn begin(&mut self, stamp: Stamp, now: u64) -> Result<u64> {
        if self.retired || self.pending.is_some() {
            return Err(WriterError::State(
                "submission requires a live binding with no pending reference",
            ));
        }
        stamp.native().map_err(WriterError::State)?;
        if self
            .last_capture
            .is_some_and(|last| stamp.capture_us <= last)
        {
            return Err(VideoError::Timestamp.into());
        }
        let pending = Pending {
            stamp,
            sequence: self.next,
            ticket: None,
            publishing: false,
        };
        pending.check_age(now)?;
        self.pending = Some(pending);
        self.last_capture = Some(stamp.capture_us);
        if self.next != 0 {
            self.reserve(now)?;
        }
        Ok(self.next)
    }

    fn pending(&self) -> Result<Pending> {
        self.pending
            .filter(|_| !self.retired)
            .ok_or(WriterError::State("no live native submission"))
    }

    fn reserve(&mut self, now: u64) -> Result<Submission> {
        let pending = self.pending()?;
        if pending.ticket.is_some() {
            return Err(WriterError::State("native reference already has a ticket"));
        }
        pending.check_age(now)?;
        self.sender
            .offer(self.scope, pending.stamp.capture_us, ())?;
        let (ticket, ()) = self
            .sender
            .submit(self.scope, now)?
            .ok_or(WriterError::State("core refused native reservation"))?;
        self.attach_ticket(ticket)
    }

    fn attach_ticket(&mut self, ticket: Submission) -> Result<Submission> {
        self.pending
            .as_mut()
            .expect("pending native reference")
            .ticket = Some(ticket);
        self.ticket()
    }

    fn ticket(&self) -> Result<Submission> {
        let pending = self.pending()?;
        pending
            .ticket
            .filter(|ticket| {
                ticket.scope() == self.scope
                    && ticket.sequence() == pending.sequence
                    && ticket.capture_us() == pending.stamp.capture_us
            })
            .ok_or(WriterError::State(
                "no matching core FIFO ticket for native reference",
            ))
    }

    fn check_submission(&self, now: u64) -> Result<()> {
        let pending = self.pending()?;
        if pending.publishing {
            return Err(WriterError::State("reference already entered publish"));
        }
        pending.check_age(now)?;
        if pending.sequence != 0 {
            self.ticket()?;
        }
        Ok(())
    }

    fn discard_bootstrap(&mut self, now: u64) -> Result<()> {
        let pending = self.pending()?;
        if self.scope.video_generation == union_core::session::INITIAL_GENERATION
            || self.replaced_bootstrap
            || pending.sequence != 0
            || pending.ticket.is_some()
            || pending.publishing
            || !matches!(
                pending.check_age(now),
                Err(WriterError::Transport(VideoFailure::FrameAge))
            )
        {
            return Err(WriterError::State(
                "not an expired private successor bootstrap",
            ));
        }
        self.replaced_bootstrap = true;
        self.pending = None;
        Ok(())
    }

    fn start_publish(&mut self, now: u64) -> Result<Pending> {
        self.check_submission(now)?;
        let pending = self.pending.as_mut().expect("checked pending reference");
        pending.publishing = true;
        Ok(*pending)
    }

    fn match_output(&self, au: AccessUnit<'_>) -> Result<()> {
        let pending = self.pending()?;
        let meta = au.meta();
        if meta.generation != self.scope.video_generation
            || meta.sequence != pending.sequence
            || meta.capture_us != pending.stamp.capture_us
            || meta.duration_us != pending.stamp.duration_us
        {
            return Err(WriterError::State(
                "native AU does not match the reserved frame",
            ));
        }
        Ok(())
    }

    fn delivered(&mut self) -> Result<()> {
        self.next = self
            .next
            .checked_add(1)
            .ok_or(VideoError::SequenceExhausted)?;
        self.pending = None;
        Ok(())
    }

    fn cancel(&mut self) -> Result<()> {
        self.sender.retire(self.scope)?;
        self.retired = true;
        Ok(())
    }

    fn release_after_native_close(&mut self) -> Result<()> {
        if !self.retired {
            return Err(WriterError::State(
                "cancel writer before releasing native ticket",
            ));
        }
        if let Some(ticket) = self.pending.and_then(|pending| pending.ticket) {
            self.sender.release_retired(ticket)?;
        }
        self.pending = None;
        Ok(())
    }
}

#[cfg(test)]
#[path = "writer_tests.rs"]
mod tests;
