//! One optional, independently polled bidi on a verified interactive session.
//! Either the connection owner or the text operator can revoke it synchronously.
use std::{collections::VecDeque, pin::pin, sync::Weak, task::Waker};

use union_core::{clipboard::Directions, wire::PasteStamp};

use super::*;
use crate::image::{ImageFrame, ImageLink};
use wire::{Message, Scope, Wire};

mod bidi;
pub(crate) use bidi::{ClipboardBidi, Route};

#[cfg(test)]
mod image_tests;
#[cfg(test)]
mod tests;
mod wire;

const QUEUE_LIMIT: usize = 8;
// The two native owners may finish opening their desktop/window at different
// times, after application admission. Do not apply the per-record I/O budget.
const STARTUP: Duration = Duration::from_secs(15);
const REFRESH: Duration = Duration::from_millis(500);

/// A terminal failure of text sharing only. No native or wire data in errors.
#[derive(Debug, thiserror::Error)]
#[error("clipboard link unavailable")]
pub struct TextError;

/// An ordered application record. IDs are nonzero within an episode.
pub enum TextFrame {
    Offer { id: u64, text: String },
    Request { id: u64 },
    Ack { id: u64, accepted: bool },
}

impl ClientConnection {
    /// Request these directions from the pinned interactive host. Only the
    /// nonempty intersection with the host's permissions can be enabled.
    /// Independent of input focus: leaving the viewer is not a pause.
    pub fn clipboard(&self, directions: Directions) -> Option<ClipboardLink> {
        if self.core.view_finished() {
            return None;
        }
        self.data.clipboard(directions)
    }

    /// An independently consented image lane, never granted by text consent.
    pub fn clipboard_images(&self, directions: Directions) -> Option<ImageLink> {
        if self.core.view_finished() {
            return None;
        }
        self.data.clipboard_images(directions)
    }
}

impl HostConnection<'_> {
    /// Allow one client request, bounded by the host's explicit permissions.
    pub fn clipboard(&self, directions: Directions) -> Option<ClipboardLink> {
        self.data.clipboard(directions)
    }

    /// Bound negotiated image sharing by this host's explicit directions.
    pub fn clipboard_images(&self, directions: Directions) -> Option<ImageLink> {
        self.data.clipboard_images(directions)
    }
}

// The connection keeps one half even if the caller drops the other. A spent
// slot cannot be reopened. Only synchronous protocol turns hold this mutex;
// they never call into native code, the data owner or the control arbiter.
type Slot = Result<Option<Lane>, TextError>;

struct Shared(Mutex<Slot>);

pub(crate) struct TextOwner {
    shared: Arc<Shared>,
}

impl TextOwner {
    pub(crate) fn claim(
        connection: &Connection,
        role: Role,
        info: SessionInfo,
        directions: Directions,
        bidi: Option<ClipboardBidi>,
        route: Route,
    ) -> Option<(Self, ClipboardLink)> {
        if info.capabilities != (CAP_INPUT | CAP_VIDEO) {
            return None;
        }
        if route == Route::Image && bidi.is_none() {
            return None;
        }
        if role == Role::Host && route == Route::Text {
            // Absent host opt-in, neither old peers nor other ALPNs ever get
            // stream credit beyond the one client-originated control stream.
            connection.set_max_concurrent_bi_streams((2 + u32::from(bidi.is_some())).into());
        }
        let lane = Lane {
            connection: connection.clone(),
            wire: None,
            bidi,
            route,
            role,
            info,
            directions,
            startup: Instant::now() + STARTUP,
            paired: false,
            fenced: false,
            active: None,
            epoch: 0,
            sent_epoch: 0,
            rekey: true,
            peer: None,
            next_state: None,
            peer_until: None,
            announced: false,
            visible: false,
            interrupt: false,
            local_baseline: false,
            peer_baseline: false,
            delivered: None,
            installed: None,
            received: VecDeque::new(),
            images: VecDeque::new(),
        };
        let shared = Arc::new(Shared(Mutex::new(Ok(Some(lane)))));
        Some((
            Self {
                shared: shared.clone(),
            },
            ClipboardLink(Self { shared }),
        ))
    }

