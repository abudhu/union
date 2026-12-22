//! One ordered live lane. Only the typed reader may leave the decoder owner.
use std::{future::poll_fn, pin::pin, task::Poll, thread, time::Duration};

use tokio::sync::{mpsc, oneshot, watch};
use union_net::{ReceivedVideo, StreamFailure};

use super::*;
use crate::presentation::EnqueueAttempt;

// Give the main thread several service turns (including an async Sharp job)
// before allowing replacement. This is not an input freshness deadline.
const ENQUEUE_GRACE: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LaneEnd {
    Eof,
    Cancelled,
    Notice,
    Reset,
    Stale,
    Failed,
}

pub struct LanePlayback {
    pub end: LaneEnd,
    /// Includes complete AUs discarded before decoder admission.
    pub received_picture: bool,
    pub configured: bool,
    pub teardown_failed: bool,
    pub result: Result<(), String>,
    eof_observed_at: Option<Instant>,
}

/// One gate per generation. Publish Notice or Cancelled before withdrawing
/// the reader or the presentation slot. Neither is a typed video terminal.
pub struct DecoderGate {
    /// Coalesced hint only. The main thread must still poll control and
    /// verify the current presentation owner before using the image.
    pub frame_ready: std::sync::Arc<tokio::sync::Notify>,
    pub presentation: watch::Receiver<Option<EnqueueAttempt>>,
    pub stop: watch::Receiver<Option<LaneEnd>>,
}

impl DecoderGate {
    /// Pair the scheduler's stop publication with a short synchronous bind,
    /// scope check or completed-image handoff. Never span native decode or a
    /// wait: cancellation must remain independent of a blocked decoder.
    pub fn if_running<T>(&self, work: impl FnOnce() -> T) -> Option<T> {
        let stop = self.stop.borrow();
        stop.is_none().then(work)
    }

    fn stop_reason(&self) -> LaneEnd {
        if *self.stop.borrow() == Some(LaneEnd::Notice) {
            LaneEnd::Notice
        } else {
            LaneEnd::Cancelled
        }
    }

    pub async fn stopped(&mut self) -> LaneEnd {
        let _ = self.stop.changed().await;
        self.stop_reason()
    }

    pub async fn wait_enqueued(&mut self, sequence: u64) -> Option<LaneEnd> {
        let ack = Some(EnqueueAttempt::Enqueued(sequence));
        let enqueued = tokio::select! {
            biased;
            _ = self.stop.changed() => false,
            result = self.presentation.wait_for(|attempt| *attempt == ack) => result.is_ok(),
        };
        (!enqueued).then(|| self.stop_reason())
    }
}

enum ReadFailure {
    Reset,
    Stale,
    Other(VideoFailure),
}

impl From<VideoFailure> for ReadFailure {
    fn from(error: VideoFailure) -> Self {
        if error.is_retired_lane_reset() {
            Self::Reset
        } else if matches!(error, VideoFailure::Stream(StreamFailure::StaleGeneration)) {
            Self::Stale
        } else {
            Self::Other(error)
        }
    }
}

trait LaneReader: Send + 'static {
    type Owned: Send;
    async fn read(&mut self) -> Result<Option<Self::Owned>, ReadFailure>;
    fn unpack(record: &Self::Owned) -> (VideoScope, Record<'_>);
}

impl LaneReader for VideoReader {
    type Owned = ReceivedVideo;

    async fn read(&mut self) -> Result<Option<Self::Owned>, ReadFailure> {
        self.receive().await.map_err(Into::into)
    }

    fn unpack(record: &ReceivedVideo) -> (VideoScope, Record<'_>) {
        (record.scope(), record.record())
    }
}

enum ReadEnd {
    Stopped,
    Eof(Instant),
    Error(ReadFailure),
}

