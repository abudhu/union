use super::*;
use std::future::poll_fn;
use tokio::time::sleep_until;
use union_core::{
    focus::{FocusMode, FocusPolicy, Gesture, LiveSession},
    session::{ClientInputScope, ClientUpdate},
};
use union_net::InputReceipt;

/// Sole control-stream owner. Poll on the producer's local executor.
#[must_use = "run the driver alongside the input producer"]
pub struct Driver {
    client: ClientConnection,
    owner: Owner,
}

// Close the producer gate on cancellation, even before the driver's first poll.
struct Owner(Rc<Shared>);

impl Drop for Owner {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl Driver {
    pub(super) fn new(client: ClientConnection, shared: Rc<Shared>) -> Self {
        Self {
            client,
            owner: Owner(shared),
        }
    }

    /// Dropping the producer orders any pending cancellation or release before
    /// shutdown. Interrupted frames retire the connection; they are never retried.
    pub async fn run(self) -> Result<(), SessionFailure> {
        self.run_inner(None).await
    }

    /// Drive the owned viewer on this executor. Service gets a synchronous
    /// borrow of the exact control connection between polls, never during
    /// an in-flight write. Returning false orders cleanup before shutdown.
    #[doc(hidden)]
    pub async fn run_viewer(
        self,
        mut turn: impl FnMut(&ClientConnection) -> bool,
    ) -> Result<(), SessionFailure> {
        self.run_inner(Some(Viewer {
            next: Instant::now(),
            turn: &mut turn,
        }))
        .await
    }

    async fn run_inner(self, mut viewer: Option<Viewer<'_>>) -> Result<(), SessionFailure> {
        let Self { mut client, owner } = self;
        let result = drive(&mut client, &owner.0, &mut viewer).await;
        drop(owner);
        match result {
            Ok(()) => client.shutdown().await,
            Err(error) => {
                let _ = client.abort().await;
                Err(error)
            }
        }
    }
}

fn live(client: &ClientConnection) -> Option<LiveSession> {
    Some(LiveSession {
        info: client.live_info()?,
        acknowledged_lease: client.lease_id().is_some(),
    })
}

struct Viewer<'a> {
    next: Instant,
    turn: &'a mut dyn FnMut(&ClientConnection) -> bool,
}

async fn turn_due(viewer: &Option<Viewer<'_>>) {
    match viewer {
        Some(viewer) => sleep_until(viewer.next).await,
        None => std::future::pending().await,
    }
}

fn service(viewer: &mut Option<Viewer<'_>>, client: &ClientConnection, shared: &Shared) {
    let viewer = viewer.as_mut().expect("scheduled viewer");
    if !(viewer.turn)(client) {
        shared.close();
    }
    viewer.next = Instant::now() + Duration::from_millis(4);
}

async fn drive(
    client: &mut ClientConnection,
    shared: &Shared,
    viewer: &mut Option<Viewer<'_>>,
) -> Result<(), SessionFailure> {
    let mut session = Session::default();
    loop {
        if shared.route.borrow().closed {
            return session.leave(client, shared, &|| true).await;
        }
        let wake = session.wake(shared);
        // Poll control first, including when reentry arrived during cleanup.
        tokio::select! {
            biased;
            update = poll_fn(|cx| client.poll_receive(cx)) => {
                let update = update?;
                if matches!(update, ClientUpdate::ViewFinished(_)) {
                    return Err(SessionFailure::LocalInputVeto);
                }
                session.observe(client, shared, update, false)?;
                continue;
            }
            () = turn_due(viewer) => {
                service(viewer, client, shared);
                continue;
            }
            () = shared.changed.notified() => {}
            () = async {
                match wake {
                    Some(at) if at > Instant::now() => sleep_until(at).await,
                    Some(_) => (),
                    None => std::future::pending().await,
                }
            } => {}
        }
        session
            .step(client, shared, viewer.is_some(), None, &|| true)
            .await?;
    }
}