    pub(crate) fn generation(&self, generation: Option<u64>) {
        if let Ok(Some(lane)) = &mut *self.shared.lock() {
            lane.revoke();
            lane.rekey = true;
            lane.fenced = generation.is_none();
            if let Some(generation) = generation {
                lane.info.generation = generation;
            }
        }
    }
}

impl Drop for TextOwner {
    fn drop(&mut self) {
        *self.shared.lock() = Ok(None);
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Slot> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn turn<T>(
        &self,
        retired: Result<T, TextError>,
        run: impl FnOnce(&mut Lane) -> Result<T, TextError>,
    ) -> Result<T, TextError> {
        let mut guard = self.lock();
        // Session retirement (including ViewFinished) is not an optional
        // clipboard failure. It revokes all authority, including queued reads.
        let Some(lane) = guard.as_mut().map_err(|_| TextError)? else {
            return retired;
        };
        if lane.connection.close_reason().is_some() {
            *guard = Ok(None);
            return retired;
        }
        let result = run(lane);
        if lane.connection.close_reason().is_some() {
            *guard = Ok(None);
            return retired;
        }
        if result.is_err() {
            // `ready` is a predicate. Preserve a wire failure for `update`.
            *guard = Err(TextError);
        }
        result
    }
}

/// A read-only check of the installed offer at the paste effect edge.
/// The native owner must still compare the actual clipboard counter.
#[derive(Clone)]
pub struct PasteCheck(Weak<Shared>);

impl PasteCheck {
    pub fn installed(&self, stamp: PasteStamp) -> Option<u64> {
        self.0
            .upgrade()?
            .turn(Ok(None), |lane| {
                if !lane.directions.receive || !lane.synchronized()? {
                    return Ok(None);
                }
                Ok(lane
                    .installed
                    .and_then(|(written, counter)| (written == stamp).then_some(counter)))
            })
            .ok()
            .flatten()
    }
}

/// Poll from the local clipboard owner, including while paused. No runtime,
/// background task, input lease or native clipboard handle is required here.
pub struct ClipboardLink(TextOwner);

impl ClipboardLink {
    /// Advance the handshake, episode exchange and bounded read/write cursors.
    /// `None` suspends; every change in the caller's token demands a new peer
    /// echo. Even a complete remote pause/resume between ticks returns None
    /// at least once before surfacing another ready interval.
    pub fn update(
        &mut self,
        active: Option<u64>,
    ) -> Result<Option<(SessionInfo, Directions)>, TextError> {
        self.0.shared.turn(Ok(None), |lane| lane.update(active))
    }

    /// Recheck local admission, generation, observed closure and the current
    /// peer lease at the native effect edge, without promoting a new episode.
    pub fn ready(&self) -> bool {
        self.0
            .shared
            .turn(Ok(false), Lane::refresh)
            .unwrap_or(false)
    }

    /// Announce that the owner took a fresh counter-only baseline. Queue it
    /// before any application record; a racing pause abandons both.
    pub fn mark_baseline(&mut self) -> Result<(), TextError> {
        self.0.shared.turn(Ok(()), |lane| {
            if !lane.refresh()? || lane.local_baseline {
                return Ok(());
            }
            let scope = lane.local_scope();
            let wire = lane.wire.as_mut().ok_or(TextError)?;
            wire.queue(scope, Message::Baseline)?;
            wire.flush()?;
            lane.local_baseline = true;
            Ok(())
        })
    }

    /// Only this stronger state permits exchanging application records.
    pub fn synchronized(&self) -> bool {
        self.0
            .shared
            .turn(Ok(false), Lane::synchronized)
            .unwrap_or(false)
    }

    /// Bind the current offer ID to this sender's exact pair of episodes.
    pub fn stamp(&self, id: u64) -> Option<PasteStamp> {
        self.0
            .shared
            .turn(Ok(None), |lane| {
                if id == 0 || !lane.directions.send || !lane.synchronized()? {
                    return Ok(None);
                }
                let scope = lane.local_scope();
                Ok(Some(PasteStamp {
                    source: scope.source,
                    target: scope.target,
                    id,
                }))
            })
            .ok()
            .flatten()
    }

