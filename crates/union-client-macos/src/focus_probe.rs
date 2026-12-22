//! One owned local focus episode; no input payloads.
use std::{
    cell::Cell,
    future::{Future, poll_fn},
    pin::pin,
    task::Poll,
    time::Duration,
};

use tokio::time::{Instant, sleep, sleep_until, timeout_at};
use union_client_macos::native::{FocusIndicator, FocusWindow};
use union_core::{
    focus::{
        CleanupHandoff, FocusMode, FocusPolicy, Gesture, LeaveHandoff, LiveSession, LocalFocus,
        LocalFocusEpisode,
    },
    lease::LEASE_TIMEOUT_MS,
    session::{ClientUpdate, SessionInfo},
    wire::CAP_INPUT,
};
use union_net::{ClientConnection, FocusLeaveOutcome, HostObservation, HostStatus, SessionFailure};

use crate::{
    loopback::{connect_focus_pair, focus_pair},
    window_probe::{runtime, settled, stringify},
};

const TICK: Duration = Duration::from_millis(8);
const MAX_SAMPLE_GAP: Duration = Duration::from_millis(200);
const WRITE_LIMIT: Duration = Duration::from_millis(400);
const RENEW_INTERVAL: Duration = Duration::from_millis(175);
// Host timestamps floor to milliseconds. This is a conservative lower bound
// based on the send start of a matching, actually observed host grant/renewal.
const LEASE_FLOOR: Duration = Duration::from_millis(LEASE_TIMEOUT_MS - 1);

// The native observation latch never rearms in this single-episode probe.
const EPISODE: LocalFocusEpisode = LocalFocusEpisode(1);

#[derive(Clone, Copy, Default)]
struct Observation {
    epoch: u64,
    gesture: bool,
    inside: bool,
    owned: bool,
    exited: bool,
    lost: bool,
    drag: bool,
    closed: bool,
}

impl Observation {
    fn from_native((raw, epoch): (u32, u64)) -> Self {
        Self {
            epoch,
            gesture: raw & 1 != 0,
            inside: raw & 2 != 0,
            owned: raw & 4 != 0,
            exited: raw & 8 != 0,
            lost: raw & 16 != 0 || raw & !127 != 0,
            drag: raw & 32 != 0,
            closed: raw & 64 != 0,
        }
    }

    fn local(self) -> LocalFocus {
        LocalFocus {
            inside_video: self.inside,
            owned_episode: (self.owned && !self.lost && !self.closed).then_some(EPISODE),
            native_drag: self.drag,
        }
    }
}

struct Intent {
    policy: FocusPolicy,
    gesture: Gesture,
    owner: SessionInfo,
    handoff: Option<LeaveHandoff>,
}

impl Intent {
    fn new(mode: FocusMode, owner: SessionInfo) -> Self {
        Self {
            policy: FocusPolicy::new(mode, false),
            gesture: match mode {
                FocusMode::Click => Gesture::Click,
                FocusMode::Hover => Gesture::HoverEnter,
            },
            owner,
            handoff: None,
        }
    }

    fn observe(&mut self, n: Observation) {
        if n.drag {
            let next = self.policy.native_drag_started();
            self.handoff = self.handoff.take().or(next);
        }
        if n.closed || n.lost || n.drag || (n.gesture && !n.owned) {
            self.veto();
        } else if n.exited {
            let next = self.policy.leave();
            self.handoff = self.handoff.take().or(next);
        }
    }

    fn veto(&mut self) {
        let next = self.policy.close();
        self.handoff = self.handoff.take().or(next);
    }

    fn enter(&mut self, n: Observation, live: Option<LiveSession>) -> bool {
        self.observe(n);
        n.gesture
            && !n.exited
            && live.is_some_and(|s| s.info == self.owner)
            && self.policy.gesture(self.gesture, live, n.local())
    }

    fn ready(&self, n: Observation, live: Option<LiveSession>) -> bool {
        !n.exited && self.policy.route_ready(live, n.local())
    }

