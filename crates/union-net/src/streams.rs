//! Framing for bounded synthetic bytes. These lanes convey no native or file rights.
use std::{
    future::poll_fn,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    task::{Context, Poll, Wake, Waker, ready},
};

use quinn::{Connection, RecvStream, SendStream};
use tokio::{
    sync::watch,
    time::{Sleep, sleep, timeout},
};
use union_core::{
    session::SessionInfo,
    wire::{CAP_BULK, CAP_VIDEO, HEADER_LEN, Header, Kind, ReceiveOrder, SendSequence, WireError},
};

use crate::{
    Role,
    session::IO_LIMIT,
    tls::{STREAM_WINDOW, inbound_uni_limit},
};

pub const STREAM_RECEIVE_WINDOW: usize = STREAM_WINDOW as usize;
pub const MAX_DATA_BODY: usize = STREAM_RECEIVE_WINDOW;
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
}

#[derive(Debug, thiserror::Error)]
pub enum StreamFailure {
    #[error("data frame: {0:?}")]
    Wire(WireError),
    #[error("data stream has the wrong direction")]
    Direction,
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
    ) -> Poll<Result<T::Reply, StreamFailure>> {
        let entry = self.entry(state)?;
        let Work::Running(job) = &mut entry.work else {
            unreachable!("ticket must start a job before polling its result")
        };
        let result = ready!(job.as_mut().poll(cx));
        match result {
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
            .drive(|state, cx| self.poll_result(state, cx))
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
impl DataStreams {
    pub(crate) fn new(link: &Connection, role: Role, binding: SessionInfo) -> Self {
        let (changed, _) = watch::channel(());
        let close_waker = Waker::from(Arc::new(CloseWake(changed.clone())));
        Self(Arc::new(Shared {
            role,
            binding,
            state: Mutex::new(State {
                link: Some(link.clone()),
                close_wait: None,
                generation: Generation::Current(binding.generation),
                lanes: Lanes::default(),
                incoming: Incoming::default(),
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

    pub(crate) fn is_live(&self) -> bool {
        self.state().live().is_ok()
    }

    pub(crate) fn with_live<T>(&self, action: impl FnOnce() -> T) -> Option<T> {
        let state = self.state();
        state.live().ok()?;
        Some(action())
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
            && state.lanes.send.iter().all(Option::is_none)
            && state.lanes.receive.iter().all(Option::is_none)
            && state.incoming.next.is_none()
            && state.incoming.candidates.iter().all(Option::is_none)
    }

    async fn drive<T>(
        &self,
        mut step: impl FnMut(&mut State, &mut Context<'_>) -> Poll<Result<T, StreamFailure>>,
    ) -> Result<T, StreamFailure> {
        let mut changed = self.0.changed.subscribe();
        timeout(IO_LIMIT, async {
            loop {
                tokio::select! {
                    biased;
                    result = poll_fn(|cx| {
                        let mut state = self.state();
                        // Discovery may be paused at capacity without any
                        // Quinn stream future being polled by this caller.
                        state.check_close(&self.0.close_waker)?;
                        step(&mut state, cx)
                    }) => return result,
                    _ = changed.changed() => {}, // close, retirement, rollover, or released slot
                }
            }
        })
        .await
        .map_err(|_| StreamFailure::Timeout)?
    }

    /// Initiate a video (host only) or bulk stream. Video is used once Quinn
    /// allocates it, even if sending the preamble is canceled. Before allocation,
    /// canceling frees the pending slot. Bulk has an active slot per direction.
    pub async fn open(&self, kind: DataKind) -> Result<DataWriter, StreamFailure> {
        let slot = {
            let mut state = self.state();
            let generation = state.current()?;
            check_kind(self.0.role, self.0.binding.capabilities, kind, true)?;
            let link = state.live()?.clone();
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
        self.drive(|state, cx| {
            if let Work::Allocating(allocate) = &mut slot.entry(state)?.work {
                let mut output = ready!(allocate.as_mut().poll(cx))?;
                // Same generation/slot fence as allocation, before the first
                // preamble write poll. Once allocated, Output owns the reset.
                state.lanes.video_used |= kind == DataKind::Video;
                slot.entry(state)?.work = Work::Running(Box::pin(async move {
                    output.stream.set_priority(kind.priority())?;
                    output.stream.write_all(&preamble).await?;
                    Ok((Some(output), ()))
                }));
            }
            slot.poll_result(state, cx)
        })
        .await?;
        Ok(DataWriter { slot: Some(slot) })
    }

    /// Deliver a confirmed preamble, not necessarily from the first stream
    /// discovered by QUIC. On the client, future-generation data waits for
    /// a separate control receive to verify its generation. Only one local
    /// accept may poll the bounded candidate set; other lanes remain usable.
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

pub struct DataWriter {
    slot: Option<Slot<Output>>,
}
impl DataWriter {
    /// Canceling an in-flight write resets the stream, even if it sent part of
    /// the frame. Retain the same pinned future to let that write resume.
    pub async fn send(&mut self, bytes: &[u8]) -> Result<(), StreamFailure> {
        if bytes.len() > MAX_DATA_BODY {
            return Err(WireError::PayloadTooLarge.into());
        }
        if bytes.is_empty() {
            return Err(WireError::EmptyPayload.into());
        }
        let slot = self.slot.take().ok_or(StreamFailure::Closed)?;
        let generation = slot.generation;
        let kind = slot.kind;
        slot.start(|mut output| {
            // The owned job must be destructible without its caller, including
            // the bounded payload of a write waiting for stream credit.
            let bytes = bytes.to_vec();
            Box::pin(async move {
                let header = Header::new(
                    kind.wire(),
                    generation,
                    output.sequence.reserve()?,
                    bytes.len() as u32,
                )?
                .encode()?;
                output.stream.write_all(&header).await?;
                output.stream.write_all(&bytes).await?;
                Ok((Some(output), ()))
            })
        })?;
        slot.result().await?;
        self.slot = Some(slot);
        Ok(())
    }

    /// End the stream and wait for QUIC acknowledgment (not application consumption).
    pub async fn finish(mut self) -> Result<(), StreamFailure> {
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

#[derive(Debug)]
pub struct DataFrame {
    /// Includes the generation for callers that retain frames out of band.
    pub header: Header,
    pub bytes: Vec<u8>,
}

pub struct DataReader {
    slot: Option<Slot<ReceiveLane>>,
    kind: DataKind,
}
impl DataReader {
    pub fn kind(&self) -> DataKind {
        self.kind
    }

    /// Read one bounded frame; cancellation or malformed framing retires this
    /// stream. `None` is only a clean EOF at a frame boundary.
    pub async fn receive(&mut self) -> Result<Option<DataFrame>, StreamFailure> {
        let slot = self.slot.take().ok_or(StreamFailure::Closed)?;
        slot.start(|mut lane| {
            Box::pin(async move {
                let input = &mut lane.input.0;
                let mut bytes = [0; HEADER_LEN];
                if input.read(&mut bytes[..1]).await?.is_none() {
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