    /// Record the counter returned by a successful native write, before
    /// acknowledging that exact delivered offer. Never carry it across a
    /// revocation, including one observed while the native call was running.
    pub fn installed(&mut self, id: u64, counter: u64) {
        let _ = self.0.shared.turn(Ok(()), |lane| {
            if lane.delivered == Some(id)
                && lane.synchronized()?
                && let Some(scope) = lane.inbound()
            {
                lane.delivered = None;
                lane.installed = Some((
                    PasteStamp {
                        source: scope.source,
                        target: scope.target,
                        id,
                    },
                    counter,
                ));
            }
            Ok(())
        });
    }

    pub(crate) fn send_image(&mut self, frame: ImageFrame) -> Result<(), TextError> {
        self.0.shared.turn(Ok(()), |lane| {
            if !lane.synchronized()? {
                return Ok(());
            }
            if !frame.allowed_out(lane.directions) {
                return Err(TextError);
            }
            let scope = lane.local_scope();
            let wire = lane.wire.as_mut().ok_or(TextError)?;
            if let ImageFrame::Request(id) = frame {
                wire.expect_image(id);
            }
            wire.queue(scope, Message::Image(frame))?;
            wire.flush()?;
            Ok(())
        })
    }

    pub(crate) fn cancel_image_send(&self) {
        let _ = self.0.shared.turn(Ok(()), |lane| {
            if let Some(wire) = &mut lane.wire {
                wire.cancel_image_send();
            }
            Ok(())
        });
    }

    pub(crate) fn cancel_image_receive(&self) {
        let _ = self.0.shared.turn(Ok(()), |lane| {
            if let Some(wire) = &mut lane.wire {
                wire.cancel_image_receive();
            }
            Ok(())
        });
    }

    pub(crate) fn next_image(&mut self) -> Result<Option<ImageFrame>, TextError> {
        self.0.shared.turn(Ok(None), |lane| {
            if !lane.synchronized()? {
                return Ok(None);
            }
            Ok(lane.images.pop_front())
        })
    }

    pub(crate) fn can_install_image(&self, id: u64) -> bool {
        self.0
            .shared
            .turn(Ok(false), |lane| {
                Ok(lane.synchronized()?
                    && !lane.images.iter().any(|frame| {
                        matches!(frame, ImageFrame::Offer(next) if *next > id)
                            || matches!(frame, ImageFrame::Withdraw(old) if *old == id)
                    }))
            })
            .unwrap_or(false)
    }

    pub fn paste_check(&self) -> PasteCheck {
        PasteCheck(Arc::downgrade(&self.0.shared))
    }

    /// Queue one record and attempt nonblocking progress immediately. As with
    /// queued records, a racing revocation discards it. This is not a receipt.
    pub fn send(&mut self, frame: TextFrame) -> Result<(), TextError> {
        self.0.shared.turn(Ok(()), |lane| {
            let synchronized = lane.synchronized()?;
            if lane.interrupt || (lane.visible && !lane.ready()) {
                return Ok(());
            }
            let permitted = match &frame {
                TextFrame::Offer { .. } => lane.directions.send,
                TextFrame::Request { .. } | TextFrame::Ack { accepted: true, .. } => {
                    lane.directions.receive
                }
                TextFrame::Ack {
                    accepted: false, ..
                } => true,
            };
            if !synchronized || !permitted {
                return Err(TextError);
            }
            let scope = lane.local_scope();
            let wire = lane.wire.as_mut().ok_or(TextError)?;
            wire.queue(scope, Message::Frame(frame))?;
            wire.flush()?;
            Ok(())
        })
    }

    /// Snapshot the FIFO boundary before a native sample. Effect-edge checks
    /// may drain more records, but only revocations take effect mid-batch.
    pub(crate) fn pending(&self) -> Result<Option<usize>, TextError> {
        self.0.shared.turn(Ok(None), |lane| {
            Ok(lane.synchronized()?.then_some(lane.received.len()))
        })
    }

