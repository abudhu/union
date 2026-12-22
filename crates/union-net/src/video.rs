//! Typed codec records on a freshly verified B2 video lane. Each record starts
//! in its own B2 body with a BE u32 length (core prefix + body, not the length
//! word), followed by the exact core bytes. Every nonfinal B2 body is 16 KiB;
//! the final body has exactly the remaining bytes. There are no additional
//! continuation headers or bytes shared between records. B2 frame numbers
//! order fragments; the core AU sequence orders pictures.
use std::{fmt, pin::Pin, task::Context, time::Duration};

use tokio::time::{Instant, Sleep, sleep_until, timeout_at};
use union_core::video::{
    AccessUnit, CONFIG_PREFIX_LEN, CodecConfig, FRAME_AGE_LIMIT_US, FRAME_PREFIX_LEN, MAX_AU_BYTES,
    MAX_PARAMETER_SET_BYTES, Record, Submission, VideoError, VideoScope, VideoSender,
};

use crate::{
    DataFrame, DataReader, DataWriter, MAX_DATA_BODY, PresentationAuthority, StreamFailure,
    session::IO_LIMIT,
    streams::{VideoWriteDeadline, video_write_error},
};

const LENGTH_LEN: usize = 4;
const MAX_RECORD_LEN: usize = FRAME_PREFIX_LEN + MAX_AU_BYTES;

#[derive(Debug, thiserror::Error)]
pub enum VideoFailure {
    #[error(transparent)]
    Stream(#[from] StreamFailure),
    #[error("video record: {0:?}")]
    Codec(VideoError),
    #[error("binding requires a fresh B2 video lane")]
    NotFreshVideo,
    #[error("submission belongs to another video binding")]
    Scope,
    #[error("noncanonical video fragment length")]
    FragmentLength,
    #[error("video lane ended inside a logical record")]
    TruncatedRecord,
    #[error("logical video record read deadline")]
    ReadDeadline,
    #[error("outstanding video frame exceeded its age budget")]
    FrameAge,
}
impl VideoFailure {
    /// Whether this failure records the peer's retired-lane read reset. This
    /// is not a generation transition or proof of the caller's lane scope.
    pub fn is_retired_lane_reset(&self) -> bool {
        matches!(self, Self::Stream(error) if error.is_retired_read_reset())
    }
}
/// The typed record operation that returned `VideoFailure::FrameAge`.
/// Neither edge records whether a write happened or returned Pending.
#[derive(Clone, Copy, Debug)]
pub enum VideoWriteAgeEdge {
    PollWrite,
    Commit,
}

impl VideoWriteAgeEdge {
    fn observe<T>(
        self,
        result: Result<T, VideoFailure>,
        observed: &mut Option<&mut Option<Self>>,
    ) -> Result<T, VideoFailure> {
        result.inspect_err(|error| {
            if matches!(error, VideoFailure::FrameAge)
                && let Some(edge) = observed.as_deref_mut()
            {
                *edge = Some(self);
            }
        })
    }
}

impl From<VideoError> for VideoFailure {
    fn from(error: VideoError) -> Self {
        Self::Codec(error)
    }
}

/// One host monotonic epoch. Stamp captures and pass this same clock's
/// `now_us` to all core sender operations; retain the epoch across generation
/// changes. Like the transport timers, it uses Tokio's monotonic clock.
#[derive(Clone, Copy, Debug)]
pub struct VideoClock(Instant);
impl Default for VideoClock {
    fn default() -> Self {
        Self::new()
    }
}
impl VideoClock {
    pub fn new() -> Self {
        Self(Instant::now())
    }

    pub fn now_us(self) -> Result<u64, VideoError> {
        self.us_at(Instant::now())
    }

    fn us_at(self, now: Instant) -> Result<u64, VideoError> {
        now.checked_duration_since(self.0)
            .and_then(|elapsed| elapsed.as_micros().try_into().ok())
            .ok_or(VideoError::Timestamp)
    }

    fn age_deadline(self, capture_us: u64) -> Result<Instant, VideoError> {
        // Core accepts exactly FRAME_AGE_LIMIT_US; wake on the first invalid
        // integer microsecond in the same epoch used for check_output.
        capture_us
            .checked_add(FRAME_AGE_LIMIT_US + 1)
            .and_then(|at| self.0.checked_add(Duration::from_micros(at)))
            .ok_or(VideoError::Timestamp)
    }
}

struct BootstrapDeadline {
    clock: VideoClock,
    capture_us: u64,
    writes: VideoWriteDeadline,
}

impl BootstrapDeadline {
    fn new(
        clock: VideoClock,
        capture_us: u64,
        bootstrap_end: Option<Instant>,
    ) -> Result<Self, VideoError> {
        Ok(Self {
            clock,
            capture_us,
            writes: VideoWriteDeadline {
                age: Some(clock.age_deadline(capture_us)?),
                bootstrap_end,
            },
        })
    }

    fn check(&self) -> Result<(), VideoFailure> {
        let now = Instant::now();
        if self.clock.us_at(now)? < self.capture_us {
            return Err(VideoError::Timestamp.into());
        }
        self.writes.check(|| now).map_err(video_write_error)
    }