// A release can block even though ordinary viewer writes must complete on
// their first poll. Fence both paths, including a wake after partial progress.
async fn connected_write<T>(
    connected: &impl Fn() -> bool,
    work: impl Future<Output = Result<T, SessionFailure>>,
) -> Result<T, SessionFailure> {
    use std::task::Poll;
    let mut work = std::pin::pin!(work);
    poll_fn(|cx| {
        if !connected() {
            return Poll::Ready(Err(SessionFailure::LocalInputVeto));
        }
        match work.as_mut().poll(cx) {
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            _ if !connected() => Poll::Ready(Err(SessionFailure::LocalInputVeto)),
            result => result,
        }
    })
    .await
}

// Notify also wakes a suspended frame when the producer loses focus. Once a
// write is pending, abandoning its cursor is terminal, not a clean leave.
async fn write(
    shared: &Shared,
    episode: LocalFocusEpisode,
    cutoff: Instant,
    viewer: bool,
    work: impl Future<Output = Result<(), SessionFailure>>,
) -> Result<(), SessionFailure> {
    let mut work = std::pin::pin!(work);
    let mut timer = std::pin::pin!(sleep_until(cutoff));
    loop {
        tokio::select! {
            biased;
            () = &mut timer => return Err(SessionFailure::LocalInputVeto),
            () = shared.changed.notified() => continue,
            result = poll_fn(|cx| {
                if shared.route.borrow().episode() != Some(episode) || Instant::now() >= cutoff {
                    return std::task::Poll::Ready(Err(SessionFailure::LocalInputVeto));
                }
                // The native source runs between polls of the control owner.
                // A suspended write would exclude the next native veto. Retire
                // this frame and connection instead of ever resuming it stale.
                match work.as_mut().poll(cx) {
                    std::task::Poll::Pending if viewer =>
                        std::task::Poll::Ready(Err(SessionFailure::LocalInputVeto)),
                    other => other,
                }
            }) => return result,
        }
    }
}

struct Engagement {
    episode: LocalFocusEpisode,
    policy: FocusPolicy,
    sent: Instant,
    // This scope covers only this ACK's queue. No event survives its
    // removal, and no subsequent write can sample a replacement scope.
    scope: Option<ClientInputScope>,
}

impl Engagement {
    fn cutoff(&self, route: &Route) -> Instant {
        route
            .grant
            .as_ref()
            .map_or(self.sent + FLOOR, Watchdog::cutoff)
    }
}

/// The same state machine runs under the local lab's async driver or the
/// live video's one control cursor. It never starts its own receive task.
#[derive(Default)]
pub(crate) struct Session {
    active: Option<Engagement>,
    pub(crate) desktop_pause: Option<(Instant, u64)>,
    pub(crate) desktop_pauses: u32,
    pub(crate) return_requests: u32,
    pub(crate) return_grants: u32,
    pub(crate) return_written: u64,
    pub(crate) acquire_timeouts: u32,
    pub(crate) host_releases: u32,
    pub(crate) picture_refusals: u32,
    pub(crate) hover_resume_requests: u32,
    pub(crate) restart_hover_resumes: u32,
    pub(crate) hover_resume_grants: u32,
    pub(crate) acquired: u64,
    pub(crate) written: u64,
}

impl Session {
    fn wake(&self, shared: &Shared) -> Option<Instant> {
        let route = shared.route.borrow();
        let Some(active) = &self.active else {
            return route.requested.map(|_| Instant::now());
        };
        if route.episode() != Some(active.episode) || !route.queue.pending.is_empty() {
            return Some(Instant::now());
        }
        Some(
            route
                .grant
                .as_ref()
                .map_or(active.sent + FLOOR, Watchdog::wake),
        )
    }