async fn read_ahead<R: LaneReader>(
    mut reader: R,
    mut stop: watch::Receiver<Option<LaneEnd>>,
    slot: mpsc::Sender<(R::Owned, tokio::time::Instant)>,
    reset: impl FnOnce(),
    received_picture: &mut bool,
) -> ReadEnd {
    let fence = stop.clone();
    loop {
        // Reserve *before* starting the typed read (and its one original
        // deadline). A queued record and a second assembly must never coexist.
        let permit = tokio::select! {
            biased;
            _ = stop.changed() => return ReadEnd::Stopped,
            permit = slot.reserve() => match permit {
                Ok(permit) => permit,
                Err(_) => return ReadEnd::Stopped,
            },
        };
        // The scheduler can retire the connection *during* a select turn.
        // Fence just one synchronous poll, never the pending read. A real
        // typed error observed by that poll must survive a later stop.
        let mut read = pin!(reader.read());
        let next = tokio::select! {
            biased;
            _ = stop.changed() => return ReadEnd::Stopped,
            () = slot.closed() => return ReadEnd::Stopped,
            next = poll_fn(|cx| {
                let stop = fence.borrow();
                if stop.is_some() {
                    return Poll::Ready(None);
                }
                read.as_mut().poll(cx).map(Some)
            }) => match next {
                Some(next) => next,
                None => return ReadEnd::Stopped,
            },
        };
        match next {
            // An AU may sit in this slot while the prior image waits for
            // acknowledgment. Preserve receipt age across that entire wait.
            Ok(Some(record)) => {
                let at = tokio::time::Instant::now();
                // Once the first AU arrives no later record needs inspection.
                // A notice may stop the decoder before it consumes this slot.
                if !*received_picture {
                    *received_picture = matches!(R::unpack(&record).1, Record::AccessUnit(_));
                }
                permit.send((record, at));
            }
            Ok(None) => return ReadEnd::Eof(Instant::now()),
            Err(error) => {
                if matches!(error, ReadFailure::Reset) {
                    reset(); // Start recovery now, even if VT is blocked.
                }
                return ReadEnd::Error(error);
            }
        }
    }
}

// VideoReader::receive's borrowing future need not be Send. Move just its
// owner once, and poll it in place with the live runtime's driver. Closing
// the only slot cancels both a pending reservation and a partial read.
struct Intake<T> {
    slot: mpsc::Receiver<(T, tokio::time::Instant)>,
    done: oneshot::Receiver<()>,
    worker: Option<thread::JoinHandle<(ReadEnd, bool)>>,
}

impl<T: Send + 'static> Intake<T> {
    fn start(
        reader: impl LaneReader<Owned = T>,
        stop: watch::Receiver<Option<LaneEnd>>,
        reset: impl FnOnce() + Send + 'static,
    ) -> Result<Self, String> {
        let (tx, slot) = mpsc::channel(1);
        let (finished, done) = oneshot::channel();
        let driver = tokio::runtime::Handle::current();
        let worker = thread::Builder::new()
            .name("union-view-reader".into())
            .spawn(move || {
                let mut received_picture = false;
                let end =
                    driver.block_on(read_ahead(reader, stop, tx, reset, &mut received_picture));
                // Wake an acknowledgment wait on error, not just a waiting read.
                drop(finished);
                (end, received_picture)
            })
            .map_err(|error| format!("start typed video reader: {error}"))?;
        Ok(Self {
            slot,
            done,
            worker: Some(worker),
        })
    }

    fn finish(mut self) -> Result<(ReadEnd, bool), String> {
        self.slot.close();
        self.worker
            .take()
            .unwrap()
            .join()
            .map_err(|_| "typed video reader panicked".into())
    }
}

impl<T> Drop for Intake<T> {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            // Also scope the reader to a cancelled or unwinding decoder.
            self.slot.close();
            let _ = worker.join();
        }
    }
}

impl VideoConsumer {
    /// Run a bound presented lane on its blocking decoder owner. The reset
    /// observer must not wait; it grants no authority to advance generations.
    /// Only paired interactive playback may replace unserviced completed images.
    pub async fn play_live(
        &mut self,
        gate: DecoderGate,
        interactive: bool,
        reset: impl FnOnce() + Send + 'static,
    ) -> Result<LanePlayback, String> {
        if self.chain.presentation.is_none() {
            return Err("live playback requires a bound presentation".into());
        }
        let reader = self.reader.take().ok_or("video lane is retired")?;
        let mut op = Receive {
            owner: self,
            finished: false,
        };
        let playback = play(
            &mut op.owner.chain,
            reader,
            gate,
            interactive,
            StreamDecoder::open,
            reset,
        )
        .await;
        op.owner.eof_observed_at = playback.eof_observed_at;
        op.finished = true;
        Ok(playback)
    }
}