    fn poll(&self, wake: Pin<&mut Sleep>, cx: &mut Context<'_>) -> Result<(), VideoFailure> {
        // The timer wakes a stalled fragment. The clock, not timer readiness,
        // is the authority on the microsecond boundary on every poll.
        let _ = wake.poll(cx);
        self.check()
    }
}

impl DataWriter {
    /// Consume the freshly opened B2 video lane for typed I/O. The verified
    /// session and B2 control generation become immutable scope;
    /// this adapter uses that same generation for video.
    pub fn into_video(self, clock: VideoClock) -> Result<VideoWriter, VideoFailure> {
        let scope = self.video_scope()?;
        let bootstrap_end = self.bootstrap_end;
        Ok(VideoWriter {
            lane: Some(self),
            scope,
            clock,
            bootstrap_end,
            config_sent: false,
            bootstrap_reserved: false,
            pending_au: None,
        })
    }
}

impl DataReader {
    /// Consume the freshly accepted B2 video lane for typed I/O.
    /// Dispatch `DataStreams::accept()` by `kind()` first; bulk keeps its
    /// existing reader. No media byte contributes to the resulting scope.
    pub fn into_video(self) -> Result<VideoReader, VideoFailure> {
        let (scope, interactive) = self.video_scope()?;
        let authority = self.presentation_authority()?;
        Ok(VideoReader {
            lane: Some(self),
            scope,
            authority,
            phase: if interactive {
                ReadPhase::Config
            } else {
                ReadPhase::Bounded
            },
        })
    }
}

/// Local observations for one AU, not a count of bytes sent or received.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VideoAuProgress {
    /// Whole fragments accepted locally. The pending fragment may be partly written.
    pub completed_fragments: usize,
    /// Polls returning Pending across all fragment sends for this AU.
    pub pending_polls: u64,
}

impl VideoAuProgress {
    async fn fragment(
        &mut self,
        pending: &mut Option<Self>,
        send: impl Future<Output = Result<(), VideoFailure>>,
    ) -> Result<(), VideoFailure> {
        let mut send = std::pin::pin!(send);
        let result = std::future::poll_fn(|cx| {
            let result = send.as_mut().poll(cx);
            if result.is_pending() {
                self.pending_polls = self.pending_polls.saturating_add(1);
                *pending = Some(*self);
            }
            result
        })
        .await;
        // Cancellation skips this point, leaving the last Pending snapshot.
        *pending = None;
        result?;
        self.completed_fragments += 1;
        Ok(())
    }
}

/// Local writer for one authorized video generation. Use one persistent core
/// sender per session. A started record error or cancellation resets the B2
/// lane and retires only its bound sender scope; after native work quiesces,
/// the caller releases outstanding tickets in FIFO order. Only verified
/// control may authorize a successor.
pub struct VideoWriter {
    lane: Option<DataWriter>,
    scope: VideoScope,
    clock: VideoClock,
    bootstrap_end: Option<Instant>,
    config_sent: bool,
    bootstrap_reserved: bool,
    pending_au: Option<VideoAuProgress>,
}
impl VideoWriter {
    pub fn scope(&self) -> VideoScope {
        self.scope
    }

    /// Progress left by dropping an AU send while a fragment was Pending.
    /// Completed and failed sends leave no snapshot. A new AU attempt clears it.
    pub fn pending_au_progress(&self) -> Option<VideoAuProgress> {
        self.pending_au
    }

    /// After encoder semantic/device checks, register and send this exact
    /// configuration once, before the first encoder submission on the lane.
    /// Do not separately install this config on the core sender.
    pub async fn send_config<T>(
        &mut self,
        sender: &mut VideoSender<T>,
        config: CodecConfig<'_>,
    ) -> Result<(), VideoFailure> {
        self.send_config_inner(sender, config, None, None).await
    }

    /// Send the exact verified config obtained with the first hardware output.
    /// `capture_us` is that first AU's capture stamp from this writer's clock.
    /// In addition to transport limits, the config write and commit must be
    /// within the first frame's age budget. Do not retry an attempted write.
    pub async fn send_bootstrap_config<T>(
        &mut self,
        sender: &mut VideoSender<T>,
        config: CodecConfig<'_>,
        capture_us: u64,
    ) -> Result<(), VideoFailure> {
        self.send_bootstrap_config_with_age_edge(sender, config, capture_us, None)
            .await
    }

    /// Same send, optionally recording only the rejecting age edge. Start
    /// with an empty slot; unrelated results leave it unchanged.
    pub async fn send_bootstrap_config_with_age_edge<T>(
        &mut self,
        sender: &mut VideoSender<T>,
        config: CodecConfig<'_>,
        capture_us: u64,
        observed: Option<&mut Option<VideoWriteAgeEdge>>,
    ) -> Result<(), VideoFailure> {
        let deadline = BootstrapDeadline::new(self.clock, capture_us, self.bootstrap_end)?;
        self.send_config_inner(sender, config, Some(deadline), observed)
            .await
    }

    /// Reserve the sequence-zero reference on this writer's fresh unit sender
    /// after config has been sent. Pass the original capture stamp. The lane
    /// and its cutoff must still authorize this reservation, even if config
    /// completed on time. On failure, cancel the binding rather than retrying.
    pub fn reserve_bootstrap(
        &mut self,
        sender: &mut VideoSender<()>,
        capture_us: u64,
    ) -> Result<Option<Submission>, VideoFailure> {
        let deadline = self
            .bootstrap_end
            .map(|end| BootstrapDeadline::new(self.clock, capture_us, Some(end)))
            .transpose()?;
        self.lane
            .as_ref()
            .ok_or(StreamFailure::Closed)?
            .with_current(|| {
                if !self.config_sent {
                    return Err(VideoError::WrongConfig.into());
                }
                if self.bootstrap_reserved {
                    return Err(VideoError::WrongSequence.into());
                }
                // Sample once after obtaining the exact slot fence. Keep it
                // through the bounded, unit-valued core FIFO operations.
                let now = Instant::now();
                let now_us = self.clock.us_at(now)?;
                let age = now_us
                    .checked_sub(capture_us)
                    .ok_or(VideoError::Timestamp)?;
                if let Some(deadline) = deadline {
                    deadline.writes.check(|| now).map_err(video_write_error)?;
                } else if age > FRAME_AGE_LIMIT_US {
                    return Err(VideoFailure::FrameAge);
                }
                sender.offer(self.scope, capture_us, ())?;
                let ticket = sender
                    .submit(self.scope, now_us)?
                    .map(|(ticket, ())| ticket);
                self.bootstrap_reserved = ticket.is_some();
                Ok(ticket)
            })?
    }