    fn observe(
        &mut self,
        client: &ClientConnection,
        shared: &Shared,
        update: ClientUpdate,
        paired_video: bool,
    ) -> Result<(), SessionFailure> {
        let mut route = shared.route.borrow_mut();
        match update {
            ClientUpdate::GenerationChanged | ClientUpdate::ViewFinished(_) => {
                // Verified control has already invalidated the old focus.
                // Never write a cleanup for it on the successor.
                self.active = None;
                route.retire_generation(paired_video && update == ClientUpdate::GenerationChanged);
                route.closed |= matches!(update, ClientUpdate::ViewFinished(_));
            }
            ClientUpdate::Ignored => {}
            ClientUpdate::Acquired => {
                let active = self.active.as_mut().ok_or(SessionFailure::LocalInputVeto)?;
                if route.episode() == Some(active.episode) {
                    let local = route.requested.expect("current hover");
                    let expired = Instant::now() >= active.cutoff(&route);
                    if expired || !active.policy.route_ready(live(client), local) {
                        self.acquire_timeouts += u32::from(expired);
                        route.leave();
                    } else {
                        let lease = client.lease_id().ok_or(SessionFailure::Closed)?;
                        active.scope = Some(client.input_scope().ok_or(SessionFailure::Closed)?);
                        route.grant = Some(Watchdog {
                            lease,
                            confirmed: active.sent,
                            outstanding: None,
                        });
                        self.hover_resume_grants += u32::from(route.renewal.take().is_some());
                        self.acquired += 1;
                        self.return_grants += u32::from(self.desktop_pauses != 0);
                    }
                }
            }
            ClientUpdate::InputReceipt(InputReceipt::Renewed(lease)) => {
                if let Some(grant) = &mut route.grant {
                    grant.renewed(lease, Instant::now());
                }
            }
            ClientUpdate::InputReceipt(
                receipt @ (InputReceipt::DesktopPaused(_, through)
                | InputReceipt::DesktopUnavailable(through)),
            ) => {
                // An unleased notice can cross an Acquire in flight. Keep
                // its owner only to order cancellation on the next flush.
                if matches!(receipt, InputReceipt::DesktopPaused(..)) {
                    self.active = None;
                }
                route.leave();
                route.ordered = None;
                self.desktop_pauses = self.desktop_pauses.saturating_add(1);
                self.return_requests = 0;
                self.return_grants = 0;
                self.return_written = 0;
                self.desktop_pause = Some((Instant::now(), through));
            }
            ClientUpdate::InputReceipt(
                receipt @ (InputReceipt::PictureUnavailable | InputReceipt::Released(_)),
            ) => {
                // The transport retired the matching request or lease. ACKs
                // for locally ordered leaves arrive as Ignored instead.
                if let Some(active) = self.active.take() {
                    let refused = matches!(receipt, InputReceipt::PictureUnavailable);
                    if refused {
                        self.picture_refusals += 1;
                    } else {
                        self.host_releases += 1;
                    }
                    if route.episode() == Some(active.episode) {
                        route.suspend_picture();
                    }
                    if refused && route.quiet == Some(active.episode) {
                        // A gap in this same AppKit turn may already have
                        // disarmed us. Pace even that case to at most 10/s.
                        route.retry_after = Some(Instant::now() + Duration::from_millis(100));
                    }
                }
            }
        }
        Ok(())
    }

    async fn leave(
        &mut self,
        client: &mut ClientConnection,
        shared: &Shared,
        connected: &impl Fn() -> bool,
    ) -> Result<(), SessionFailure> {
        let Some(mut active) = self.active.take() else {
            return Ok(());
        };
        {
            let mut route = shared.route.borrow_mut();
            if route.episode() == Some(active.episode) {
                route.leave();
            }
        }
        if active.policy.close().is_some() {
            let lease = client.lease_id();
            if connected_write(connected, client.leave_focus_with_outcome()).await?
                == union_net::FocusLeaveOutcome::Ordered
                && let Some(lease) = lease
            {
                shared.route.borrow_mut().ordered = Some((active.episode, lease));
            }
        }
        Ok(())
    }