async fn play<D: DecodeBackend, A: LiveAuthority, R: LaneReader>(
    chain: &mut Chain<D, A>,
    reader: R,
    mut gate: DecoderGate,
    interactive: bool,
    mut open: impl FnMut(CodecConfig<'_>) -> Result<D, String>,
    reset: impl FnOnce() + Send + 'static,
) -> LanePlayback {
    let mut intake = match Intake::start(reader, gate.stop.clone(), reset) {
        Ok(intake) => intake,
        Err(error) => return finish(chain, LaneEnd::Failed, Err(error), None, false),
    };
    // The last decoded sequence is still the EOF barrier. A renderer that
    // pinned it can make room for one successor without acknowledging it.
    let mut awaiting_ack = None;
    let mut pinned = false;
    let mut replace_at = None;
    let mut result = Ok(());
    let mut interrupt = loop {
        let stalled = replace_at.is_some_and(|at| tokio::time::Instant::now() >= at);
        tokio::select! {
            biased;
            _ = gate.stop.changed() => break Some(gate.stop_reason()),
            _ = &mut intake.done => break None,
            changed = gate.presentation.changed(), if awaiting_ack.is_some() => {
                if changed.is_err() {
                    break Some(gate.stop_reason());
                }
                match *gate.presentation.borrow_and_update() {
                    Some(EnqueueAttempt::Enqueued(seq)) if awaiting_ack == Some(seq) => {
                        awaiting_ack = None;
                        pinned = false;
                        replace_at = None;
                    }
                    Some(EnqueueAttempt::Started(seq))
                        if interactive && seq != 0 && awaiting_ack == Some(seq) =>
                    {
                        pinned = true;
                    }
                    _ => (),
                }
            }
            () = async { tokio::time::sleep_until(replace_at.unwrap()).await },
                if replace_at.is_some() && !stalled => (),
            Some((record, received)) = intake.slot.recv(),
                if awaiting_ack.is_none() || pinned || stalled => {
                // A read's transport fence can predate an entire native turn.
                // Recheck the exact bound owner before admitting buffered bytes.
                match gate.if_running(|| chain.source.is_current()) {
                    Some(true) => (),
                    Some(false) => break Some(LaneEnd::Stale),
                    None => break Some(gate.stop_reason()),
                }
                let (scope, record) = R::unpack(&record);
                match chain.admit_received(scope, record, received, &mut open, Some(&gate)) {
                    Ok(Event::Configured) => (),
                    Ok(Event::Decoded(meta)) => {
                        awaiting_ack = Some(meta.sequence);
                        gate.frame_ready.notify_one();
                        if std::mem::take(&mut pinned) {
                            chain.report.decoded_ahead_of_enqueue += 1;
                            // Give the new waiting image its own grace. A
                            // stale ACK for the pinned image cannot clear it.
                            replace_at = None;
                        }
                        // The first IDR requires a real enqueue. During a
                        // stall keep decoding in order without a grace per AU.
                        if interactive && meta.sequence != 0 {
                            replace_at
                                .get_or_insert_with(|| tokio::time::Instant::now() + ENQUEUE_GRACE);
                        }
                    }
                    Err(error) => {
                        result = Err(error);
                        break Some(LaneEnd::Failed);
                    }
                }
            }
        }
    };

    // Never let a concurrent notice or cancellation overwrite an observed
    // typed terminal. FIN can be observed early, but cannot acknowledge the
    // last image; RESET and errors must instead interrupt a blocked renderer.
    let mut eof_observed_at = None;
    let mut received_picture = false;
    let end = match intake.finish().map(|(end, received)| {
        received_picture = received;
        end
    }) {
        Ok(ReadEnd::Stopped) => match interrupt {
            Some(reason) => reason,
            None => gate.stopped().await,
        },
        Ok(ReadEnd::Eof(at)) => {
            eof_observed_at = Some(at);
            if let Some(sequence) = awaiting_ack
                && interrupt.is_none()
            {
                interrupt = gate.wait_enqueued(sequence).await;
            }
            LaneEnd::Eof
        }
        Ok(ReadEnd::Error(ReadFailure::Reset)) => LaneEnd::Reset,
        Ok(ReadEnd::Error(ReadFailure::Stale)) => LaneEnd::Stale,
        Ok(ReadEnd::Error(ReadFailure::Other(error))) => {
            result = failure(result, format!("typed video receive: {error}"));
            LaneEnd::Failed
        }
        Err(error) => {
            result = failure(result, error);
            LaneEnd::Failed
        }
    };
    let mut playback = finish(chain, end, result, eof_observed_at, interrupt.is_none());
    playback.received_picture = received_picture;
    playback
}

fn finish<D: DecodeBackend, A: LiveAuthority>(
    chain: &mut Chain<D, A>,
    end: LaneEnd,
    mut result: Result<(), String>,
    eof_observed_at: Option<Instant>,
    uninterrupted: bool,
) -> LanePlayback {
    let configured = chain.session.is_some();
    let retirement = chain.retire();
    let teardown_failed = retirement.is_err();
    if let Err(error) = retirement {
        result = failure(result, format!("decoder teardown: {error}"));
    }
    chain.report.clean_eof = end == LaneEnd::Eof && uninterrupted && result.is_ok();
    LanePlayback {
        end,
        received_picture: false,
        configured,
        teardown_failed,
        result,
        eof_observed_at,
    }
}

fn failure(primary: Result<(), String>, error: String) -> Result<(), String> {
    Err(match primary {
        Ok(()) => error,
        Err(primary) => format!("{primary}; {error}"),
    })
}

#[cfg(test)]
mod tests;