    fn settle(
        &mut self,
        outcome: FocusLeaveOutcome,
        current: Option<SessionInfo>,
        n: Observation,
    ) -> Result<bool, &'static str> {
        self.observe(n);
        if outcome != FocusLeaveOutcome::Ordered || current != Some(self.owner) {
            self.veto();
            return Err("focus cleanup was not ordered on the current owner");
        }
        let Some(handoff) = self.handoff.take() else {
            return Err("focus handoff missing");
        };
        // Only record the policy decision in its callback. No native app
        // identity or deferred restore token escapes; the caller immediately
        // attempts its own, independently fenced native effect outside it.
        let mut eligible = false;
        self.policy.complete_leave(
            handoff,
            CleanupHandoff::Ordered,
            |_| (n.local(), (n.exited && !n.inside).then_some(())),
            |()| eligible = true,
        );
        Ok(eligible)
    }

    fn retired(&mut self) {
        self.veto();
        if let Some(handoff) = self.handoff.take() {
            self.policy.complete_leave(
                handoff,
                CleanupHandoff::Retired,
                |_| (Observation::default().local(), None),
                |()| {},
            );
        }
    }
}

struct Ui<'a> {
    window: &'a FocusWindow,
    intent: &'a mut Intent,
    last_sample: Instant,
}

impl Ui<'_> {
    fn pump(&mut self) -> Result<Observation, String> {
        let native = self.window.pump()?;
        let now = Instant::now();
        let mut n = Observation::from_native(native);
        n.lost |= now.duration_since(self.last_sample) >= MAX_SAMPLE_GAP;
        self.last_sample = now;
        let was_leaving = self.intent.handoff.is_some();
        self.intent.observe(n);
        if !was_leaving && self.intent.handoff.is_some() {
            self.window.show(FocusIndicator::Releasing)?;
        }
        Ok(n)
    }

    async fn write<T>(
        &mut self,
        work: impl Future<Output = Result<T, SessionFailure>>,
    ) -> Result<T, String> {
        drive_write(work, || self.pump().map(drop)).await
    }
}

// A pending write never monopolizes the main thread. Pin once, keep
// observing vetoes, and never retry if an error/deadline drops it.
async fn drive_write<T>(
    work: impl Future<Output = Result<T, SessionFailure>>,
    mut observe: impl FnMut() -> Result<(), String>,
) -> Result<T, String> {
    let mut work = pin!(work);
    let mut limit = pin!(sleep(WRITE_LIMIT));
    loop {
        tokio::select! {
            biased;
            () = &mut limit => return Err("focus control write deadline; retiring owner".into()),
            () = sleep(TICK) => { observe()?; }
            result = &mut work => {
                // Process vetoes even if the write beat the periodic tick.
                observe()?;
                return result.map_err(stringify);
            }
        }
    }
}

struct Peer<'a> {
    status: HostObservation,
    ended: &'a Cell<bool>,
}

impl Peer<'_> {
    fn verify(
        &mut self,
        client: &ClientConnection,
        owner: SessionInfo,
    ) -> Result<HostStatus, String> {
        let status = self.status.snapshot();
        if self.ended.get()
            || client.live_info() != Some(owner)
            || status.info != owner
            || status.last_ignored.is_some()
        {
            return Err("focus owner unavailable, changed, or rejected its control".into());
        }
        Ok(status)
    }
}

fn live(client: &ClientConnection) -> Option<LiveSession> {
    Some(LiveSession {
        info: client.live_info()?,
        acknowledged_lease: client.lease_id().is_some(),
    })
}

async fn poll_control(client: &mut ClientConnection) -> Result<(), String> {
    // Sample one update; a pending frame stays in the same connection cursor.
    match poll_fn(|cx| Poll::Ready(client.poll_receive(cx))).await {
        Poll::Pending | Poll::Ready(Ok(ClientUpdate::Acquired | ClientUpdate::Ignored)) => Ok(()),
        Poll::Ready(Ok(_)) => Err("unanticipated focus control generation or mode change".into()),
        Poll::Ready(Err(error)) => Err(stringify(error)),
    }
}

struct LeaseProof {
    id: u64,
    floor_start: Instant,
    renew: Option<(u64, Instant)>,
}

impl LeaseProof {
    fn observe_renewal(&mut self, status: HostStatus) {
        if let Some((count, start)) = self.renew
            && status.heartbeats == count
            && status.lease_id == Some(self.id)
        {
            self.floor_start = start;
            self.renew = None;
        }
    }
    fn before_expiry(&self) -> bool {
        Instant::now() < self.floor_start + LEASE_FLOOR
    }
}