    /// Consume a record from the latest `update`, never from a prior episode.
    pub fn receive(&mut self) -> Result<Option<TextFrame>, TextError> {
        self.0.shared.turn(Ok(None), |lane| {
            if lane.ready() && lane.baselined() {
                let frame = lane.received.pop_front();
                lane.delivered = match &frame {
                    Some(TextFrame::Offer { id, .. }) => Some(*id),
                    _ => None,
                };
                Ok(frame)
            } else {
                Ok(None)
            }
        })
    }
}

struct Lane {
    connection: Connection,
    wire: Option<Wire>,
    bidi: Option<ClipboardBidi>,
    route: Route,
    role: Role,
    info: SessionInfo,
    directions: Directions,
    startup: Instant,
    paired: bool,
    fenced: bool,
    active: Option<u64>,
    epoch: u64,
    sent_epoch: u64,
    rekey: bool,
    peer: Option<(Scope, bool)>,
    next_state: Option<Instant>,
    peer_until: Option<Instant>,
    announced: bool,
    visible: bool,
    interrupt: bool,
    local_baseline: bool,
    peer_baseline: bool,
    delivered: Option<u64>,
    installed: Option<(PasteStamp, u64)>,
    received: VecDeque<TextFrame>,
    images: VecDeque<ImageFrame>,
}

impl Lane {
    // The mask is always relative to the client: bit 0 to host, bit 1 to client.
    fn mask(&self) -> u64 {
        let Directions { send, receive } = self.directions;
        let (to_host, to_client) = match self.role {
            Role::Host => (receive, send),
            Role::Client => (send, receive),
        };
        u64::from(to_host) | (u64::from(to_client) << 1)
    }

    fn hello(&mut self) -> Result<(), TextError> {
        let mask = self.mask();
        self.wire.as_mut().unwrap().queue(
            Scope {
                generation: self.info.generation,
                source: 0,
                target: 0,
            },
            Message::Hello(mask),
        )
    }

    fn open(&mut self) -> Result<bool, TextError> {
        let mut cx = Context::from_waker(Waker::noop());
        let streams = if let Some(bidi) = &self.bidi {
            bidi.take(&self.connection, self.role, self.route, &mut cx)?
        } else {
            match match self.role {
                Role::Client => pin!(self.connection.open_bi()).poll(&mut cx),
                Role::Host => pin!(self.connection.accept_bi()).poll(&mut cx),
            } {
                Poll::Ready(streams) => Some(streams.map_err(|_| TextError)?),
                Poll::Pending => None,
            }
        };
        let Some(streams) = streams else {
            return Ok(false);
        };
        self.wire = Some(Wire::new(streams, self.info.session, self.route)?);
        if self.role == Role::Client {
            self.hello()?;
        }
        Ok(true)
    }

    fn revoke(&mut self) {
        self.interrupt |= self.visible;
        self.visible = false;
        self.announced = false;
        self.next_state = None;
        self.peer_until = None;
        self.local_baseline = false;
        self.peer_baseline = false;
        self.delivered = None;
        self.installed = None;
        self.received.clear();
        self.images.clear();
        if let Some(wire) = &mut self.wire {
            wire.revoke();
        }
    }

    fn local_scope(&self) -> Scope {
        Scope {
            generation: self.info.generation,
            source: self.epoch,
            target: self.peer.map_or(0, |(scope, _)| scope.source),
        }
    }

    fn inbound(&self) -> Option<Scope> {
        let (scope, active) = self.peer?;
        (self.announced
            && self.active.is_some()
            && active
            && scope.generation == self.info.generation
            && scope.target == self.epoch
            && self.peer_until.is_some_and(|end| Instant::now() < end))
        .then_some(scope)
    }

    fn ready(&self) -> bool {
        self.visible && self.inbound().is_some()
    }

    fn refresh(&mut self) -> Result<bool, TextError> {
        if !self.ready() {
            return Ok(false);
        }
        // Opening a native clipboard can yield to another process. A queued
        // pause, reset or expiry must win even between ticks.
        self.drain()?;
        Ok(self.ready())
    }

    fn baselined(&self) -> bool {
        self.local_baseline && self.peer_baseline
    }

    fn synchronized(&mut self) -> Result<bool, TextError> {
        Ok(self.refresh()? && self.baselined())
    }