    async fn send_config_inner<T>(
        &mut self,
        sender: &mut VideoSender<T>,
        config: CodecConfig<'_>,
        deadline: Option<BootstrapDeadline>,
        mut observed: Option<&mut Option<VideoWriteAgeEdge>>,
    ) -> Result<(), VideoFailure> {
        self.check_current()?;
        check_generation(self.scope, config.meta().generation)?;
        if self.config_sent {
            return Err(VideoError::WrongConfig.into());
        }
        let writes = deadline.as_ref().map_or(
            VideoWriteDeadline {
                age: None,
                bootstrap_end: self.bootstrap_end,
            },
            |limit| limit.writes,
        );
        // A rejected install hasn't written anything. Keep the current lane
        // available for its actual sender, except at a hard bootstrap cutoff.
        let installed = self
            .lane
            .as_ref()
            .ok_or(StreamFailure::Closed)?
            .with_current(|| {
                writes
                    .check_publish(Instant::now)
                    .map(|()| sender.install_config(self.scope, config))
            })?;
        match installed {
            Ok(result) => result?,
            Err(error) => {
                drop(SendRecord::new(&mut self.lane, sender, self.scope)?);
                return Err(video_write_error(error));
            }
        }
        let mut op = SendRecord::new(&mut self.lane, sender, self.scope)?;
        let lane = op.lane.as_mut().expect("send record owns lane");
        let prefix = config.prefix();
        let vps = config.vps().unwrap_or_default();
        let size = (vps.len() as u16).to_be_bytes();
        let vps_len = if vps.is_empty() {
            &[][..]
        } else {
            size.as_slice()
        };
        let len =
            (prefix.len() + vps_len.len() + vps.len() + config.sps().len() + config.pps().len())
                as u32;
        let wake = writes.at().map(sleep_until);
        tokio::pin!(wake);
        let sent = lane
            .send_video_fragment(
                &[
                    &len.to_be_bytes(),
                    &prefix,
                    vps_len,
                    vps,
                    config.sps(),
                    config.pps(),
                ],
                writes,
                |cx| {
                    if let Some(limit) = &deadline {
                        let wake = wake.as_mut().as_pin_mut().expect("bootstrap timer");
                        return limit.poll(wake, cx);
                    }
                    if let Some(wake) = wake.as_mut().as_pin_mut() {
                        let _ = wake.poll(cx);
                    }
                    Ok(())
                },
            )
            .await;
        VideoWriteAgeEdge::PollWrite.observe(sent, &mut observed)?;
        let committed = lane.with_current(|| -> Result<(), VideoFailure> {
            if let Some(limit) = &deadline {
                limit.check()?;
            } else {
                writes.check(Instant::now).map_err(video_write_error)?;
            }
            self.config_sent = true;
            Ok(())
        })?;
        VideoWriteAgeEdge::Commit.observe(committed, &mut observed)?;
        self.lane = Some(op.complete());
        Ok(())
    }

    /// Write the current FIFO head. Completion releases its ticket only once
    /// the entire record is accepted by the local writer, not remotely read.
    /// Across Pending, retain this exact future or drop it to reset the lane.
    pub async fn send_au<T>(
        &mut self,
        sender: &mut VideoSender<T>,
        ticket: Submission,
        au: AccessUnit<'_>,
    ) -> Result<(), VideoFailure> {
        self.send_au_with_age_edge(sender, ticket, au, None).await
    }

    /// Same send, optionally recording only the rejecting age edge. Start
    /// with an empty slot; unrelated results leave it unchanged.
    pub async fn send_au_with_age_edge<T>(
        &mut self,
        sender: &mut VideoSender<T>,
        ticket: Submission,
        au: AccessUnit<'_>,
        mut observed: Option<&mut Option<VideoWriteAgeEdge>>,
    ) -> Result<(), VideoFailure> {
        self.pending_au = None;
        self.check_current()?;
        // A delayed callback from another binding must not retire this lane.
        if ticket.scope() != self.scope {
            return Err(VideoFailure::Scope);
        }
        check_generation(self.scope, au.meta().generation)?;
        if !self.config_sent {
            return Err(VideoError::WrongConfig.into());
        }

        let mut op = SendRecord::new(&mut self.lane, sender, self.scope)?;
        let writes = VideoWriteDeadline {
            age: Some(self.clock.age_deadline(ticket.capture_us())?),
            bootstrap_end: self.bootstrap_end,
        };
        let wake = sleep_until(writes.at().expect("AU age deadline"));
        tokio::pin!(wake);
        let lane = op.lane.as_mut().expect("send record owns lane");
        let clock = self.clock;
        let mut before_poll = |cx: &mut Context<'_>| {
            poll_output_gate(wake.as_mut(), cx, op.sender, ticket, au, clock)
        };
        let prefix = au.prefix();
        let len = (prefix.len() + au.avcc().len()) as u32;
        let (first, rest) = au.avcc().split_at(
            au.avcc()
                .len()
                .min(MAX_DATA_BODY - LENGTH_LEN - prefix.len()),
        );
        let mut progress = VideoAuProgress::default();
        let sent = progress
            .fragment(
                &mut self.pending_au,
                lane.send_video_fragment(
                    &[&len.to_be_bytes(), &prefix, first],
                    writes,
                    &mut before_poll,
                ),
            )
            .await;
        VideoWriteAgeEdge::PollWrite.observe(sent, &mut observed)?;
        for fragment in rest.chunks(MAX_DATA_BODY) {
            let sent = progress
                .fragment(
                    &mut self.pending_au,
                    lane.send_video_fragment(&[fragment], writes, &mut before_poll),
                )
                .await;
            VideoWriteAgeEdge::PollWrite.observe(sent, &mut observed)?;
        }
        // Check the fresh timestamp outside the lock (it can drop a capture),
        // then commit the validated, unchanged sender under the B2 fence.
        let now = clock.now_us()?;
        op.sender.check_output(ticket, au, now)?;
        let committed = lane.with_current(|| -> Result<(), VideoFailure> {
            writes.check(Instant::now).map_err(video_write_error)?;
            op.sender.finish_delivered(ticket, now)?;
            Ok(())
        })?;
        VideoWriteAgeEdge::Commit.observe(committed, &mut observed)?;
        self.lane = Some(op.complete());
        if ticket.sequence() == 0 {
            self.bootstrap_end = None;
        }
        Ok(())
    }

    /// Finish at a logical record boundary and wait for QUIC acknowledgment.
    pub async fn finish(mut self) -> Result<(), VideoFailure> {
        Ok(self
            .lane
            .take()
            .ok_or(StreamFailure::Closed)?
            .finish_lane()
            .await?)
    }

    fn check_current(&self) -> Result<(), StreamFailure> {
        self.lane
            .as_ref()
            .ok_or(StreamFailure::Closed)?
            .with_current(|| ())
    }
}