async fn exercise(
    ui: &mut Ui<'_>,
    client: &mut ClientConnection,
    mut peer: Peer<'_>,
) -> Result<bool, String> {
    let owner = ui.intent.owner;
    // The host's standard idle read is 15 s. Do not send dummy traffic to
    // extend that bound; allow ten seconds from window creation for a gesture.
    let gesture_limit = Instant::now() + Duration::from_secs(10);
    loop {
        let n = ui.pump()?;
        if n.closed || n.lost || n.drag || Instant::now() >= gesture_limit {
            return Err("no uninterrupted confirmed focus gesture".into());
        }
        let _ = peer.verify(client, owner)?;
        if n.gesture {
            ui.window.show(FocusIndicator::WaitingForAck)?;
            let n = ui.pump()?;
            if ui.intent.enter(n, live(client)) {
                break;
            }
            return Err("gesture lost before acquire".into());
        }
        sleep(TICK).await;
    }

    let acquiring = Instant::now();
    ui.write(client.enter_focus()).await?;
    let mut lease = None::<LeaseProof>;
    let mut ack_veto = None;
    let hold_limit = acquiring + Duration::from_secs(10);
    loop {
        let n = ui.pump()?;
        if ui.intent.handoff.is_some() {
            break;
        }
        // Never process an acknowledgement ahead of a native veto.
        poll_control(client).await?;
        let status = peer.verify(client, owner)?;
        let now = Instant::now();
        if now >= hold_limit || (lease.is_none() && now >= acquiring + LEASE_FLOOR) {
            ui.intent.veto();
            ui.window.show(FocusIndicator::Releasing)?;
            break;
        }
        if let Some(active) = &mut lease {
            active.observe_renewal(status);
            if status.lease_id != Some(active.id)
                || !active.before_expiry()
                || !ui.intent.ready(n, live(client))
            {
                return Err("acknowledged lease no longer verified".into());
            }
            if active.renew.is_none() && now.duration_since(active.floor_start) >= RENEW_INTERVAL {
                let count = status
                    .heartbeats
                    .checked_add(1)
                    .ok_or("focus renewal count exhausted")?;
                ui.write(client.heartbeat()).await?;
                active.renew = Some((count, now));
            }
        } else if let Some(id) = client.lease_id()
            && status.lease_id == Some(id)
            && ui.intent.ready(n, live(client))
        {
            let deadline = hold_limit
                .min(acquiring + LEASE_FLOOR)
                .min(ui.last_sample + MAX_SAMPLE_GAP);
            if let Some(reason) = ui.window.confirm_ack(n.epoch, deadline.into_std())? {
                // A matched grant is not successful probe evidence unless the
                // native owner admitted publication. Shut the intent and order
                // its cleanup; never renew or reuse this ACK.
                ack_veto = Some(reason);
                ui.intent.veto();
                ui.window.show(FocusIndicator::Releasing)?;
                break;
            }
            lease = Some(LeaseProof {
                id,
                floor_start: acquiring,
                renew: None,
            });
        }
        sleep(TICK).await;
    }

    // If enter was interrupted, this still orders its cancellation. Do not
    // receive a late ACK between closing local intent and dispatching cleanup.
    let _ = peer.verify(client, owner)?;
    let outcome = ui.write(client.leave_focus_with_outcome()).await?;
    if outcome != FocusLeaveOutcome::Ordered {
        ui.intent.veto();
        return Err("focus cleanup had no ordered write; retiring owner".into());
    }
    let Some(mut lease) = lease else {
        ui.intent.veto();
        if let Some(reason) = ack_veto {
            return Err(format!(
                "focus ACK publication vetoed by the native owner: {reason}; cleanup written locally"
            ));
        }
        return Err("focus cleanup written locally; no acknowledged lease was observed".into());
    };
    // Watch state is not a Release ACK. Require the exact held lease to be
    // gone at the still-running host, before it could have expired. Await no
    // restoration token; sample and invoke the native request inline.
    let deadline = Instant::now() + WRITE_LIMIT;
    loop {
        let n = ui.pump()?;
        poll_control(client).await?;
        let status = peer.verify(client, owner)?;
        lease.observe_renewal(status);
        if Instant::now() >= deadline || !lease.before_expiry() {
            return Err(
                "focus cleanup written locally; host release not verified before expiry".into(),
            );
        }
        match status.lease_id {
            None => {
                let eligible = ui.intent.settle(outcome, client.live_info(), n)?;
                let request = if eligible {
                    let dispatch_deadline = deadline
                        .min(lease.floor_start + LEASE_FLOOR)
                        .min(ui.last_sample + MAX_SAMPLE_GAP);
                    ui.window
                        .request_previous_app(n.epoch, dispatch_deadline.into_std())
                } else {
                    Ok(false)
                };
                ui.window.show(FocusIndicator::Released)?;
                return request;
            }
            Some(id) if id == lease.id => sleep(TICK).await,
            Some(_) => return Err("host lease changed during focus cleanup".into()),
        }
    }
}