    async fn step(
        &mut self,
        client: &mut ClientConnection,
        shared: &Shared,
        viewer: bool,
        picture_end: Option<Instant>,
        connected: &impl Fn() -> bool,
    ) -> Result<(), SessionFailure> {
        let now = Instant::now();
        let requested = shared.route.borrow().requested;
        let Some(active) = &self.active else {
            let Some(local) = requested else {
                return Ok(());
            };
            let episode = local.owned_episode.expect("owned hover");
            let mut policy = FocusPolicy::new(FocusMode::Hover, false);
            if !policy.gesture(Gesture::HoverEnter, live(client), local) {
                return Err(SessionFailure::LocalInputVeto);
            }
            write(
                shared,
                episode,
                now + FLOOR,
                viewer,
                connected_write(connected, client.enter_focus()),
            )
            .await?;
            self.return_requests += u32::from(self.desktop_pauses != 0);
            if let Some((kind, _)) = shared.route.borrow().renewal {
                self.hover_resume_requests += 1;
                self.restart_hover_resumes += u32::from(kind == Renewal::Restart);
            }
            self.active = Some(Engagement {
                episode,
                policy,
                sent: now,
                scope: None,
            });
            return Ok(());
        };
        let episode = active.episode;
        let cutoff = active.cutoff(&shared.route.borrow());
        let Some(local) = requested.filter(|local| local.owned_episode == Some(episode)) else {
            return self.leave(client, shared, connected).await;
        };
        if now >= cutoff {
            self.acquire_timeouts += u32::from(active.scope.is_none());
            return self.leave(client, shared, connected).await;
        }
        let Some(scope) = active.scope.as_ref() else {
            return Ok(()); // Pending ACK.
        };
        if !active.policy.route_ready(live(client), local) {
            return self.leave(client, shared, connected).await;
        }
        let event = {
            let mut route = shared.route.borrow_mut();
            let grant = route.grant.as_mut().expect("current scope");
            if now >= grant.wake() {
                grant.outstanding = Some(now);
                None
            } else if let Some(event) = route.queue.pending.pop_front() {
                Some(event)
            } else {
                return Ok(());
            }
        };
        if let Some(event) = event {
            let eligible = || {
                let route = shared.route.borrow();
                let now = Instant::now();
                route.episode() == Some(episode)
                    && route.ready(now)
                    && picture_end.is_none_or(|end| now < end)
                    && connected()
            };
            let result = write(
                shared,
                episode,
                cutoff,
                viewer,
                connected_write(connected, client.send_input(scope, event, eligible)),
            )
            .await;
            // A veto after reservation retires the transport. Only an intact
            // owner can order cleanup instead of failing the video session.
            if matches!(result, Err(SessionFailure::LocalInputVeto))
                && client.live_info().is_some()
                && connected()
            {
                // The event was popped, but no frame was reserved. Count it
                // as part of the discarded prefix when judging neutrality.
                if picture_end.is_some_and(|end| Instant::now() >= end)
                    && Queue::motion_only(&event)
                {
                    let mut route = shared.route.borrow_mut();
                    if route.episode() == Some(episode) {
                        route.suspend_picture();
                    }
                }
                return self.leave(client, shared, connected).await;
            }
            result?;
            self.written += 1;
            self.return_written += u64::from(self.desktop_pauses != 0);
        } else {
            write(
                shared,
                episode,
                cutoff,
                viewer,
                connected_write(connected, client.heartbeat()),
            )
            .await?;
        }
        Ok(())
    }