fn poll_output_gate<T>(
    wake: Pin<&mut Sleep>,
    cx: &mut Context<'_>,
    sender: &mut VideoSender<T>,
    ticket: Submission,
    au: AccessUnit<'_>,
    clock: VideoClock,
) -> Result<(), VideoFailure> {
    // Wake even when there is no new QUIC credit or control event, and
    // always check the current time, including on an earlier credit wake.
    let _ = wake.poll(cx);
    Ok(sender.check_output(ticket, au, clock.now_us()?)?)
}

// Own the lane even between fragments. Dropping the B2 handle synchronously
// destroys the registered chunk job (or the idle stream between jobs).
struct SendRecord<'a, T> {
    lane: Option<DataWriter>,
    sender: &'a mut VideoSender<T>,
    scope: VideoScope,
}
impl<'a, T> SendRecord<'a, T> {
    fn new(
        slot: &mut Option<DataWriter>,
        sender: &'a mut VideoSender<T>,
        scope: VideoScope,
    ) -> Result<Self, StreamFailure> {
        let lane = slot.take().ok_or(StreamFailure::Closed)?;
        Ok(Self {
            lane: Some(lane),
            sender,
            scope,
        })
    }

    fn complete(mut self) -> DataWriter {
        self.lane.take().expect("completed record owns lane")
    }
}
impl<T> Drop for SendRecord<'_, T> {
    fn drop(&mut self) {
        if let Some(lane) = self.lane.take() {
            drop(lane);
            // A stale caller cannot retire or drop a successor's tickets.
            let _ = self.sender.retire(self.scope);
        }
    }
}

// Per accepted lane, never carried across a generation. A malformed
// bootstrap cannot relax the deadline, even before native admission.
#[derive(Clone, Copy)]
enum ReadPhase {
    Bounded,
    Config,
    FirstAu(u64, union_core::video::VideoCodec),
    Active(union_core::video::VideoCodec),
}

pub struct VideoReader {
    lane: Option<DataReader>,
    scope: VideoScope,
    authority: PresentationAuthority,
    phase: ReadPhase,
}
impl VideoReader {
    pub fn scope(&self) -> VideoScope {
        self.scope
    }

    /// Exact local owner of this accepted reader, independent of lane EOF.
    /// Its live control scope can advance; this reader's own scope cannot.
    pub fn presentation_authority(&self) -> PresentationAuthority {
        self.authority.clone()
    }

    /// Return a complete, structurally validated record with its immutable
    /// source scope. Native code must serialize this with decoder setup and
    /// submission: verify native config semantics before `install_config`,
    /// call `accept` before submitting an AU, and pass the record's scope to
    /// both. Never advance on media; retire with the bound scope on error,
    /// cancellation or end. Dropping a polled receive resets the lane.
    /// One deadline bounds all fragments. Only interactive lanes after
    /// config and the first IDR may wait idle before the next header byte.
    pub async fn receive(&mut self) -> Result<Option<ReceivedVideo>, VideoFailure> {
        let mut lane = self.lane.take().ok_or(StreamFailure::Closed)?;
        let mut first = if matches!(self.phase, ReadPhase::Active(_)) {
            let Some(byte) = lane.wait_video_byte().await? else {
                return Ok(None);
            };
            Some(byte)
        } else {
            None
        };
        let deadline = Instant::now() + IO_LIMIT;
        let received = read_record(self.scope, deadline, &mut self.phase, async || {
            lane.receive_frame(first.take()).await
        })
        .await?;
        if received.is_some() {
            // Reassembly and core parsing run outside B2's mutex. Fence the
            // complete-record handoff as well as each underlying fragment.
            lane.with_current(|| check_read_deadline(deadline))??;
            self.lane = Some(lane);
        }
        Ok(received)
    }
}

/// Structurally validated and permanently scoped; does not by itself admit
/// config or AU into core receiver state or imply hardware validation.
pub struct ReceivedVideo {
    scope: VideoScope,
    record: Vec<u8>,
}
impl ReceivedVideo {
    pub fn scope(&self) -> VideoScope {
        self.scope
    }

    pub fn record(&self) -> Record<'_> {
        // Bytes are private, immutable, and validated before construction.
        Record::decode(&self.record).expect("validated core record")
    }
}
impl fmt::Debug for ReceivedVideo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReceivedVideo")
            .field("scope", &self.scope)
            .field("record_len", &self.record.len())
            .finish()
    }
}

