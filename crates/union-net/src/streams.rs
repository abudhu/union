//! Session framing for raw bulk and typed video. These lanes convey no native or file rights.
use std::{
    future::poll_fn,
    pin::Pin,
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Wake, Waker, ready},
};

use quinn::{Connection, RecvStream, SendStream};
use tokio::{
    sync::watch,
    time::{Instant, Sleep, sleep, sleep_until, timeout},
};
use union_core::{
    clipboard::Directions,
    session::SessionInfo,
    video::VideoScope,
    wire::{CAP_BULK, CAP_VIDEO, HEADER_LEN, Header, Kind, ReceiveOrder, SendSequence, WireError},
};

use crate::{
    InteractiveExtensions, Role,
    files::{FileLane, Purpose},
    image::ImageLink,
    session::{ClipboardBidi, ClipboardLink, IO_LIMIT, Route, TextOwner},
    tls::{STREAM_WINDOW, enable_image_credit, inbound_uni_limit, is_interactive_alpn},
    video::VideoFailure,
};

pub(crate) mod audio;

pub const STREAM_RECEIVE_WINDOW: usize = STREAM_WINDOW as usize;
/// Canonical on-wire limit, independent of the negotiated QUIC credit.
pub const MAX_DATA_BODY: usize = 16 * 1024;
/// One lane tag, 16 session bytes, then eight big-endian generation bytes.
pub const DATA_PREAMBLE_LEN: usize = 25;
const RETIRED: u32 = 0x110;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum DataKind {
    Video = 2,
    Bulk = 3,
}
impl DataKind {
    fn wire(self) -> Kind {
        match self {
            Self::Video => Kind::Video,
            Self::Bulk => Kind::File,
        }
    }
    fn capability(self) -> u32 {
        match self {
            Self::Video => CAP_VIDEO,
            Self::Bulk => CAP_BULK,
        }
    }
    fn priority(self) -> i32 {
        match self {
            Self::Video => 1,
            Self::Bulk => 0,
        }
    }
    fn decode(tag: u8) -> Result<Self, StreamFailure> {
        match tag {
            2 => Ok(Self::Video),
            3 => Ok(Self::Bulk),
            _ => Err(WireError::WrongKind.into()),
        }
    }