    fn state(&mut self, scope: Scope, active: bool) -> Result<(), TextError> {
        // A preemption while draining buffered state must not extend an
        // already elapsed peer lease. Sample once for both check and renewal.
        let now = Instant::now();
        if self.peer_until.is_some_and(|end| now >= end) {
            self.revoke();
            self.rekey = true;
        }
        if self.rekey {
            return Ok(());
        }
        // An echo cannot precede our actual announcement. In particular a
        // buffered packet cannot predict the next challenge during rekey.
        if scope.target > self.sent_epoch {
            return Err(TextError);
        }
        if let Some((old, enabled)) = self.peer {
            if scope.source < old.source
                || scope.target < old.target
                || scope.generation < old.generation
                || (scope.source == old.source
                    && (scope.generation != old.generation || active != enabled))
            {
                return Err(TextError);
            }
            if old.source != scope.source {
                self.revoke();
            }
        } else {
            self.revoke();
        }
        // A host state may overtake the generation notice on control. Store
        // it for the echo, but only local control can advance self.info.
        self.peer = Some((scope, active));
        if scope.target == self.epoch && active && self.active.is_some() {
            self.peer_until = Some(now + IO_LIMIT);
        }
        Ok(())
    }

    fn drain(&mut self) -> Result<(), TextError> {
        // Consume an available pause behind older data before exposing any of
        // that data. Unbounded bursts are terminal only for this optional lane.
        for _ in 0..2 * QUEUE_LIMIT {
            let inbound = self.inbound();
            let consent = self.paired.then_some(self.directions);
            let baselined = self.baselined();
            let Some((scope, message)) = self
                .wire
                .as_mut()
                .unwrap()
                .read(consent, inbound, baselined)?
            else {
                return Ok(());
            };
            match message {
                Message::Hello(mask) => {
                    let selected = mask & self.mask();
                    if selected == 0 || (self.role == Role::Client && selected != mask) {
                        return Err(TextError);
                    }
                    let to_host = selected & 1 != 0;
                    let to_client = selected & 2 != 0;
                    self.directions = match self.role {
                        Role::Client => Directions {
                            send: to_host,
                            receive: to_client,
                        },
                        Role::Host => Directions {
                            send: to_client,
                            receive: to_host,
                        },
                    };
                    if self.role == Role::Host {
                        self.hello()?;
                    }
                    self.paired = true;
                }
                Message::State(active) => self.state(scope, active)?,
                Message::Baseline => self.peer_baseline = true,
                Message::Frame(frame) => {
                    if self.received.len() >= QUEUE_LIMIT {
                        return Err(TextError);
                    }
                    self.received.push_back(frame);
                }
                Message::Image(frame) => {
                    if self.images.len() >= QUEUE_LIMIT {
                        return Err(TextError);
                    }
                    self.images.push_back(frame);
                }
                Message::Aborted => {}
            }
        }
        Err(TextError)
    }

    fn update(
        &mut self,
        active: Option<u64>,
    ) -> Result<Option<(SessionInfo, Directions)>, TextError> {
        let now = Instant::now();
        if self.peer.is_none() && now >= self.startup {
            return Err(TextError);
        }
        if self.fenced || (self.wire.is_none() && !self.open()?) {
            return Ok(None);
        }
        // Expiry forces a new challenge *before* polling buffered records.
        // A stale heartbeat or a reused native token cannot revive an episode.
        if self.rekey || active != self.active || self.peer_until.is_some_and(|end| now >= end) {
            self.revoke();
            self.rekey = false;
            self.active = active;
            self.epoch = self.epoch.checked_add(1).ok_or(TextError)?;
        }
        self.drain()?;
        if self.rekey {
            return Ok(None);
        }
        let scope = self.local_scope();
        let wire = self.wire.as_mut().unwrap();
        if self.paired && self.next_state.is_none_or(|next| now >= next) {
            wire.queue(scope, Message::State(active.is_some()))?;
            self.next_state = Some(now + REFRESH);
        }
        if wire.flush()? && self.paired {
            self.announced = true;
            self.sent_epoch = self.epoch;
        }
        self.visible = !self.interrupt && self.inbound().is_some();
        self.interrupt = false;
        Ok(self.visible.then_some((self.info, self.directions)))
    }
}