async fn read_record(
    scope: VideoScope,
    deadline: Instant,
    phase: &mut ReadPhase,
    mut next: impl AsyncFnMut() -> Result<Option<DataFrame>, StreamFailure>,
) -> Result<Option<ReceivedVideo>, VideoFailure> {
    let result = timeout_at(deadline, async {
        let Some(first) = next().await? else {
            return Ok(None);
        };
        check_read_deadline(deadline)?;
        let (total, bytes) = record_start(scope, &first.bytes)?;
        let mut record = Vec::with_capacity(total);
        record.extend_from_slice(bytes);
        drop(first);
        while record.len() < total {
            let fragment = next().await?.ok_or(VideoFailure::TruncatedRecord)?;
            check_read_deadline(deadline)?;
            let expected = (total - record.len()).min(MAX_DATA_BODY);
            if fragment.bytes.len() != expected {
                return Err(VideoFailure::FragmentLength);
            }
            record.extend_from_slice(&fragment.bytes);
        }
        *phase = match (*phase, Record::decode(&record)?) {
            (ReadPhase::Config, Record::Config(config)) => {
                ReadPhase::FirstAu(config.meta().config_id, config.codec())
            }
            (ReadPhase::FirstAu(id, codec), Record::AccessUnit(au))
                if au.codec() == codec
                    && au.meta().config_id == id
                    && au.meta().sequence == 0
                    && au.meta().keyframe =>
            {
                ReadPhase::Active(codec)
            }
            (ReadPhase::Active(codec), Record::AccessUnit(au)) if au.codec() == codec => {
                ReadPhase::Active(codec)
            }
            _ => ReadPhase::Bounded,
        };
        Ok(Some(ReceivedVideo { scope, record }))
    })
    .await;
    let received = match result {
        // The per-fragment deadline cannot precede the record deadline. If
        // both are ready on a delayed poll, report the logical read timeout.
        Err(_) | Ok(Err(VideoFailure::Stream(StreamFailure::Timeout))) => {
            return Err(VideoFailure::ReadDeadline);
        }
        Ok(received) => received?,
    };
    // Tokio may poll an immediately ready read before its timeout.
    check_read_deadline(deadline)?;
    Ok(received)
}

fn check_read_deadline(deadline: Instant) -> Result<(), VideoFailure> {
    if Instant::now() >= deadline {
        return Err(VideoFailure::ReadDeadline);
    }
    Ok(())
}

fn record_start(scope: VideoScope, first: &[u8]) -> Result<(usize, &[u8]), VideoFailure> {
    let (total, bytes) = first
        .split_first_chunk()
        .ok_or(VideoFailure::FragmentLength)?;
    let total = u32::from_be_bytes(*total) as usize;
    if total > MAX_RECORD_LEN {
        return Err(VideoError::PayloadTooLarge.into());
    }
    if first.len() != (LENGTH_LEN + total).min(MAX_DATA_BODY) {
        return Err(VideoFailure::FragmentLength);
    }
    // Peek only at the type, scope and lengths necessary before allocating
    // the logical record. Core remains the only full record/codec validator.
    let tag = *bytes.first().ok_or(VideoError::Length)?;
    let payload_len = match tag {
        1 | 3 => {
            let (prefix, extra) = bytes
                .split_first_chunk::<CONFIG_PREFIX_LEN>()
                .ok_or(VideoError::Length)?;
            let sps = u16::from_be_bytes([prefix[23], prefix[24]]) as usize;
            let pps = u16::from_be_bytes([prefix[25], prefix[26]]) as usize;
            let extension = if tag == 3 {
                let (size, _) = extra.split_first_chunk::<2>().ok_or(VideoError::Length)?;
                let vps = u16::from_be_bytes(*size) as usize;
                if vps > MAX_PARAMETER_SET_BYTES {
                    return Err(VideoError::PayloadTooLarge.into());
                }
                2 + vps
            } else {
                0
            };
            if total > CONFIG_PREFIX_LEN + extension + 2 * MAX_PARAMETER_SET_BYTES
                || sps > MAX_PARAMETER_SET_BYTES
                || pps > MAX_PARAMETER_SET_BYTES
            {
                return Err(VideoError::PayloadTooLarge.into());
            }
            CONFIG_PREFIX_LEN + extension + sps + pps
        }
        2 | 4 => {
            let (prefix, _) = bytes
                .split_first_chunk::<FRAME_PREFIX_LEN>()
                .ok_or(VideoError::Length)?;
            let avcc =
                u32::from_be_bytes(prefix[38..42].try_into().expect("fixed prefix")) as usize;
            if avcc > MAX_AU_BYTES {
                return Err(VideoError::PayloadTooLarge.into());
            }
            FRAME_PREFIX_LEN + avcc
        }
        _ => return Err(VideoError::UnsupportedRecord.into()),
    };
    if payload_len != total {
        return Err(VideoError::Length.into());
    }
    let generation = u64::from_be_bytes(bytes[1..9].try_into().expect("fixed prefix"));
    check_generation(scope, generation)?;
    Ok((total, bytes))
}