    fn require_bulk(self) -> Result<(), StreamFailure> {
        match self {
            Self::Bulk => Ok(()),
            Self::Video => Err(StreamFailure::TypedVideoRequired),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StreamFailure {
    #[error("data frame: {0:?}")]
    Wire(WireError),
    #[error("data stream has the wrong direction")]
    Direction,
    #[error("video lane requires typed I/O")]
    TypedVideoRequired,
    #[error("data stream capability was not negotiated")]
    Capability,
    #[error("data stream belongs to a different session")]
    WrongSession,
    #[error("data stream belongs to a retired generation")]
    StaleGeneration,
    #[error("data lane is already in use")]
    Capacity,
    #[error("another local data accept is in progress")]
    AcceptInProgress,
    #[error("data operation deadline")]
    Timeout,
    #[error("outbound video frame age deadline")]
    VideoFrameAge,
    #[error("outbound video bootstrap deadline")]
    VideoBootstrapDeadline,
    #[error("outbound write returned invalid byte progress")]
    WriteProgress,
    #[error("connection or data stream is closed")]
    Closed,
    #[error(transparent)]
    Connection(#[from] quinn::ConnectionError),
    #[error(transparent)]
    Read(#[from] quinn::ReadError),
    #[error(transparent)]
    Truncated(#[from] quinn::ReadExactError),
    #[error(transparent)]
    Write(#[from] quinn::WriteError),
    #[error(transparent)]
    Stream(#[from] quinn::ClosedStream),
    #[error(transparent)]
    Stopped(#[from] quinn::StoppedError),
}
impl StreamFailure {
    /// The peer dropped its reader with the lane-retirement code. This
    /// alone does not establish why, or whether the session closed normally.
    pub fn is_retired_write_stop(&self) -> bool {
        matches!(self, Self::Write(quinn::WriteError::Stopped(code)) if *code == RETIRED.into())
    }

    pub(crate) fn is_retired_read_reset(&self) -> bool {
        matches!(self,
            Self::Read(quinn::ReadError::Reset(code))
            | Self::Truncated(quinn::ReadExactError::ReadError(quinn::ReadError::Reset(code)))
                if *code == RETIRED.into())
    }
}
impl From<WireError> for StreamFailure {
    fn from(error: WireError) -> Self {
        Self::Wire(error)
    }
}

type Job<T> = Pin<Box<dyn Future<Output = Result<T, StreamFailure>> + Send>>;

// The mutex is both the authority fence and the ownership boundary. Only a
// synchronous poll runs under it. A suspended caller owns a ticket, never a
// Quinn stream/future. The connection owner can destroy every job and lane
// without polling its caller or waiting for idle handles to be dropped.
struct Shared {
    role: Role,
    binding: SessionInfo,
    interactive: bool,
    state: Mutex<State>,
    changed: watch::Sender<()>,
    close_waker: Waker,
}

// Quinn sees one stable waker for the owned close future. Each drive call
// subscribes separately, so a later poller cannot replace an earlier waiter.
struct CloseWake(watch::Sender<()>);
impl Wake for CloseWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.send_replace(());
    }
}

enum CloseWait {
    Pending(Pin<Box<dyn Future<Output = quinn::ConnectionError> + Send>>),
    Complete(quinn::ConnectionError),
}

struct State {
    link: Option<Connection>, // None is terminal, not a generation transition
    close_wait: Option<CloseWait>,
    generation: Generation,
    lanes: Lanes,
    incoming: Incoming,
    clipboard: Option<TextOwner>,
    file_sharing: Option<Arc<AtomicBool>>,
    images: Option<TextOwner>,
    clipboard_bidi: Option<ClipboardBidi>,
    audio: Option<audio::AudioState>,
}

#[derive(Clone, Copy)]
enum Generation {
    Current(u64),
    Advancing(u64), // next generation, not yet announced
}

impl State {
    fn live(&self) -> Result<&Connection, StreamFailure> {
        self.link
            .as_ref()
            .filter(|link| link.close_reason().is_none())
            .ok_or(StreamFailure::Closed)
    }

    fn check_close(&mut self, waker: &Waker) -> Result<(), StreamFailure> {
        let link = self.link.as_ref().ok_or(StreamFailure::Closed)?;
        let close = self.close_wait.get_or_insert_with(|| {
            let link = link.clone();
            CloseWait::Pending(Box::pin(async move { link.closed().await }))
        });
        if let CloseWait::Pending(wait) = close
            && let Poll::Ready(error) = wait.as_mut().poll(&mut Context::from_waker(waker))
        {
            *close = CloseWait::Complete(error);
        }
        match close {
            CloseWait::Pending(_) => Ok(()),
            CloseWait::Complete(error) => Err(error.clone().into()),
        }
    }

    fn advertise_released_uni_credit(&self, role: Role) {
        if let Ok(link) = self.live() {
            // Quinn 0.11's RecvStream::stop frees an already FIN/reset stream
            // locally but does not queue MAX_STREAMS in that path. Reapply the
            // exact existing authenticated cap to flush credit without waiting
            // for an unrelated inbound packet. This does not raise/lower it.
            link.set_max_concurrent_uni_streams(inbound_uni_limit(role).into());
        }
    }

    fn current(&self) -> Result<u64, StreamFailure> {
        self.live()?;
        match self.generation {
            Generation::Current(generation) => Ok(generation),
            Generation::Advancing(_) => Err(StreamFailure::StaleGeneration),
        }
    }
}

#[derive(Default)]
struct Lanes {
    send: [Option<Entry<Output>>; 2],
    receive: [Option<Entry<ReceiveLane>>; 2],
    video_used: bool,
}

impl Lanes {
    fn reserve<T: LaneIo>(
        &mut self,
        streams: &DataStreams,
        kind: DataKind,
        generation: u64,
        work: Work<T>,
    ) -> Result<Slot<T>, StreamFailure> {
        if kind == DataKind::Video && self.video_used {
            return Err(StreamFailure::Capacity);
        }
        let entry = T::entry(self, kind);
        if entry.is_some() {
            return Err(StreamFailure::Capacity);
        }
        let id = Arc::new(());
        *entry = Some(Entry {
            id: id.clone(),
            work,
        });
        // A confirmed inbound stream already exists; an outbound reservation
        // only occupies its slot until Quinn actually allocates the stream.
        self.video_used |= T::INBOUND && kind == DataKind::Video;
        Ok(Slot {
            streams: streams.clone(),
            kind,
            generation,
            id,
            io: std::marker::PhantomData,
        })
    }
}

fn lane_index(kind: DataKind) -> usize {
    match kind {
        DataKind::Video => 0,
        DataKind::Bulk => 1,
    }
}

trait LaneIo: Sized {
    const INBOUND: bool;
    type Reply;
    fn entry(lanes: &mut Lanes, kind: DataKind) -> &mut Option<Entry<Self>>;
}

type Outcome<T> = (Option<T>, <T as LaneIo>::Reply);

enum Work<T: LaneIo> {
    Allocating(Job<T>),
    Idle(Option<T>),
    Running(Job<Outcome<T>>),
}

struct Entry<T: LaneIo> {
    id: Arc<()>,
    work: Work<T>,
}

struct Slot<T: LaneIo> {
    streams: DataStreams,
    kind: DataKind,
    generation: u64,
    id: Arc<()>,
    io: std::marker::PhantomData<T>,
}

impl<T: LaneIo> Slot<T> {
    fn with_current<R>(&self, action: impl FnOnce() -> R) -> Result<R, StreamFailure> {
        let mut state = self.streams.state();
        self.entry(&mut state)?;
        Ok(action())
    }

    fn video_scope(&self) -> Result<VideoScope, VideoFailure> {
        if self.kind != DataKind::Video {
            return Err(VideoFailure::NotFreshVideo);
        }
        self.with_current(|| VideoScope {
            session_id: self.streams.0.binding.session,
            control_generation: self.generation,
            video_generation: self.generation,
        })
        .map_err(Into::into)
    }

    fn entry<'s>(&self, state: &'s mut State) -> Result<&'s mut Entry<T>, StreamFailure> {
        if state.current()? != self.generation {
            return Err(StreamFailure::StaleGeneration);
        }
        T::entry(&mut state.lanes, self.kind)
            .as_mut()
            .filter(|entry| Arc::ptr_eq(&entry.id, &self.id))
            .ok_or(StreamFailure::Closed)
    }

    fn start(&self, job: impl FnOnce(T) -> Job<Outcome<T>>) -> Result<(), StreamFailure> {
        let mut state = self.streams.state();
        let entry = self.entry(&mut state)?;
        let Work::Idle(io) = &mut entry.work else {
            return Err(StreamFailure::Closed);
        };
        // Move the idle resource directly into the session-owned job.
        entry.work = Work::Running(job(io.take().ok_or(StreamFailure::Closed)?));
        Ok(())
    }

    fn poll_result(
        &self,
        state: &mut State,
        cx: &mut Context<'_>,
        deadline: VideoWriteDeadline,
    ) -> Poll<Result<T::Reply, StreamFailure>> {
        let entry = self.entry(state)?;
        let Work::Running(job) = &mut entry.work else {
            unreachable!("ticket must start a job before polling its result")
        };
        let result = ready!(job.as_mut().poll(cx));
        match result.and_then(|outcome| {
            // A last write can start on time but return at the cutoff. Don't
            // publish its lane/fragment as complete in that case.
            deadline.check_publish(Instant::now)?;
            Ok(outcome)
        }) {
            Ok((io, reply)) => {
                entry.work = Work::Idle(io);
                // Deliver while still under the same fence as rollover.
                Poll::Ready(Ok(reply))
            }
            Err(error) => {
                entry.work = Work::Idle(None);
                if matches!(error, StreamFailure::Wire(WireError::SequenceExhausted)) {
                    state
                        .live()?
                        .close(RETIRED.into(), b"data sequence exhausted");
                }
                Poll::Ready(Err(error))
            }
        }
    }

    async fn result(&self) -> Result<T::Reply, StreamFailure> {
        self.streams
            .drive(|state, cx| self.poll_result(state, cx, VideoWriteDeadline::default()))
            .await
    }
}

impl<T: LaneIo> Drop for Slot<T> {
    fn drop(&mut self) {
        let removed = {
            let mut state = self.streams.state();
            let entry = T::entry(&mut state.lanes, self.kind);
            let owns_entry = entry
                .as_ref()
                .is_some_and(|entry| Arc::ptr_eq(&entry.id, &self.id));
            if owns_entry {
                // Destroy I/O before letting anybody reuse this slot.
                *entry = None;
                if T::INBOUND {
                    state.advertise_released_uni_credit(self.streams.0.role);
                }
            }
            owns_entry
        };
        if removed {
            self.streams.0.changed.send_replace(());
        }
    }
}

/// Authenticated data tickets. Only the parent connection owns the underlying
/// resources; it synchronously invalidates and drains them on retirement.
#[derive(Clone)]
pub struct DataStreams(Arc<Shared>);

/// Read-only observation of the exact locally owned client connection.
/// Equality compares local ownership, not the session or generation on the wire.
/// A clone neither keeps the connection alive nor confers any I/O rights.
#[derive(Clone)]
pub struct PresentationAuthority(Weak<Shared>);
impl PartialEq for PresentationAuthority {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}
impl Eq for PresentationAuthority {}

impl PresentationAuthority {
    /// Observe the current verified scope and locally known link liveness.
    /// This does not depend on a live video lane. The result is a snapshot,
    /// not permission to enqueue concurrently with control advance or close.
    /// The caller can query while a control receive is pinned.
    pub fn current_scope(&self) -> Option<VideoScope> {
        let streams = DataStreams(self.0.upgrade()?);
        let generation = streams.state().current().ok()?;
        Some(VideoScope {
            session_id: streams.0.binding.session,
            control_generation: generation,
            video_generation: generation,
        })
    }
}
impl DataStreams {
    pub(crate) fn new(link: &Connection, role: Role, binding: SessionInfo, alpn: &[u8]) -> Self {
        Self::new_with_audio_epoch(link, role, binding, alpn, std::time::Instant::now())
    }

    pub(crate) fn new_with_audio_epoch(
        link: &Connection,
        role: Role,
        binding: SessionInfo,
        alpn: &[u8],
        audio_epoch: std::time::Instant,
    ) -> Self {
        let (changed, _) = watch::channel(());
        let close_waker = Waker::from(Arc::new(CloseWake(changed.clone())));
        let interactive = is_interactive_alpn(alpn);
        let extensions = if interactive {
            InteractiveExtensions::negotiated(link)
        } else {
            InteractiveExtensions::default()
        };
        let clipboard_bidi = extensions.images.then(|| {
            enable_image_credit(link, role);
            ClipboardBidi::default()
        });
        Self(Arc::new(Shared {
            role,
            binding,
            interactive,
            state: Mutex::new(State {
                link: Some(link.clone()),
                close_wait: None,
                generation: Generation::Current(binding.generation),
                lanes: Lanes::default(),
                incoming: Incoming::default(),
                clipboard: None,
                file_sharing: None,
                images: None,
                clipboard_bidi,
                audio: extensions
                    .playback_audio
                    .then(|| audio::AudioState::new(audio_epoch)),
            }),
            changed,
            close_waker,
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn presentation_authority(&self) -> PresentationAuthority {
        PresentationAuthority(Arc::downgrade(&self.0))
    }

    pub(crate) fn is_live(&self) -> bool {
        self.state().live().is_ok()
    }

    pub(crate) fn with_live<T>(&self, action: impl FnOnce() -> T) -> Option<T> {
        let state = self.state();
        state.live().ok()?;
        Some(action())
    }

    pub(crate) fn clipboard(&self, directions: Directions) -> Option<ClipboardLink> {
        self.claim_clipboard(directions, Route::Text)
    }

    pub(crate) fn clipboard_images(&self, directions: Directions) -> Option<ImageLink> {
        self.claim_clipboard(directions, Route::Image)
            .map(ImageLink)
    }

    fn claim_clipboard(&self, directions: Directions, route: Route) -> Option<ClipboardLink> {
        if !self.0.interactive || !directions.enabled() {
            return None;
        }
        let mut state = self.state();
        let slot = match route {
            Route::Text => &state.clipboard,
            Route::Image => &state.images,
        };
        if slot.is_some() {
            return None;
        }
        let info = SessionInfo {
            generation: state.current().ok()?,
            ..self.0.binding
        };
        let (owner, link) = TextOwner::claim(
            state.live().ok()?,
            self.0.role,
            info,
            directions,
            state.clipboard_bidi.clone(),
            route,
        )?;
        match route {
            Route::Text => state.clipboard = Some(owner),
            Route::Image => state.images = Some(owner),
        }
        Some(link)
    }

    /// Claim the optional file extension on this paired interactive admission.
    /// Off by default; exactly one claim per side, never via bulk capability.
    pub fn file_sharing(&self, directions: Directions) -> Option<FileLane> {
        self.claim_files(directions, Purpose::Clipboard)
    }

    /// Experimental drag-only use of the same optional file grant. A clipboard
    /// peer cannot negotiate it; there is no fallback to clipboard permission.
    /// A session can select at most one purpose, with neither selected by default.
    pub fn drag_copy(&self, directions: Directions) -> Option<FileLane> {
        self.claim_files(directions, Purpose::DragCopy)
    }

    fn claim_files(&self, directions: Directions, purpose: Purpose) -> Option<FileLane> {
        if !self.0.interactive || !directions.enabled() {
            return None;
        }
        let mut state = self.state();
        if state.file_sharing.is_some() {
            return None;
        }
        let info = SessionInfo {
            generation: state.current().ok()?,
            ..self.0.binding
        };
        let link = state.live().ok()?.clone();
        let valid = Arc::new(AtomicBool::new(true));
        state.file_sharing = Some(valid.clone());
        Some(FileLane::claim(
            link,
            valid,
            self.0.role,
            info,
            directions,
            purpose,
        ))
    }

    pub(crate) fn fence_files(&self) {
        if let Some(valid) = &self.state().file_sharing {
            valid.store(false, Ordering::Release);
        }
    }

    /// End application access before the terminal receipt, retaining the
    /// stream until peer close. Dropping it now would send a premature RESET.
    pub(crate) fn fence_clipboard(&self) {
        let state = self.state();
        for owner in [&state.clipboard, &state.images].into_iter().flatten() {
            owner.generation(None);
        }
    }

    pub(crate) fn stop_clipboard(&self) {
        let mut state = self.state();
        state.clipboard = None;
        state.images = None;
        state.clipboard_bidi = None;
    }

    pub(crate) fn fence_generation(&self, next: u64) {
        self.set_generation(Generation::Advancing(next), || {});
    }

    pub(crate) fn publish_generation(&self, next: u64, publish: impl FnOnce()) {
        self.set_generation(Generation::Current(next), publish);
    }

    fn set_generation(&self, generation: Generation, publish: impl FnOnce()) {
        {
            let mut state = self.state();
            if state.link.is_none() {
                return;
            }
            for clipboard in [&state.clipboard, &state.images].into_iter().flatten() {
                clipboard.generation(match generation {
                    Generation::Current(value) => Some(value),
                    Generation::Advancing(_) => None,
                });
            }
            if let Some(valid) = &state.file_sharing {
                valid.store(false, Ordering::Release);
            }
            state.generation = generation;
            // Drops idle and active streams, sending RESET/STOP as appropriate.
            // Keep bounded candidates until exact verification, expiry, or a
            // verified generation supersedes them. A preamble cannot advance
            // authority; ordered control notices may still be in flight.
            state.lanes = Lanes::default();
            for candidate in &mut state.incoming.candidates {
                if candidate
                    .as_ref()
                    .is_some_and(|c| c.stale(self.0.role, generation))
                {
                    *candidate = None;
                }
            }
            state.advertise_released_uni_credit(self.0.role);
            publish();
        }
        self.0.changed.send_replace(());
    }

    /// Run the owner's control fence before disposing of any resources. Once
    /// this returns no application-owned I/O remains, even if a caller has an
    /// unpolled pending operation. Quinn's own close driver is separate.
    pub(crate) fn retire(&self, fence_control: impl FnOnce()) {
        {
            let mut state = self.state();
            state.clipboard = None;
            if let Some(valid) = state.file_sharing.take() {
                valid.store(false, Ordering::Release);
            }
            state.images = None;
            state.clipboard_bidi = None;
            state.audio = None;
            let link = state.link.take();
            fence_control();
            state.lanes = Lanes::default();
            state.incoming = Incoming::default();
            state.close_wait = None;
            drop(link);
        }
        self.0.changed.send_replace(());
    }

    #[cfg(test)]
    pub(crate) fn is_drained(&self) -> bool {
        let state = self.state();
        state.link.is_none()
            && state.close_wait.is_none()
            && state.clipboard.is_none()
            && state.file_sharing.is_none()
            && state.images.is_none()
            && state.clipboard_bidi.is_none()
            && state.audio.is_none()
            && state.lanes.send.iter().all(Option::is_none)
            && state.lanes.receive.iter().all(Option::is_none)
            && state.incoming.next.is_none()
            && state.incoming.candidates.iter().all(Option::is_none)
    }

    async fn drive<T>(
        &self,
        step: impl FnMut(&mut State, &mut Context<'_>) -> Poll<Result<T, StreamFailure>>,
    ) -> Result<T, StreamFailure> {
        self.drive_with(|_| Ok(()), step).await
    }

    async fn drive_with<T, E: From<StreamFailure>>(
        &self,
        before: impl FnMut(&mut Context<'_>) -> Result<(), E>,
        step: impl FnMut(&mut State, &mut Context<'_>) -> Poll<Result<T, E>>,
    ) -> Result<T, E> {
        timeout(IO_LIMIT, self.drive_until_retired(before, step))
            .await
            .map_err(|_| E::from(StreamFailure::Timeout))?
    }

    async fn drive_until_retired<T, E: From<StreamFailure>>(
        &self,
        mut before: impl FnMut(&mut Context<'_>) -> Result<(), E>,
        mut step: impl FnMut(&mut State, &mut Context<'_>) -> Poll<Result<T, E>>,
    ) -> Result<T, E> {
        let mut changed = self.0.changed.subscribe();
        loop {
            tokio::select! {
                biased;
                result = poll_fn(|cx| {
                    // Core validation may drop a pending capture. Keep
                    // its destructor outside the session mutex.
                    before(cx)?;
                    let mut state = self.state();
                    // Discovery may be paused at capacity without any
                    // Quinn stream future being polled by this caller.
                    state.check_close(&self.0.close_waker)?;
                    step(&mut state, cx)
                }) => return result,
                _ = changed.changed() => {}, // close, retirement, rollover, or released slot
            }
        }
    }

    /// Initiate a video (host only) or bulk stream. Video is used once Quinn
    /// allocates it, even if sending the preamble is canceled. Before allocation,
    /// canceling frees the pending slot. Bulk has an active slot per direction.
    /// Convert a video handle with [`DataWriter::into_video`] for payload I/O.
    pub async fn open(&self, kind: DataKind) -> Result<DataWriter, StreamFailure> {
        self.open_inner(kind, None).await
    }

    /// Open a host video lane with one exclusive absolute cutoff for stream
    /// allocation, preamble, configuration and the first AU. The typed writer
    /// retains it through bootstrap; the ordinary I/O and source-age limits
    /// still apply. The lane is not reusable after an attempted preamble fails.
    pub async fn open_video_with_bootstrap_deadline(
        &self,
        end: Instant,
    ) -> Result<DataWriter, StreamFailure> {
        self.open_inner(DataKind::Video, Some(end)).await
    }

    async fn open_inner(
        &self,
        kind: DataKind,
        bootstrap_end: Option<Instant>,
    ) -> Result<DataWriter, StreamFailure> {
        let deadline = VideoWriteDeadline {
            age: None,
            bootstrap_end,
        };
        let slot = {
            let mut state = self.state();
            let generation = state.current()?;
            check_kind(self.0.role, self.0.binding.capabilities, kind, true)?;
            let link = state.live()?.clone();
            deadline.check(Instant::now)?;
            let allocate = Box::pin(async move { Ok(Output::new(link.open_uni().await?)) });
            state
                .lanes
                .reserve(self, kind, generation, Work::Allocating(allocate))?
        };
        let preamble = Preamble {
            kind,
            generation: slot.generation,
        }
        .encode(self.0.binding.session);
        let wake = bootstrap_end.map(sleep_until);
        tokio::pin!(wake);
        self.drive(|state, cx| {
            if let Some(wake) = wake.as_mut().as_pin_mut() {
                let _ = wake.poll(cx);
            }
            if let Work::Allocating(allocate) = &mut slot.entry(state)?.work {
                deadline.check(Instant::now)?;
                let mut output = ready!(allocate.as_mut().poll(cx))?;
                // Same generation/slot fence as allocation, before the first
                // preamble write poll. Once allocated, Output owns the reset.
                state.lanes.video_used |= kind == DataKind::Video;
                slot.entry(state)?.work = Work::Running(Box::pin(async move {
                    output.stream.set_priority(kind.priority())?;
                    if bootstrap_end.is_some() {
                        write_timed([&preamble], deadline, Instant::now, |cx, remaining| {
                            Pin::new(&mut output.stream).poll_write(cx, remaining)
                        })
                        .await?;
                    } else {
                        output.stream.write_all(&preamble).await?;
                    }
                    Ok((Some(output), ()))
                }));
            }
            slot.poll_result(state, cx, deadline)
        })
        .await?;
        Ok(DataWriter {
            slot: Some(slot),
            kind,
            bootstrap_end,
        })
    }

    /// Deliver a confirmed preamble, not necessarily from the first stream
    /// discovered by QUIC. On the client, future-generation data waits for
    /// a separate control receive to verify its generation. Only one local
    /// accept may poll the bounded candidate set; other lanes remain usable.
    /// Use [`DataReader::kind`] to dispatch video to [`DataReader::into_video`].
    pub async fn accept(&self) -> Result<DataReader, StreamFailure> {
        let mut caller = {
            let mut state = self.state();
            state.live()?;
            if state.incoming.polling {
                return Err(StreamFailure::AcceptInProgress);
            }
            state.incoming.polling = true;
            AcceptCall {
                streams: self,
                completed: false,
            }
        };
        let result = self
            .drive(|state, cx| {
                let poll = self.poll_incoming(state, cx);
                caller.completed = poll.is_ready();
                poll
            })
            .await;
        result.map(|slot| DataReader {
            kind: slot.kind,
            slot: Some(slot),
        })
    }

    fn poll_incoming(
        &self,
        state: &mut State,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Slot<ReceiveLane>, StreamFailure>> {
        let role = self.0.role;
        let capacity = inbound_uni_limit(role) as usize;
        let active = state.lanes.receive.iter().flatten().count();
        let incoming = &mut state.incoming;
        loop {
            // All retained preamble/confirmation jobs are independently
            // polled. A deferred candidate cannot monopolize discovery.
            if let Poll::Ready(result) = poll_candidate_set(&mut incoming.candidates, |candidate| {
                candidate.poll(cx, role, self.0.binding, state.generation)
            }) {
                let (input, preamble) = result?;
                let lane = ReceiveLane {
                    input,
                    order: ReceiveOrder::new(preamble.kind.wire(), preamble.generation),
                };
                return Poll::Ready(state.lanes.reserve(
                    self,
                    preamble.kind,
                    preamble.generation,
                    Work::Idle(Some(lane)),
                ));
            }
            if active + incoming.candidates.iter().flatten().count() >= capacity {
                return Poll::Pending;
            }
            let next = incoming.next.get_or_insert_with(|| {
                let link = state.link.as_ref().expect("live data owner").clone();
                Box::pin(async move { Ok(Input(link.accept_uni().await?)) })
            });
            let result = ready!(next.as_mut().poll(cx));
            incoming.next = None;
            let input = result?;
            *incoming
                .candidates
                .iter_mut()
                .find(|c| c.is_none())
                .expect("bounded free entry") = Some(Candidate::new(input));
        }
    }
}

#[derive(Default)]
struct Incoming {
    polling: bool,
    next: Option<Job<Input>>,
    // Mirror the unchanged QUIC inbound limits (host 1, client 2). The
    // driver's discovery count includes lanes already leased to readers.
    candidates: [Option<Candidate>; 2],
}

struct AcceptCall<'a> {
    streams: &'a DataStreams,
    completed: bool,
}

impl Drop for AcceptCall<'_> {
    fn drop(&mut self) {
        let mut state = self.streams.state();
        let incoming = &mut state.incoming;
        if !self.completed {
            // Cancel whole candidates, never retry a partial preamble.
            *incoming = Incoming::default();
        } else {
            incoming.polling = false;
        }
        state.advertise_released_uni_credit(self.streams.0.role);
    }
}

fn poll_candidate_set<C, T>(
    candidates: &mut [Option<C>],
    mut poll: impl FnMut(&mut C) -> Poll<T>,
) -> Poll<T> {
    for slot in candidates {
        if let Some(candidate) = slot
            && let Poll::Ready(result) = poll(candidate)
        {
            *slot = None;
            return Poll::Ready(result);
        }
    }
    Poll::Pending
}

struct Candidate {
    read: Option<Job<(Input, [u8; DATA_PREAMBLE_LEN])>>,
    classified: Option<(Input, Preamble)>,
    deadline: Pin<Box<Sleep>>,
}

impl Candidate {
    fn new(mut input: Input) -> Self {
        Self {
            read: Some(Box::pin(async move {
                let mut bytes = [0; DATA_PREAMBLE_LEN];
                input.0.read_exact(&mut bytes).await?;
                Ok((input, bytes))
            })),
            classified: None,
            deadline: Box::pin(sleep(IO_LIMIT)),
        }
    }

    fn stale(&self, role: Role, generation: Generation) -> bool {
        self.classified
            .as_ref()
            .is_some_and(|(_, p)| matches!(p.confirm(role, generation), Poll::Ready(Err(_))))
    }

    fn poll(
        &mut self,
        cx: &mut Context<'_>,
        role: Role,
        binding: SessionInfo,
        generation: Generation,
    ) -> Poll<Result<(Input, Preamble), StreamFailure>> {
        if self.deadline.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(StreamFailure::Timeout));
        }
        if let Some(read) = &mut self.read {
            let (input, bytes) = ready!(read.as_mut().poll(cx))?;
            self.read = None;
            let preamble = Preamble::decode(&bytes, role, binding.session, binding.capabilities)?;
            self.classified = Some((input, preamble));
        }
        let (_, preamble) = self.classified.as_ref().expect("classified preamble");
        ready!(preamble.confirm(role, generation))?;
        Poll::Ready(Ok(self.classified.take().expect("confirmed preamble")))
    }
}

struct Preamble {
    kind: DataKind,
    generation: u64,
}

impl Preamble {
    fn encode(&self, session: [u8; 16]) -> [u8; DATA_PREAMBLE_LEN] {
        let mut bytes = [0; DATA_PREAMBLE_LEN];
        bytes[0] = self.kind as u8;
        bytes[1..17].copy_from_slice(&session);
        bytes[17..].copy_from_slice(&self.generation.to_be_bytes());
        bytes
    }

    fn decode(
        bytes: &[u8; DATA_PREAMBLE_LEN],
        role: Role,
        session: [u8; 16],
        capabilities: u32,
    ) -> Result<Self, StreamFailure> {
        let kind = DataKind::decode(bytes[0])?;
        if bytes[1..17] != session {
            return Err(StreamFailure::WrongSession);
        }
        check_kind(role, capabilities, kind, false)?;
        Ok(Self {
            kind,
            generation: u64::from_be_bytes(bytes[17..].try_into().expect("fixed preamble")),
        })
    }

    fn confirm(&self, role: Role, generation: Generation) -> Poll<Result<(), StreamFailure>> {
        match generation {
            Generation::Current(current) if current == self.generation => Poll::Ready(Ok(())),
            Generation::Current(current) if role == Role::Client && self.generation > current => {
                Poll::Pending
            }
            // The host has already fenced this exact locally selected successor.
            Generation::Advancing(next) if next == self.generation => Poll::Pending,
            _ => Poll::Ready(Err(StreamFailure::StaleGeneration)),
        }
    }
}

fn check_kind(
    role: Role,
    capabilities: u32,
    kind: DataKind,
    outgoing: bool,
) -> Result<(), StreamFailure> {
    if kind == DataKind::Video && (role == Role::Host) != outgoing {
        return Err(StreamFailure::Direction);
    }
    if capabilities & kind.capability() == 0 {
        return Err(StreamFailure::Capability);
    }
    Ok(())
}

struct Output {
    stream: SendStream,
    sequence: SendSequence,
    finished: bool,
}
impl Output {
    fn new(stream: SendStream) -> Self {
        Self {
            stream,
            sequence: SendSequence::new(0),
            finished: false,
        }
    }

    fn acknowledged(mut self) {
        self.finished = true;
    }
}
impl Drop for Output {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.stream.reset(RETIRED.into());
        }
    }
}
impl LaneIo for Output {
    const INBOUND: bool = false;
    type Reply = ();

    fn entry(lanes: &mut Lanes, kind: DataKind) -> &mut Option<Entry<Self>> {
        &mut lanes.send[lane_index(kind)]
    }
}

struct Input(RecvStream);
impl Drop for Input {
    fn drop(&mut self) {
        let _ = self.0.stop(RETIRED.into());
    }
}
struct ReceiveLane {
    input: Input,
    order: ReceiveOrder,
}
impl LaneIo for ReceiveLane {
    const INBOUND: bool = true;
    type Reply = Option<DataFrame>;

    fn entry(lanes: &mut Lanes, kind: DataKind) -> &mut Option<Entry<Self>> {
        &mut lanes.receive[lane_index(kind)]
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct VideoWriteDeadline {
    pub(crate) age: Option<Instant>,
    pub(crate) bootstrap_end: Option<Instant>,
}

impl VideoWriteDeadline {
    pub(crate) fn at(self) -> Option<Instant> {
        match (self.age, self.bootstrap_end) {
            (Some(age), Some(end)) => Some(age.min(end)),
            (age, end) => age.or(end),
        }
    }

    pub(crate) fn check(self, now: impl FnOnce() -> Instant) -> Result<(), StreamFailure> {
        if let Some(at) = self.at()
            && now() >= at
        {
            return Err(if self.bootstrap_end == Some(at) {
                StreamFailure::VideoBootstrapDeadline
            } else {
                StreamFailure::VideoFrameAge
            });
        }
        Ok(())
    }

    pub(crate) fn check_publish(self, now: impl FnOnce() -> Instant) -> Result<(), StreamFailure> {
        if self.bootstrap_end.is_some() {
            self.check(now)?;
        }
        Ok(())
    }
}

pub(crate) fn video_write_error(error: StreamFailure) -> VideoFailure {
    match error {
        StreamFailure::VideoFrameAge => VideoFailure::FrameAge,
        error => error.into(),
    }
}

async fn write_timed<const N: usize>(
    parts: [&[u8]; N],
    deadline: VideoWriteDeadline,
    mut now: impl FnMut() -> Instant,
    mut write: impl FnMut(&mut Context<'_>, &[u8]) -> Poll<Result<usize, quinn::WriteError>>,
) -> Result<(), StreamFailure> {
    let mut parts = parts.into_iter();
    let mut remaining = &[][..];
    poll_fn(|cx| {
        loop {
            if remaining.is_empty() {
                let Some(part) = parts.next() else {
                    return Poll::Ready(Ok(()));
                };
                remaining = part;
                continue;
            }
            // One call is one Quinn write poll. A single scheduler poll can
            // include the whole header and several partial body writes.
            deadline.check(&mut now)?;
            let written = ready!(write(cx, remaining))?;
            remaining = remaining
                .get(written..)
                .filter(|_| written != 0)
                .ok_or(StreamFailure::WriteProgress)?;
        }
    })
    .await
}

#[cfg(test)]
async fn write_aged_frame(
    header: &[u8],
    payload: &[u8],
    age: Instant,
    now: impl FnMut() -> Instant,
    write: impl FnMut(&mut Context<'_>, &[u8]) -> Poll<Result<usize, quinn::WriteError>>,
) -> Result<(), StreamFailure> {
    write_timed(
        [header, payload],
        VideoWriteDeadline {
            age: Some(age),
            bootstrap_end: None,
        },
        now,
        write,
    )
    .await
}

#[cfg(test)]
mod outbound_write_tests {
    use super::*;
    use std::{cell::Cell, time::Duration};

    #[test]
    fn successor_cutoff_does_not_poll_ready_preamble_or_frame_with_timer_pending() {
        for age in [None, Some(Duration::from_secs(2))] {
            let before = Instant::now();
            let end = before + Duration::from_secs(1);
            let now = Cell::new(before);
            let deadline = VideoWriteDeadline {
                age: age.map(|age| before + age),
                bootstrap_end: Some(end),
            };
            let polls = Cell::new(0);
            let mut work = std::pin::pin!(write_timed(
                [b"first"],
                deadline,
                || now.get(),
                |_, bytes| {
                    polls.set(polls.get() + 1);
                    if now.get() < end {
                        Poll::Pending
                    } else {
                        Poll::Ready(Ok(bytes.len()))
                    }
                }
            ));
            let timer_polls = Cell::new(0);
            let mut timer = std::pin::pin!(poll_fn(|_| {
                timer_polls.set(timer_polls.get() + 1);
                Poll::<()>::Pending
            }));
            let mut drive = std::pin::pin!(poll_fn(|cx| {
                assert!(timer.as_mut().poll(cx).is_pending());
                work.as_mut().poll(cx)
            }));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(drive.as_mut().poll(&mut cx).is_pending());
            assert_eq!(polls.get(), 1);
            now.set(end);
            let result = drive.as_mut().poll(&mut cx);
            assert_eq!(timer_polls.get(), 2);
            assert_eq!(polls.get(), 1, "invoked a ready write at the hard cutoff");
            assert!(matches!(
                result,
                Poll::Ready(Err(StreamFailure::VideoBootstrapDeadline))
            ));
        }
    }

    #[test]
    fn successor_cutoff_blocks_same_poll_preamble_header_and_payload_retries() {
        for (parts, crossing_call) in [
            ([&b"preamble"[..], &b""[..]], 1),
            ([&b"head"[..], &b"body"[..]], 1),
            ([&b"head"[..], &b"body"[..]], 2),
        ] {
            let before = Instant::now();
            let end = before + Duration::from_secs(1);
            let now = Cell::new(before);
            let deadline = VideoWriteDeadline {
                age: (!parts[1].is_empty()).then_some(end + Duration::from_secs(1)),
                bootstrap_end: Some(end),
            };
            let polls = Cell::new(0);
            let accepted = Cell::new(0);
            let mut work = std::pin::pin!(write_timed(
                parts,
                deadline,
                || now.get(),
                |_, bytes| {
                    polls.set(polls.get() + 1);
                    let count = if polls.get() == crossing_call {
                        now.set(end);
                        2
                    } else {
                        bytes.len()
                    };
                    accepted.set(accepted.get() + count);
                    Poll::Ready(Ok(count))
                }
            ));
            let result = work.as_mut().poll(&mut Context::from_waker(Waker::noop()));
            assert_eq!(
                polls.get(),
                crossing_call,
                "retried a partial write in the same scheduler poll at cutoff"
            );
            assert_eq!(accepted.get(), if crossing_call == 1 { 2 } else { 6 });
            assert!(matches!(
                result,
                Poll::Ready(Err(StreamFailure::VideoBootstrapDeadline))
            ));
        }
    }

    #[test]
    fn successor_cutoff_rechecks_completed_write_before_b2_and_codec_commits() {
        for bootstrap_end_is_at_commit in [false, true] {
            let before = Instant::now();
            let end = before + Duration::from_secs(1);
            let after = end + Duration::from_secs(1);
            let now = Cell::new(before);
            let deadline = VideoWriteDeadline {
                age: Some(after),
                bootstrap_end: Some(end),
            };
            let accepted = Cell::new(0);
            let b2_commits = Cell::new(0);
            let codec_commits = Cell::new(0);
            let mut operation = std::pin::pin!(async {
                write_timed(
                    [&b"head"[..], &b"body"[..]],
                    deadline,
                    || now.get(),
                    |_, bytes| {
                        accepted.set(accepted.get() + bytes.len());
                        if bytes == b"body" && bootstrap_end_is_at_commit {
                            now.set(end);
                        }
                        Poll::Ready(Ok(bytes.len()))
                    },
                )
                .await?;
                deadline.check_publish(|| now.get())?; // Same gate as B2 result publication.
                b2_commits.set(b2_commits.get() + 1);
                now.set(end);
                deadline.check(|| now.get())?; // Same gate as codec commit.
                codec_commits.set(codec_commits.get() + 1);
                Ok::<_, StreamFailure>(())
            });
            let result = operation
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()));
            assert_eq!(
                accepted.get(),
                8,
                "the early writes must succeed exactly once"
            );
            assert_eq!(
                b2_commits.get(),
                usize::from(!bootstrap_end_is_at_commit),
                "B2 publication at cutoff"
            );
            assert_eq!(codec_commits.get(), 0, "codec commit at cutoff");
            assert!(matches!(
                result,
                Poll::Ready(Err(StreamFailure::VideoBootstrapDeadline))
            ));
        }
    }

    #[test]
    fn successor_cutoff_preserves_early_progress_and_does_not_replace_source_age_or_write_error() {
        let before = Instant::now();
        let age = before + Duration::from_secs(1);
        let end = age + Duration::from_secs(1);
        let deadline = VideoWriteDeadline {
            age: Some(age),
            bootstrap_end: Some(end),
        };
        assert_eq!(deadline.at(), Some(age));
        assert!(matches!(
            deadline.check(|| age),
            Err(StreamFailure::VideoFrameAge)
        ));
        let now = Cell::new(before);
        let mut calls = Vec::new();
        let result = {
            let mut work = std::pin::pin!(write_timed(
                [b"preamble"],
                deadline,
                || now.get(),
                |_, bytes| {
                    calls.push(bytes.to_vec());
                    match calls.len() {
                        1 => Poll::Ready(Ok(3)),
                        2 => Poll::Pending,
                        _ => {
                            now.set(end);
                            Poll::Ready(Err(quinn::WriteError::ClosedStream))
                        }
                    }
                }
            ));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(work.as_mut().poll(&mut cx).is_pending());
            work.as_mut().poll(&mut cx)
        };
        assert_eq!(
            calls,
            [b"preamble".to_vec(), b"amble".to_vec(), b"amble".to_vec()]
        );
        assert!(matches!(
            result,
            Poll::Ready(Err(StreamFailure::Write(quinn::WriteError::ClosedStream)))
        ));
    }

    #[tokio::test]
    async fn aged_write_never_polls_payload_after_header_consumes_budget() {
        let now = Cell::new(Instant::now());
        let deadline = now.get() + Duration::from_secs(1);
        let mut calls = Vec::new();
        let result = write_aged_frame(
            b"head",
            b"body",
            deadline,
            || now.get(),
            |_, bytes| {
                calls.push(bytes.to_vec());
                now.set(deadline);
                Poll::Ready(Ok(bytes.len()))
            },
        )
        .await;
        assert_eq!(calls, [b"head".to_vec()]);
        assert!(matches!(result, Err(StreamFailure::VideoFrameAge)));
    }

    #[tokio::test]
    async fn aged_write_never_polls_partial_payload_remainder_at_expiry() {
        let now = Cell::new(Instant::now());
        let deadline = now.get() + Duration::from_secs(1);
        let mut calls = Vec::new();
        let result = write_aged_frame(
            b"head",
            b"body",
            deadline,
            || now.get(),
            |_, bytes| {
                calls.push(bytes.to_vec());
                if calls.len() == 2 {
                    now.set(deadline);
                    return Poll::Ready(Ok(2));
                }
                Poll::Ready(Ok(bytes.len()))
            },
        )
        .await;
        assert_eq!(calls, [b"head".to_vec(), b"body".to_vec()]);
        assert!(matches!(result, Err(StreamFailure::VideoFrameAge)));
    }

    #[tokio::test]
    async fn aged_write_pending_retry_keeps_offset_and_checks_deadline() {
        for expire in [false, true] {
            let now = Cell::new(Instant::now());
            let deadline = now.get() + Duration::from_secs(1);
            let mut calls = Vec::new();
            let result = {
                let mut future = std::pin::pin!(write_aged_frame(
                    b"head",
                    b"body",
                    deadline,
                    || now.get(),
                    |_, bytes| {
                        calls.push(bytes.to_vec());
                        match calls.len() {
                            1 => Poll::Ready(Ok(2)),
                            2 => Poll::Pending,
                            _ => Poll::Ready(Ok(bytes.len())),
                        }
                    }
                ));
                let mut cx = Context::from_waker(Waker::noop());
                assert!(future.as_mut().poll(&mut cx).is_pending());
                if expire {
                    now.set(deadline);
                }
                future.as_mut().poll(&mut cx)
            };
            if expire {
                assert_eq!(calls, [b"head".to_vec(), b"ad".to_vec()]);
                assert!(matches!(
                    result,
                    Poll::Ready(Err(StreamFailure::VideoFrameAge))
                ));
            } else {
                assert_eq!(
                    calls,
                    [
                        b"head".to_vec(),
                        b"ad".to_vec(),
                        b"ad".to_vec(),
                        b"body".to_vec()
                    ]
                );
                assert!(matches!(result, Poll::Ready(Ok(()))));
            }
        }
    }

    #[tokio::test]
    async fn aged_write_zero_progress_and_transport_error_are_not_age() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(1);
        for zero in [true, false] {
            let mut calls = 0;
            let result = write_aged_frame(
                b"head",
                b"body",
                deadline,
                || now,
                |_, _| {
                    calls += 1;
                    assert_eq!(calls, 1);
                    Poll::Ready(if zero {
                        Ok(0)
                    } else {
                        Err(quinn::WriteError::ClosedStream)
                    })
                },
            )
            .await;
            assert!(matches!(
                (zero, result),
                (true, Err(StreamFailure::WriteProgress))
                    | (
                        false,
                        Err(StreamFailure::Write(quinn::WriteError::ClosedStream))
                    )
            ));
        }
    }
}

/// A session send handle. Raw writes and raw finish apply only to bulk.
pub struct DataWriter {
    slot: Option<Slot<Output>>,
    kind: DataKind,
    pub(crate) bootstrap_end: Option<Instant>,
}
impl DataWriter {
    pub(crate) fn video_scope(&self) -> Result<VideoScope, VideoFailure> {
        self.slot
            .as_ref()
            .ok_or(StreamFailure::Closed)?
            .video_scope()
    }

    pub(crate) fn with_current<R>(&self, action: impl FnOnce() -> R) -> Result<R, StreamFailure> {
        self.slot
            .as_ref()
            .ok_or(StreamFailure::Closed)?
            .with_current(action)
    }

    /// Write one bounded bulk frame. Canceling an in-flight write resets the
    /// stream, even if it sent part of the frame. Retain the same pinned future
    /// to let that write resume. Video returns [`StreamFailure::TypedVideoRequired`]
    /// without changing the handle; use [`Self::into_video`].
    pub async fn send(&mut self, bytes: &[u8]) -> Result<(), StreamFailure> {
        self.kind.require_bulk()?;
        let slot = self.start_frame(&[bytes], VideoWriteDeadline::default())?;
        slot.result().await?;
        self.slot = Some(slot);
        Ok(())
    }

    pub(crate) async fn send_video_fragment(
        &mut self,
        parts: &[&[u8]],
        deadline: VideoWriteDeadline,
        before: impl FnMut(&mut Context<'_>) -> Result<(), VideoFailure>,
    ) -> Result<(), VideoFailure> {
        let slot = self
            .start_frame(parts, deadline)
            .map_err(video_write_error)?;
        slot.streams
            .drive_with(before, |state, cx| {
                // Recheck the time after acquiring the B2 fence. A check
                // made before locking cannot cover arbitrary lock contention.
                slot.entry(state)?;
                deadline.check(Instant::now).map_err(video_write_error)?;
                slot.poll_result(state, cx, deadline)
                    .map_err(video_write_error)
            })
            .await?;
        self.slot = Some(slot);
        Ok(())
    }

    fn start_frame(
        &mut self,
        parts: &[&[u8]],
        deadline: VideoWriteDeadline,
    ) -> Result<Slot<Output>, StreamFailure> {
        let mut size = 0;
        for part in parts {
            if part.len() > MAX_DATA_BODY - size {
                return Err(WireError::PayloadTooLarge.into());
            }
            size += part.len();
        }
        if size == 0 {
            return Err(WireError::EmptyPayload.into());
        }
        let slot = self.slot.take().ok_or(StreamFailure::Closed)?;
        let generation = slot.generation;
        let kind = slot.kind;
        slot.start(|mut output| {
            // The owned job must be destructible without its caller, including
            // the bounded payload of a write waiting for stream credit.
            let mut bytes = Vec::with_capacity(size);
            for part in parts {
                bytes.extend_from_slice(part);
            }
            Box::pin(async move {
                // Only recovery adds a new gate before reserving a sequence;
                // ordinary age-limited frames retain the existing checks.
                deadline.check_publish(Instant::now)?;
                let header = Header::new(
                    kind.wire(),
                    generation,
                    output.sequence.reserve()?,
                    bytes.len() as u32,
                )?
                .encode()?;
                if deadline.at().is_some() {
                    write_timed(
                        [&header, &bytes],
                        deadline,
                        Instant::now,
                        |cx, remaining| Pin::new(&mut output.stream).poll_write(cx, remaining),
                    )
                    .await?;
                } else {
                    output.stream.write_all(&header).await?;
                    output.stream.write_all(&bytes).await?;
                }
                Ok((Some(output), ()))
            })
        })?;
        Ok(slot)
    }

    /// End a bulk stream and wait for QUIC acknowledgment (not application
    /// consumption). Once started, finish leaves the bulk handle closed.
    /// Video returns [`StreamFailure::TypedVideoRequired`] without changing
    /// the handle; use [`Self::into_video`].
    pub async fn finish(&mut self) -> Result<(), StreamFailure> {
        self.kind.require_bulk()?;
        self.finish_lane().await
    }

    pub(crate) async fn finish_lane(&mut self) -> Result<(), StreamFailure> {
        let slot = self.slot.take().ok_or(StreamFailure::Closed)?;
        slot.start(|mut output| {
            Box::pin(async move {
                output.stream.finish()?;
                if output.stream.stopped().await?.is_some() {
                    return Err(StreamFailure::Closed);
                }
                output.acknowledged();
                Ok((None, ()))
            })
        })?;
        slot.result().await
    }
}

/// A raw bulk frame received on an admitted session lane.
#[derive(Debug)]
pub struct DataFrame {
    /// Includes the generation for callers that retain frames out of band.
    pub header: Header,
    pub bytes: Vec<u8>,
}

/// A session receive handle. Dispatch by kind before attempting payload I/O.
pub struct DataReader {
    slot: Option<Slot<ReceiveLane>>,
    kind: DataKind,
}
impl DataReader {
    pub(crate) fn presentation_authority(&self) -> Result<PresentationAuthority, StreamFailure> {
        let slot = self.slot.as_ref().ok_or(StreamFailure::Closed)?;
        Ok(slot.streams.presentation_authority())
    }

    pub(crate) fn video_scope(&self) -> Result<(VideoScope, bool), VideoFailure> {
        let slot = self.slot.as_ref().ok_or(StreamFailure::Closed)?;
        Ok((slot.video_scope()?, slot.streams.0.interactive))
    }

    pub(crate) fn with_current<R>(&self, action: impl FnOnce() -> R) -> Result<R, StreamFailure> {
        self.slot
            .as_ref()
            .ok_or(StreamFailure::Closed)?
            .with_current(action)
    }

    pub fn kind(&self) -> DataKind {
        self.kind
    }

    /// Read one bounded bulk frame; cancellation or malformed framing retires
    /// this stream. `None` is only a clean EOF at a frame boundary. Video
    /// returns [`StreamFailure::TypedVideoRequired`] without changing the
    /// handle; use [`Self::into_video`].
    pub async fn receive(&mut self) -> Result<Option<DataFrame>, StreamFailure> {
        self.kind.require_bulk()?;
        self.receive_frame(None).await
    }

    // Only at a complete interactive picture boundary. Keep the idle stream
    // in the owner's slot so rollover or close can destroy it synchronously.
    pub(crate) async fn wait_video_byte(&mut self) -> Result<Option<u8>, StreamFailure> {
        let slot = self.slot.as_ref().ok_or(StreamFailure::Closed)?;
        slot.streams
            .drive_until_retired(
                |_| Ok(()),
                |state, cx| {
                    let Work::Idle(Some(lane)) = &mut slot.entry(state)?.work else {
                        return Poll::Ready(Err(StreamFailure::Closed));
                    };
                    let mut byte = [0];
                    let n = ready!(lane.input.0.poll_read(cx, &mut byte))?;
                    Poll::Ready(Ok((n != 0).then_some(byte[0])))
                },
            )
            .await
    }

    pub(crate) async fn receive_frame(
        &mut self,
        first: Option<u8>,
    ) -> Result<Option<DataFrame>, StreamFailure> {
        let slot = self.slot.take().ok_or(StreamFailure::Closed)?;
        slot.start(|mut lane| {
            Box::pin(async move {
                let input = &mut lane.input.0;
                let mut bytes = [0; HEADER_LEN];
                if let Some(byte) = first {
                    bytes[0] = byte;
                } else if input.read(&mut bytes[..1]).await?.is_none() {
                    return Ok((None, None));
                }
                input.read_exact(&mut bytes[1..]).await?;
                let header = checked_header(&mut lane.order, &bytes)?;
                let mut body = vec![0; header.payload_len as usize];
                input.read_exact(&mut body).await?;
                Ok((
                    Some(lane),
                    Some(DataFrame {
                        header,
                        bytes: body,
                    }),
                ))
            })
        })?;
        let frame = slot.result().await?;
        if frame.is_some() {
            self.slot = Some(slot);
        }
        Ok(frame)
    }
}

fn checked_header(
    order: &mut ReceiveOrder,
    bytes: &[u8; HEADER_LEN],
) -> Result<Header, StreamFailure> {
    let header = Header::decode(bytes)?;
    order.accept(&header)?;
    if header.payload_len as usize > MAX_DATA_BODY {
        return Err(WireError::PayloadTooLarge.into());
    }
    Ok(header)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::ready as ready_now,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
        task::Waker,
    };

    impl DataStreams {
        // The typed writer cannot deliberately stall partway through a header.
        pub(crate) async fn send_partial_video_header(&self) {
            let n = self
                .drive(|state, cx| {
                    let entry = Output::entry(&mut state.lanes, DataKind::Video)
                        .as_mut()
                        .unwrap();
                    let Work::Idle(Some(output)) = &mut entry.work else {
                        panic!("expected idle video writer")
                    };
                    let n = ready!(Pin::new(&mut output.stream).poll_write(cx, &[0]))?;
                    Poll::Ready(Ok(n))
                })
                .await
                .unwrap();
            assert_eq!(n, 1);
        }
    }

    #[tokio::test]
    async fn raw_video_io_rejects_kind_before_accessing_slot() {
        // No slot or transport exists: dispatch must reject the immutable
        // lane kind without attempting to read or even look up its cursor.
        let mut reader = DataReader {
            slot: None,
            kind: DataKind::Video,
        };
        assert!(matches!(
            reader.receive().await,
            Err(StreamFailure::TypedVideoRequired)
        ));
        let mut writer = DataWriter {
            slot: None,
            kind: DataKind::Video,
            bootstrap_end: None,
        };
        for bytes in [&[][..], b"bulk bytes"] {
            assert!(matches!(
                writer.send(bytes).await,
                Err(StreamFailure::TypedVideoRequired)
            ));
        }
        assert!(matches!(
            writer.finish().await,
            Err(StreamFailure::TypedVideoRequired)
        ));
    }

    #[test]
    fn ready_candidate_is_not_queued_behind_a_pending_candidate() {
        let first = Arc::new(AtomicUsize::new(0));
        let unblocked = Arc::new(AtomicBool::new(false));
        let (polls, gate) = (first.clone(), unblocked.clone());
        let pending_first = Box::pin(poll_fn(move |_| {
            polls.fetch_add(1, Relaxed);
            if gate.load(Relaxed) {
                Poll::Ready(Ok(1))
            } else {
                Poll::Pending
            }
        }));
        let mut candidates: [Option<Job<u8>>; 2] =
            [Some(pending_first), Some(Box::pin(ready_now(Ok(2))))];
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(
            poll_candidate_set(&mut candidates, |candidate| candidate
                .as_mut()
                .poll(&mut cx)),
            Poll::Ready(Ok(2))
        ));
        assert_eq!(first.load(Relaxed), 1);
        assert!(candidates[0].is_some());
        assert!(candidates[1].is_none());
        assert!(
            poll_candidate_set(&mut candidates, |candidate| candidate
                .as_mut()
                .poll(&mut cx))
            .is_pending()
        );
        unblocked.store(true, Relaxed);
        assert!(matches!(
            poll_candidate_set(&mut candidates, |candidate| candidate
                .as_mut()
                .poll(&mut cx)),
            Poll::Ready(Ok(1))
        ));
        assert_eq!(first.load(Relaxed), 3);
    }

    #[test]
    fn typed_preamble_validation_without_transport() {
        let session = [7; 16];
        let mut bytes = [0; DATA_PREAMBLE_LEN];
        bytes[1..17].copy_from_slice(&session);
        bytes[17..].copy_from_slice(&1u64.to_be_bytes());
        assert!(matches!(
            Preamble::decode(&bytes, Role::Host, session, CAP_BULK),
            Err(StreamFailure::Wire(WireError::WrongKind))
        ));
        bytes[0] = 2;
        assert!(matches!(
            Preamble::decode(&bytes, Role::Host, session, CAP_VIDEO),
            Err(StreamFailure::Direction)
        ));
        assert!(matches!(
            Preamble::decode(&bytes, Role::Client, session, CAP_BULK),
            Err(StreamFailure::Capability)
        ));
        bytes[0] = 3;
        assert!(matches!(
            Preamble::decode(&bytes, Role::Host, [8; 16], CAP_BULK),
            Err(StreamFailure::WrongSession)
        ));
        let current = Preamble::decode(&bytes, Role::Host, session, CAP_BULK).unwrap();
        assert!(matches!(
            current.confirm(Role::Host, Generation::Current(1)),
            Poll::Ready(Ok(()))
        ));
        assert!(matches!(
            current.confirm(Role::Host, Generation::Current(2)),
            Poll::Ready(Err(StreamFailure::StaleGeneration))
        ));
        bytes[17..].copy_from_slice(&2u64.to_be_bytes());
        let future = Preamble::decode(&bytes, Role::Client, session, CAP_BULK).unwrap();
        assert!(
            future
                .confirm(Role::Client, Generation::Current(1))
                .is_pending()
        );
        assert!(matches!(
            future.confirm(Role::Host, Generation::Current(1)),
            Poll::Ready(Err(StreamFailure::StaleGeneration))
        ));
    }

    #[test]
    fn typed_record_validation_before_body_allocation() {
        let mut order = ReceiveOrder::new(Kind::File, 1);
        let encoded = |kind, generation, length| {
            Header::new(kind, generation, 0, length)
                .unwrap()
                .encode()
                .unwrap()
        };
        for (kind, generation, length, expected) in [
            (Kind::Video, 1, 1, WireError::WrongKind),
            (Kind::File, 2, 1, WireError::WrongGeneration),
            (
                Kind::File,
                1,
                MAX_DATA_BODY as u32 + 1,
                WireError::PayloadTooLarge,
            ),
        ] {
            let mut order = ReceiveOrder::new(Kind::File, 1);
            assert!(
                matches!(checked_header(&mut order, &encoded(kind, generation, length)), Err(StreamFailure::Wire(actual)) if actual == expected)
            );
        }
        let valid = encoded(Kind::File, 1, 1);
        assert_eq!(checked_header(&mut order, &valid).unwrap().sequence, 0);
        assert!(matches!(
            checked_header(&mut order, &valid),
            Err(StreamFailure::Wire(WireError::StaleSequence))
        ));
    }
}