// Only bounded existing B2 endpoint shutdowns use this helper. Keep servicing
// the app, but let shutdown finish even if the already-vetoed UI reports error.
async fn drain(
    window: Option<&FocusWindow>,
    work: impl Future<Output = Result<(), SessionFailure>>,
) -> (Result<(), String>, Result<(), String>) {
    let mut work = pin!(work);
    let mut native = Ok(());
    loop {
        tokio::select! {
            result = &mut work => return (result.map_err(stringify), native),
            () = sleep(TICK), if native.is_ok() && window.is_some() => {
                native = window.map_or(Ok(()), |window| window.pump().map(|_| ()));
            }
        }
    }
}

pub(crate) fn run(hover: bool) -> Result<(), String> {
    runtime()?.block_on(async {
        let hard = Instant::now() + Duration::from_secs(40);
        let (listener, identity, pin) = focus_pair()?;
        let mut window = None;
        let work = async {
            let (host, mut client) = connect_focus_pair(&listener, &identity, &pin).await?;
            let ended = Cell::new(false);
            let peer = Peer { status: host.control().status(), ended: &ended };
            let (host_result, client_result) = tokio::join!(biased; async {
                let result = timeout_at(hard - Duration::from_secs(5), host.run()).await;
                ended.set(true);
                result.map_err(|_| "focus host join deadline".to_owned())?.map_err(stringify)
            }, async {
                let mode = if hover { FocusMode::Hover } else { FocusMode::Click };
                let owner = client.info();
                let mut intent = Intent::new(mode, owner);
                let result = if owner.capabilities != CAP_INPUT {
                    Err("focus probe negotiated unexpected capabilities".into())
                } else {
                    match FocusWindow::new(hover) {
                        Ok(created) => {
                            let mut ui = Ui { window: window.insert(created), intent: &mut intent, last_sample: Instant::now() };
                            exercise(&mut ui, &mut client, peer).await
                        }
                        Err(error) => Err(error),
                    }
                };
                intent.veto();
                let mut result = result;
                if let Some(window) = &window {
                    result = settled(result, window.disarm());
                    if result.is_err() { result = settled(result, window.show(FocusIndicator::Stopped)); }
                }
                let (endpoint, native) = drain(window.as_ref(), client.shutdown()).await;
                if endpoint.is_ok() { intent.retired(); }
                settled(settled(result, endpoint), native)
            });
            settled(client_result, host_result)
        }.await;
        let (endpoint, native) = drain(window.as_ref(), listener.shutdown()).await;
        let mut work = settled(settled(work, endpoint), native);
        if let Some(window) = window {
            if work.is_ok() {
                let grace = (Instant::now() + Duration::from_secs(4)).min(hard);
                while Instant::now() < grace {
                    match window.pump().map(Observation::from_native) {
                        Ok(n) if n.closed => break,
                        Ok(_) => sleep_until((Instant::now() + TICK).min(grace)).await,
                        Err(error) => { work = Err(error); break; }
                    }
                }
            }
            work = settled(work, window.dispose());
        }
        let requested = work?;
        println!("Focus probe: matching client ACK and host grant observed; cleanup written in order; host lease cleared before expiry; previous-app activation request accepted={requested} (activation not verified); host joined and endpoints idle.");
        Ok(())
    })
}

#[cfg(test)]
#[path = "focus_probe_tests.rs"]
mod tests;