fn check_generation(scope: VideoScope, generation: u64) -> Result<(), VideoError> {
    if generation != scope.video_generation {
        return Err(VideoError::WrongGeneration);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use union_core::wire::{Header, Kind};

    const SCOPE: VideoScope = VideoScope {
        session_id: [7; 16],
        control_generation: 1,
        video_generation: 1,
    };

    fn closed_writer() -> VideoWriter {
        VideoWriter {
            lane: None,
            scope: SCOPE,
            clock: VideoClock::new(),
            bootstrap_end: None,
            config_sent: true,
            bootstrap_reserved: false,
            pending_au: None,
        }
    }

    #[test]
    fn canceled_au_counts_only_pending_polls_and_completed_fragments() {
        use std::{
            future::poll_fn,
            task::{Poll, Waker},
        };

        let mut writer = closed_writer();
        let mut polls = 0;
        {
            let mut send = std::pin::pin!(async {
                let mut progress = VideoAuProgress::default();
                for mut pending in [1, 0, 3] {
                    let fragment = poll_fn(|_| {
                        polls += 1;
                        if pending == 0 {
                            return Poll::Ready(Ok(()));
                        }
                        pending -= 1;
                        Poll::Pending
                    });
                    progress.fragment(&mut writer.pending_au, fragment).await?;
                }
                Ok::<_, VideoFailure>(())
            });
            let mut cx = Context::from_waker(Waker::noop());
            for _ in 0..3 {
                assert!(send.as_mut().poll(&mut cx).is_pending());
            }
        }

        assert_eq!(polls, 5, "three Pending and two Ready polls");
        assert_eq!(
            writer.pending_au_progress(),
            Some(VideoAuProgress {
                completed_fragments: 2,
                pending_polls: 3,
            })
        );
    }

    #[test]
    fn resumed_fragment_clears_pending_progress_on_success_or_failure() {
        use std::{
            future::poll_fn,
            task::{Poll, Waker},
        };

        for fail in [false, true] {
            let mut writer = closed_writer();
            let mut progress = VideoAuProgress::default();
            let mut cx = Context::from_waker(Waker::noop());
            {
                let mut first = true;
                let fragment = poll_fn(|_| {
                    if std::mem::take(&mut first) {
                        Poll::Pending
                    } else if fail {
                        Poll::Ready(Err(VideoFailure::FrameAge))
                    } else {
                        Poll::Ready(Ok(()))
                    }
                });
                let mut send = std::pin::pin!(progress.fragment(&mut writer.pending_au, fragment));
                assert!(send.as_mut().poll(&mut cx).is_pending());
                assert!(matches!(
                    (fail, send.as_mut().poll(&mut cx)),
                    (false, Poll::Ready(Ok(()))) | (true, Poll::Ready(Err(VideoFailure::FrameAge)))
                ));
            }
            assert_eq!(writer.pending_au_progress(), None);
        }
    }

    #[tokio::test]
    async fn rejected_new_au_clears_canceled_first_fragment_progress() {
        use std::{future::pending, task::Waker};

        let mut writer = closed_writer();
        {
            let mut progress = VideoAuProgress::default();
            let mut send = std::pin::pin!(progress.fragment(&mut writer.pending_au, pending()));
            assert!(
                send.as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
        }
        assert_eq!(
            writer.pending_au_progress(),
            Some(VideoAuProgress {
                completed_fragments: 0,
                pending_polls: 1,
            })
        );

        let (mut sender, ticket, au) = first_output(writer.clock.now_us().unwrap());
        assert!(matches!(
            writer.send_au(&mut sender, ticket, au).await,
            Err(VideoFailure::Stream(StreamFailure::Closed))
        ));
        assert_eq!(writer.pending_au_progress(), None);
    }

    fn fragments(size: usize) -> Vec<Vec<u8>> {
        let mut avcc = vec![0x40; size];
        avcc[..4].copy_from_slice(&((size - 4) as u32).to_be_bytes());
        avcc[4] = 0x65;
        let au = AccessUnit::new(
            union_core::video::AuMeta {
                generation: SCOPE.video_generation,
                sequence: 0,
                config_id: 1,
                capture_us: 1,
                duration_us: 1,
                keyframe: true,
            },
            &avcc,
        )
        .unwrap();
        let mut bytes = ((FRAME_PREFIX_LEN + avcc.len()) as u32)
            .to_be_bytes()
            .to_vec();
        bytes.extend(au.prefix());
        bytes.extend(avcc);
        bytes.chunks(MAX_DATA_BODY).map(<[u8]>::to_vec).collect()
    }

    fn frame(sequence: u64, bytes: Vec<u8>) -> DataFrame {
        DataFrame {
            header: Header::new(
                Kind::Video,
                SCOPE.control_generation,
                sequence,
                bytes.len() as u32,
            )
            .unwrap(),
            bytes,
        }
    }

    #[test]
    fn length_type_and_scope_are_checked_on_the_first_fragment() {
        let mut first = fragments(MAX_DATA_BODY).remove(0);
        assert_eq!(
            record_start(SCOPE, &first).unwrap().0,
            FRAME_PREFIX_LEN + MAX_DATA_BODY
        );
        assert!(matches!(
            record_start(SCOPE, &first[..3]),
            Err(VideoFailure::FragmentLength)
        ));
        assert!(matches!(
            record_start(SCOPE, &first[..MAX_DATA_BODY - 1]),
            Err(VideoFailure::FragmentLength)
        ));
        let next = VideoScope {
            video_generation: 2,
            ..SCOPE
        };
        assert!(matches!(
            record_start(next, &first),
            Err(VideoFailure::Codec(VideoError::WrongGeneration))
        ));

        first[LENGTH_LEN + 38..LENGTH_LEN + 42].copy_from_slice(&0u32.to_be_bytes());
        assert!(matches!(
            record_start(SCOPE, &first),
            Err(VideoFailure::Codec(VideoError::Length))
        ));
        first[LENGTH_LEN..][0] = 1; // An AU-sized announcement cannot be a config.
        assert!(matches!(
            record_start(SCOPE, &first),
            Err(VideoFailure::Codec(VideoError::PayloadTooLarge))
        ));
        first[..LENGTH_LEN].copy_from_slice(&((MAX_RECORD_LEN + 1) as u32).to_be_bytes());
        assert!(matches!(
            record_start(SCOPE, &first),
            Err(VideoFailure::Codec(VideoError::PayloadTooLarge))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn hevc_extension_is_bounded_and_only_matching_idr_enables_idle() {
        use union_core::video::{ColorMatrix, ColorRange, ConfigMeta, VideoCodec};
        let meta = ConfigMeta {
            generation: 1,
            config_id: 1,
            width: 640,
            height: 360,
            range: ColorRange::Limited,
            matrix: ColorMatrix::Bt709,
        };
        let vps = [64, 1, 8];
        let config = CodecConfig::hevc(meta, &vps, &[66, 1, 8], &[68, 1, 8]).unwrap();
        let mut data = [
            &[0u8; 4][..],
            &config.prefix(),
            &[0, 3],
            &vps,
            config.sps(),
            config.pps(),
        ]
        .concat();
        let n = (data.len() - 4) as u32;
        data[..4].copy_from_slice(&n.to_be_bytes());
        let mut oversize = data.clone();
        oversize[4 + CONFIG_PREFIX_LEN..][..2].copy_from_slice(&4097u16.to_be_bytes());
        assert!(matches!(
            record_start(SCOPE, &oversize),
            Err(VideoFailure::Codec(VideoError::PayloadTooLarge))
        ));
        let mut phase = ReadPhase::Config;
        let deadline = Instant::now() + IO_LIMIT;
        let mut first = Some(frame(0, data));
        let record = read_record(SCOPE, deadline, &mut phase, async || Ok(first.take()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.record(), Record::Config(config));
        let mut wrong = phase;
        let mut h264 = Some(frame(1, fragments(7).remove(0)));
        read_record(SCOPE, deadline, &mut wrong, async || Ok(h264.take()))
            .await
            .unwrap();
        assert!(matches!(wrong, ReadPhase::Bounded));

        let mut idr = fragments(7).remove(0);
        idr[LENGTH_LEN] = 4;
        idr[LENGTH_LEN + FRAME_PREFIX_LEN + 4..].copy_from_slice(&[38, 1, 0xac]);
        let mut next = Some(frame(1, idr));
        read_record(SCOPE, deadline, &mut phase, async || Ok(next.take()))
            .await
            .unwrap();
        assert!(matches!(phase, ReadPhase::Active(VideoCodec::Hevc)));
    }

    #[tokio::test(start_paused = true)]
    async fn eof_is_clean_only_at_a_record_boundary() {
        let deadline = Instant::now() + IO_LIMIT;
        assert!(
            read_record(SCOPE, deadline, &mut ReadPhase::Bounded, async || Ok(None))
                .await
                .unwrap()
                .is_none()
        );

        let mut first = Some(frame(0, fragments(MAX_DATA_BODY).remove(0)));
        let truncated = read_record(SCOPE, deadline, &mut ReadPhase::Bounded, async || {
            Ok(first.take())
        })
        .await;
        assert!(matches!(truncated, Err(VideoFailure::TruncatedRecord)));

        let mut pieces = fragments(MAX_DATA_BODY);
        pieces.last_mut().unwrap().pop();
        let mut pieces = pieces.into_iter().enumerate();
        let short = read_record(SCOPE, deadline, &mut ReadPhase::Bounded, async || {
            Ok(pieces.next().map(|(i, bytes)| frame(i as u64, bytes)))
        })
        .await;
        assert!(matches!(short, Err(VideoFailure::FragmentLength)));
    }

    #[tokio::test(start_paused = true)]
    async fn inclusive_avcc_cap_reassembles_with_the_core_prefix_extra() {
        let fragments = fragments(MAX_AU_BYTES);
        assert_eq!(fragments.len(), 257);
        assert_eq!(fragments[256].len(), LENGTH_LEN + FRAME_PREFIX_LEN);
        let mut fragments = fragments.into_iter().enumerate();
        let mut next = async || Ok(fragments.next().map(|(i, bytes)| frame(i as u64, bytes)));
        let deadline = Instant::now() + IO_LIMIT;
        let record = read_record(SCOPE, deadline, &mut ReadPhase::Bounded, &mut next)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.scope(), SCOPE);
        let Record::AccessUnit(au) = record.record() else {
            panic!("expected AU")
        };
        assert_eq!(au.avcc().len(), MAX_AU_BYTES);
        assert_eq!(&au.avcc()[..4], &((MAX_AU_BYTES - 4) as u32).to_be_bytes());
        assert_eq!(au.avcc()[4], 0x65);
        assert!(au.avcc()[5..].iter().all(|&b| b == 0x40));
        assert!(
            read_record(SCOPE, deadline, &mut ReadPhase::Bounded, &mut next)
                .await
                .unwrap()
                .is_none()
        );
    }

    fn first_output(capture_us: u64) -> (VideoSender<()>, Submission, AccessUnit<'static>) {
        use union_core::video::{AuMeta, ColorMatrix, ColorRange, ConfigMeta};

        let mut sender = VideoSender::new(SCOPE).unwrap();
        let config = CodecConfig::new(
            ConfigMeta {
                generation: SCOPE.video_generation,
                config_id: 1,
                width: 2,
                height: 2,
                range: ColorRange::Limited,
                matrix: ColorMatrix::Bt709,
            },
            &[0x67, 1, 2, 3],
            &[0x68, 4],
        )
        .unwrap();
        sender.install_config(SCOPE, config).unwrap();
        sender.offer(SCOPE, capture_us, ()).unwrap();
        let (head, ()) = sender.submit(SCOPE, capture_us).unwrap().unwrap();
        let au = AccessUnit::new(
            AuMeta {
                generation: SCOPE.video_generation,
                sequence: 0,
                config_id: 1,
                capture_us,
                duration_us: 1,
                keyframe: true,
            },
            &[0, 0, 0, 2, 0x65, 1],
        )
        .unwrap();
        (sender, head, au)
    }

    #[tokio::test(start_paused = true)]
    async fn frame_age_wakes_a_pending_writer_and_preserves_retired_fifo() {
        use std::{future::poll_fn, task::Poll};

        let clock = VideoClock::new();
        let capture_us = clock.now_us().unwrap();
        let (mut sender, head, au) = first_output(capture_us);
        sender.offer(SCOPE, capture_us, ()).unwrap();
        let (dependent, ()) = sender.submit(SCOPE, capture_us).unwrap().unwrap();
        let wake = sleep_until(clock.age_deadline(head.capture_us()).unwrap());
        tokio::pin!(wake);
        tokio::time::advance(Duration::from_micros(FRAME_AGE_LIMIT_US)).await;
        assert_eq!(clock.now_us().unwrap() - capture_us, FRAME_AGE_LIMIT_US);
        let mut first_poll = true;
        let result = poll_fn(|cx| {
            let check = poll_output_gate(wake.as_mut(), cx, &mut sender, head, au, clock);
            if first_poll {
                first_poll = false;
                check.unwrap(); // Inclusive budget. The pure writer stays pending.
                return Poll::Pending;
            }
            Poll::Ready(check)
        })
        .await;
        assert!(matches!(
            result,
            Err(VideoFailure::Codec(VideoError::Retired))
        ));
        assert_eq!(
            sender.release_retired(dependent),
            Err(VideoError::WrongSequence)
        );
        sender.release_retired(head).unwrap();
        sender.release_retired(dependent).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn bootstrap_deadline_never_repolls_work_at_or_after_expiry() {
        use std::{
            cell::Cell,
            future::poll_fn,
            task::{Poll, Waker},
        };

        for late_us in [0, 1] {
            let clock = VideoClock::new();
            tokio::time::advance(Duration::from_micros(17)).await;
            let capture_us = clock.now_us().unwrap();
            let deadline = BootstrapDeadline::new(clock, capture_us, None).unwrap();
            let wake = sleep_until(deadline.writes.at().unwrap());
            tokio::pin!(wake);
            let polls = Cell::new(0);
            let ready = Cell::new(false);
            let work = poll_fn(|_| {
                polls.set(polls.get() + 1);
                if ready.get() {
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Pending
                }
            });
            tokio::pin!(work);
            let driven = poll_fn(|cx| {
                deadline.poll(wake.as_mut(), cx)?;
                work.as_mut().poll(cx)
            });
            tokio::pin!(driven);

            tokio::time::advance(Duration::from_micros(FRAME_AGE_LIMIT_US)).await;
            assert!(
                driven
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
            assert_eq!(polls.get(), 1, "work really ran and stalled on time");
            ready.set(true);
            tokio::time::advance(Duration::from_micros(1 + late_us)).await;
            let result = driven
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()));
            assert_eq!(polls.get(), 1, "expired before polling newly ready work");
            assert!(matches!(result, Poll::Ready(Err(VideoFailure::FrameAge))));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bootstrap_deadline_wakes_without_stream_progress() {
        use std::{future::poll_fn, task::Poll};

        let clock = VideoClock::new();
        let deadline = BootstrapDeadline::new(clock, 0, None).unwrap();
        let wake = sleep_until(deadline.writes.at().unwrap());
        tokio::pin!(wake);
        let mut first = true;
        let pending = poll_fn(|cx| {
            let checked = deadline.poll(wake.as_mut(), cx);
            if std::mem::take(&mut first) {
                assert!(checked.is_ok());
                return Poll::Pending; // No stream or other progress can wake this future.
            }
            Poll::Ready(checked)
        });
        let result = tokio::select! {
            biased;
            () = tokio::time::sleep(Duration::from_secs(1)) => panic!("bootstrap timer did not wake the pending write"),
            result = pending => result,
        };
        assert!(matches!(result, Err(VideoFailure::FrameAge)));
    }

    #[tokio::test(start_paused = true)]
    async fn bootstrap_deadline_commit_is_inclusive_checked_and_bound_to_capture() {
        let clock = VideoClock::new();
        assert!(matches!(
            BootstrapDeadline::new(clock, u64::MAX, None),
            Err(VideoError::Timestamp)
        ));
        let deadline = BootstrapDeadline::new(clock, 13, None).unwrap();
        assert!(matches!(
            deadline.check(),
            Err(VideoFailure::Codec(VideoError::Timestamp))
        ));
        tokio::time::advance(Duration::from_micros(13 + FRAME_AGE_LIMIT_US)).await;
        deadline.check().unwrap();
        tokio::time::advance(Duration::from_nanos(999)).await;
        deadline.check().unwrap();
        tokio::time::advance(Duration::from_nanos(1)).await;
        assert_eq!(Some(Instant::now()), deadline.writes.at());
        assert!(
            matches!(deadline.check(), Err(VideoFailure::FrameAge)),
            "late commit after an on-time poll"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn one_read_deadline_covers_all_fragments() {
        let mut fragments = fragments(MAX_DATA_BODY * 2).into_iter().enumerate();
        let start = Instant::now();
        let result = read_record(
            SCOPE,
            start + IO_LIMIT,
            &mut ReadPhase::Bounded,
            async || {
                let (i, bytes) = fragments.next().unwrap();
                // No single fragment takes the operation budget, but a full
                // record would finish exactly at the exclusive deadline.
                if i != 0 {
                    tokio::time::sleep(IO_LIMIT / 2).await;
                }
                Ok(Some(frame(i as u64, bytes)))
            },
        )
        .await;
        assert_eq!(start.elapsed(), IO_LIMIT);
        assert!(
            matches!(result, Err(VideoFailure::ReadDeadline)),
            "{result:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn typed_read_reports_its_deadline_when_the_fragment_timer_fires_first() {
        let deadline = Instant::now() + IO_LIMIT;
        let result = read_record(SCOPE, deadline, &mut ReadPhase::Bounded, async || {
            sleep_until(deadline).await;
            Err(StreamFailure::Timeout)
        })
        .await;
        assert!(
            matches!(result, Err(VideoFailure::ReadDeadline)),
            "{result:?}"
        );

        let result = read_record(
            SCOPE,
            Instant::now() + IO_LIMIT,
            &mut ReadPhase::Bounded,
            async || Err(StreamFailure::Closed),
        )
        .await;
        assert!(matches!(
            result,
            Err(VideoFailure::Stream(StreamFailure::Closed))
        ));
    }
}

#[cfg(test)]
#[test]
fn retired_reset_observer_requires_the_exact_typed_read_error() {
    use quinn::{ReadError, ReadExactError, VarInt, WriteError};

    let retired = VarInt::from_u32(0x110);
    let other = VarInt::from_u32(0x111);
    assert!(StreamFailure::Write(WriteError::Stopped(retired)).is_retired_write_stop());
    assert!(!StreamFailure::Write(WriteError::Stopped(other)).is_retired_write_stop());
    assert!(!StreamFailure::Read(ReadError::Reset(retired)).is_retired_write_stop());
    for failure in [
        StreamFailure::Read(ReadError::Reset(retired)),
        StreamFailure::Truncated(ReadExactError::ReadError(ReadError::Reset(retired))),
    ] {
        assert!(VideoFailure::from(failure).is_retired_lane_reset());
    }
    for failure in [
        StreamFailure::Read(ReadError::Reset(other)),
        StreamFailure::Truncated(ReadExactError::ReadError(ReadError::Reset(other))),
        StreamFailure::Write(WriteError::Stopped(retired)),
        StreamFailure::StaleGeneration,
        StreamFailure::Closed,
    ] {
        assert!(!VideoFailure::from(failure).is_retired_lane_reset());
    }
    assert!(!VideoFailure::ReadDeadline.is_retired_lane_reset());
    assert!(!VideoFailure::TruncatedRecord.is_retired_lane_reset());
}