    /// Consume only input updates. Always pass scope changes and the terminal
    /// through to the video scheduler, even with an outstanding Acquire.
    pub(crate) fn poll_video(
        &mut self,
        input: &Input,
        client: &mut ClientConnection,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<ClientUpdate, SessionFailure>> {
        use std::task::{Poll, ready};
        if !input.belongs_to(client) {
            return Poll::Ready(Err(SessionFailure::Closed));
        }
        for _ in 0..events::CAPACITY {
            let update = ready!(client.poll_receive(cx))?;
            self.observe(client, &input.shared, update, true)?;
            if matches!(
                update,
                ClientUpdate::GenerationChanged | ClientUpdate::ViewFinished(_)
            ) {
                return Poll::Ready(Ok(update));
            }
        }
        // Never let a flood defer a native veto or hide a queued retirement.
        Poll::Ready(Err(SessionFailure::LocalInputVeto))
    }

    pub(crate) async fn flush(
        &mut self,
        input: &mut Input,
        client: &mut ClientConnection,
        current: impl Fn() -> Option<Instant>,
        connected: impl Fn() -> bool,
    ) -> Result<(), SessionFailure> {
        if !input.belongs_to(client) {
            return Err(SessionFailure::Closed);
        }
        loop {
            if !connected() {
                return Err(SessionFailure::LocalInputVeto);
            }
            let picture_end = current();
            if input.shared.route.borrow().requested.is_some() && picture_end.is_none() {
                input.pause_picture();
            }
            if self
                .wake(&input.shared)
                .is_none_or(|wake| wake > Instant::now())
            {
                break;
            }
            self.step(client, &input.shared, true, picture_end, &connected)
                .await?;
            // A cleanup may have waited for the wire. Never use an observation
            // predating it to acquire or send on the next episode.
            if self.active.is_none() {
                break;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, task::Poll};

    #[tokio::test]
    async fn launcher_loss_vetoes_the_next_queued_write_and_a_pending_release() {
        let open = Cell::new(true);
        let connected = || open.get();
        let polls = Cell::new(0);
        let mut release = std::pin::pin!(connected_write(
            &connected,
            poll_fn(|_| {
                polls.set(polls.get() + 1);
                Poll::<Result<(), SessionFailure>>::Pending
            })
        ));
        assert!(
            poll_fn(|cx| Poll::Ready(release.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        open.set(false);
        assert!(matches!(release.await, Err(SessionFailure::LocalInputVeto)));
        assert_eq!(polls.get(), 1);
        let queued = async { panic!("wrote queued input after launcher shutdown") };
        assert!(matches!(
            connected_write::<()>(&connected, queued).await,
            Err(SessionFailure::LocalInputVeto)
        ));
    }

    #[tokio::test]
    async fn launcher_loss_during_release_progress_cannot_order_focus_restoration() {
        let open = Cell::new(true);
        let result = connected_write(&|| open.get(), async {
            open.set(false);
            Ok(union_net::FocusLeaveOutcome::Ordered)
        })
        .await;
        assert!(matches!(result, Err(SessionFailure::LocalInputVeto)));
    }

    #[tokio::test]
    async fn native_viewer_never_resumes_a_write_without_a_fresh_observation() {
        let shared = Shared::default();
        let episode = LocalFocusEpisode(1);
        assert!(shared.route.borrow_mut().enter(
            LocalFocus {
                owned_episode: Some(episode),
                inside_video: true,
                native_drag: false,
            },
            None,
        ));
        let polls = Cell::new(0);
        let work = poll_fn(|cx| {
            if polls.replace(polls.get() + 1) == 0 {
                cx.waker().wake_by_ref();
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        });
        assert!(matches!(
            write(&shared, episode, Instant::now() + FLOOR, true, work).await,
            Err(SessionFailure::LocalInputVeto)
        ));
        assert_eq!(polls.get(), 1);
    }

    #[tokio::test]
    async fn reentry_cannot_resume_a_vetoed_pending_write() {
        let shared = Shared::default();
        let episode = LocalFocusEpisode(1);
        let local = LocalFocus {
            owned_episode: Some(episode),
            inside_video: true,
            native_drag: false,
        };
        assert!(shared.route.borrow_mut().enter(local, None));
        let polls = Cell::new(0);
        let work = poll_fn(|_| {
            polls.set(polls.get() + 1);
            Poll::Pending
        });
        let mut suspended =
            std::pin::pin!(write(&shared, episode, Instant::now() + FLOOR, false, work));
        let first = poll_fn(|cx| Poll::Ready(suspended.as_mut().poll(cx))).await;
        assert!(first.is_pending());
        assert_eq!(polls.get(), 1);
        shared.route.borrow_mut().leave();
        assert!(shared.route.borrow_mut().enter(
            LocalFocus {
                owned_episode: Some(LocalFocusEpisode(2)),
                ..local
            },
            None,
        ));
        shared.changed.notify_one();
        let next = poll_fn(|cx| Poll::Ready(suspended.as_mut().poll(cx))).await;
        assert!(matches!(
            next,
            Poll::Ready(Err(SessionFailure::LocalInputVeto))
        ));
        assert_eq!(polls.get(), 1);
    }
}
