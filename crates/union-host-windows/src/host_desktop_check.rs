//! One logical lease on the existing guarded Windows owner. No input or media lanes.
use serde::Serialize;
use std::{io::Write, process::ExitCode};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    not(all(windows, target_arch = "aarch64")),
    allow(dead_code, reason = "unsupported hosts do not run the native check")
)]
enum Reason {
    #[cfg(not(all(windows, target_arch = "aarch64")))]
    UnsupportedPlatform,
    RuntimeFailed,
    IdentityFailed,
    BindFailed,
    AdmissionTimeout,
    AdmissionFailed,
    AdmissionMismatch,
    OwnerEndedEarly,
    OwnerNotNormal,
    OwnerStopped,
    EligibilityRefused,
    EvidenceTimeout,
    ClientControlFailed,
    SessionMismatch,
    GrantMismatch,
    ReleaseNotOrdered,
    ReleaseMismatch,
    NativeCleanupFailed,
    EndpointShutdownFailed,
    ReleaseObligations,
    DesktopEligible,
}

#[derive(Clone, Copy, Serialize)]
struct Record {
    reason: Reason,
    matched_guarded_lease: bool,
    ordered_release_observed_before_expiry: bool,
    native_cleanup_clean: bool,
    client_shutdown: bool,
    listener_shutdown: bool,
    releases_clear: bool,
}

impl Record {
    fn new(reason: Reason) -> Self {
        Self {
            reason,
            matched_guarded_lease: false,
            ordered_release_observed_before_expiry: false,
            native_cleanup_clean: false,
            client_shutdown: false,
            listener_shutdown: false,
            releases_clear: false,
        }
    }

    fn final_reason(self) -> Reason {
        if self.reason != Reason::DesktopEligible {
            return self.reason;
        }
        if !self.matched_guarded_lease {
            Reason::GrantMismatch
        } else if !self.ordered_release_observed_before_expiry {
            Reason::ReleaseMismatch
        } else if !self.native_cleanup_clean {
            Reason::NativeCleanupFailed
        } else if !self.client_shutdown || !self.listener_shutdown {
            Reason::EndpointShutdownFailed
        } else if !self.releases_clear {
            Reason::ReleaseObligations
        } else {
            Reason::DesktopEligible
        }
    }
}

fn write_final(writer: &mut impl Write, mut record: Record) -> ExitCode {
    record.reason = record.final_reason();
    let written = serde_json::to_writer(&mut *writer, &record)
        .map_err(std::io::Error::from)
        .and_then(|()| writer.write_all(b"\n"))
        .and_then(|()| writer.flush());
    #[cfg(not(all(windows, target_arch = "aarch64")))]
    if record.reason == Reason::UnsupportedPlatform {
        return ExitCode::from(2);
    }
    // Actual collection is a separate supervisor readback gate.
    if written.is_ok() && record.reason == Reason::DesktopEligible {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

pub(super) fn run() -> ExitCode {
    #[cfg(all(windows, target_arch = "aarch64"))]
    let record = evidence::native_record();
    #[cfg(not(all(windows, target_arch = "aarch64")))]
    let record = Record::new(Reason::UnsupportedPlatform);
    write_final(&mut std::io::stdout().lock(), record)
}

#[cfg(any(all(windows, target_arch = "aarch64"), test))]
mod evidence {
    use super::*;
    use crate::host_window::{Cleanup, End, Fault};
    use std::{
        future::{Future, poll_fn},
        task::Poll,
    };
    use tokio::{
        sync::oneshot,
        time::{Instant, timeout_at},
    };
    use union_core::session::{ClientUpdate, SessionInfo};
    use union_net::{FocusLeaveOutcome, HostRunOutcome, HostStatus, SessionFailure};

    #[derive(Clone, Copy)]
    struct Sample {
        host: HostStatus,
        client: Option<SessionInfo>,
        client_lease: Option<u64>,
        stopped: bool,
        now: Instant,
    }

    impl Sample {
        fn live(self, info: SessionInfo, cutoff: Instant) -> Result<(), Reason> {
            if self.now >= cutoff {
                Err(Reason::EvidenceTimeout)
            } else if self.stopped {
                Err(Reason::OwnerStopped)
            } else if self.host.info != info
                || self.client != Some(info)
                || self.host.last_ignored.is_some()
                || self.host.heartbeats != 0
            {
                Err(Reason::SessionMismatch)
            } else {
                Ok(())
            }
        }

        fn acquired(
            self,
            info: SessionInfo,
            cutoff: Instant,
            update: ClientUpdate,
        ) -> Result<u64, Reason> {
            self.live(info, cutoff)?;
            match (update, self.client_lease, self.host.lease_id) {
                (ClientUpdate::Acquired, Some(client), Some(host))
                    if client > 0 && client == host =>
                {
                    Ok(client)
                }
                _ => Err(Reason::GrantMismatch),
            }
        }

        fn released(
            self,
            info: SessionInfo,
            cutoff: Instant,
            lease: u64,
            outcome: FocusLeaveOutcome,
        ) -> Result<bool, Reason> {
            self.live(info, cutoff)?;
            if outcome != FocusLeaveOutcome::Ordered {
                return Err(Reason::ReleaseNotOrdered);
            }
            match self.host.lease_id {
                None if self.client_lease.is_none() => Ok(true),
                Some(id) if id == lease && self.client_lease.is_none() => Ok(false),
                _ => Err(Reason::ReleaseMismatch),
            }
        }
    }

    async fn within<T, E>(
        cutoff: Instant,
        operation: impl Future<Output = Result<T, E>>,
        failure: Reason,
    ) -> Result<T, Reason> {
        within_by(cutoff, operation, failure, Instant::now).await
    }

    async fn within_by<T, E>(
        cutoff: Instant,
        operation: impl Future<Output = Result<T, E>>,
        failure: Reason,
        mut now: impl FnMut() -> Instant,
    ) -> Result<T, Reason> {
        tokio::pin!(operation);
        // Tokio polls its value before its timer. Use the timer only to wake
        // stalled work; the clock fences every poll of the actual operation.
        timeout_at(
            cutoff,
            poll_fn(|cx| {
                if now() >= cutoff {
                    return Poll::Ready(Err(Reason::EvidenceTimeout));
                }
                match operation.as_mut().poll(cx) {
                    Poll::Pending => Poll::Pending,
                    Poll::Ready(Err(_)) => Poll::Ready(Err(failure)),
                    // A poll started in time may cross the cutoff internally.
                    // Reject late success; this cannot undo already accepted bytes.
                    Poll::Ready(Ok(_)) if now() >= cutoff => {
                        Poll::Ready(Err(Reason::EvidenceTimeout))
                    }
                    Poll::Ready(Ok(value)) => Poll::Ready(Ok(value)),
                }
            }),
        )
        .await
        .map_err(|_| Reason::EvidenceTimeout)?
    }

    async fn after_ready<T>(
        ready: oneshot::Receiver<()>,
        deadline: Instant,
        operation: impl Future<Output = Result<T, Reason>>,
    ) -> Result<T, Reason> {
        within(deadline, ready, Reason::OwnerEndedEarly).await?;
        operation.await
    }

    async fn finish_client<C, D, N, A>(
        record: &mut Record,
        client: Option<C>,
        evidence: Result<(), Reason>,
        owner: D,
        normal: impl FnOnce(C) -> N,
        abort: impl FnOnce(C) -> A,
    ) where
        D: Future<Output = Reason>,
        N: Future<Output = Result<(), SessionFailure>>,
        A: Future<Output = Result<(), SessionFailure>>,
    {
        match (client, evidence) {
            (Some(client), Ok(())) => {
                // Only the exact client that proved Release may close normally.
                let (shutdown, reason) = tokio::join!(biased; normal(client), owner);
                record.client_shutdown = shutdown.is_ok();
                record.reason = reason;
            }
            (client, evidence) => {
                record.reason = evidence.err().unwrap_or(Reason::AdmissionMismatch);
                // Initiate failure on the client before a pending host can
                // close during Drop; finish owner teardown before draining.
                let drain = client.map(abort);
                drop(owner);
                if let Some(drain) = drain {
                    record.client_shutdown = drain.await.is_ok();
                }
            }
        }
    }

    fn owner_reason<W, A>(
        end: &End<W, A>,
        fault: Option<Fault>,
        driver: Option<&Result<HostRunOutcome, SessionFailure>>,
        stopped: bool,
        shutdown_started: bool,
    ) -> Reason {
        if stopped {
            return Reason::OwnerStopped;
        }
        match (end, fault, driver, shutdown_started) {
            (End::Driver, None, Some(Err(SessionFailure::HostInputIneligible)), _) => {
                Reason::EligibilityRefused
            }
            (End::Driver, None, Some(Ok(HostRunOutcome::ControlEnded)), true) => {
                Reason::DesktopEligible
            }
            _ if !shutdown_started => Reason::OwnerEndedEarly,
            _ => Reason::OwnerNotNormal,
        }
    }

    fn cleanup_clean<W, A>(cleanup: Option<&Cleanup<W, A>>) -> bool {
        cleanup.is_some_and(Cleanup::is_clean)
    }

    #[cfg(all(windows, target_arch = "aarch64"))]
    mod native {
        use super::*;
        use crate::{
            host_lifecycle::ObservedStop,
            host_lock_check::loopback::{self, AdmissionFailure},
            host_window::{self, ReadyFailure},
        };
        use std::time::Duration;
        use tokio::runtime::Builder;
        use union_core::{lease::LEASE_TIMEOUT_MS, session::INITIAL_GENERATION};
        use union_net::{ClientConnection, HostConnection, HostObservation};

        const OWNER_BUDGET: Duration = Duration::from_secs(4);
        // The host floors its monotonic grant timestamp to whole milliseconds.
        // Subtract one millisecond so this cutoff cannot outlast its actual lease.
        const LEASE_FLOOR: Duration = Duration::from_millis(LEASE_TIMEOUT_MS - 1);

        impl From<AdmissionFailure> for Reason {
            fn from(failure: AdmissionFailure) -> Self {
                match failure {
                    AdmissionFailure::Identity => Self::IdentityFailed,
                    AdmissionFailure::Bind => Self::BindFailed,
                    AdmissionFailure::Timeout => Self::AdmissionTimeout,
                    AdmissionFailure::Failed => Self::AdmissionFailed,
                    AdmissionFailure::Mismatch => Self::AdmissionMismatch,
                }
            }
        }

        pub(super) fn record() -> Record {
            match Builder::new_current_thread()
                .enable_io()
                .enable_time()
                .build()
            {
                Ok(runtime) => runtime.block_on(check()),
                Err(_) => Record::new(Reason::RuntimeFailed),
            }
        }

        async fn check() -> Record {
            let (mut listener, setup) = match loopback::bind() {
                Ok(bound) => bound,
                Err(failure) => return Record::new(failure.into()),
            };
            let mut record = {
                let (admitted, peer) = setup.admit(&listener).await;
                match (admitted, peer) {
                    (Ok(host), Some(client)) => check_admitted(host, client).await,
                    (Err(failure), peer) => {
                        let reason = failure.into();
                        let mut record = Record::new(reason);
                        finish_client(
                            &mut record,
                            peer,
                            Err(reason),
                            std::future::pending(),
                            ClientConnection::shutdown,
                            ClientConnection::abort,
                        )
                        .await;
                        record
                    }
                    (Ok(_), None) => Record::new(Reason::AdmissionMismatch),
                }
            };
            // Do not carry out or acknowledge any unexpected native release.
            record.releases_clear = listener.release_cleanup(|_| Err(())).is_ok();
            record.listener_shutdown = listener.shutdown().await.is_ok();
            record
        }

        async fn check_admitted(host: HostConnection<'_>, mut client: ClientConnection) -> Record {
            let deadline = Instant::now() + OWNER_BUDGET;
            let info = host.info();
            let mut status = host.control().status();
            let stopped = ObservedStop::default();
            let (ready, signal) = oneshot::channel();
            let (receipt, drive) =
                host_window::native::run(host, deadline, stopped.clone(), move || {
                    ready.send(()).map_err(|_| ReadyFailure::PeerClosed)
                });
            let mut record = Record::new(Reason::OwnerEndedEarly);
            // Retain ownership of the pinned drive: the failure disposition
            // must drop the exact owner before polling the drain future.
            let mut drive = Box::pin(drive);
            // No detached workers. On every poll the owner wins terminal
            // races with the client: retire clears status too, but then this
            // arm wins and those cleared fields cannot qualify as Release.
            let evidence = tokio::select! {
                biased;
                outcome = &mut drive => Err(owner_reason(&outcome.end, outcome.fault, outcome.driver.as_ref(), stopped.get().is_some(), false)),
                result = after_ready(signal, deadline, exercise(&mut client, info, &mut status, &stopped, deadline, &mut record)) => result,
            };
            finish_client(
                &mut record,
                Some(client),
                evidence,
                async move {
                    let outcome = drive.await;
                    owner_reason(
                        &outcome.end,
                        outcome.fault,
                        outcome.driver.as_ref(),
                        stopped.get().is_some(),
                        true,
                    )
                },
                ClientConnection::shutdown,
                ClientConnection::abort,
            )
            .await;
            record.native_cleanup_clean = cleanup_clean(receipt.get());
            record
        }

        fn sample(
            status: &mut HostObservation,
            client: &ClientConnection,
            stopped: &ObservedStop,
        ) -> Sample {
            Sample {
                host: status.snapshot(),
                client: client.live_info(),
                client_lease: client.lease_id(),
                stopped: stopped.get().is_some(),
                now: Instant::now(),
            }
        }

        async fn exercise(
            client: &mut ClientConnection,
            info: SessionInfo,
            host: &mut HostObservation,
            stopped: &ObservedStop,
            deadline: Instant,
            record: &mut Record,
        ) -> Result<(), Reason> {
            let initial = sample(host, client, stopped);
            initial.live(info, deadline)?;
            if info.generation != INITIAL_GENERATION
                || initial.host.lease_id.is_some()
                || initial.client_lease.is_some()
            {
                return Err(Reason::AdmissionMismatch);
            }
            let cutoff = (Instant::now() + LEASE_FLOOR).min(deadline);
            within(cutoff, client.enter_focus(), Reason::ClientControlFailed).await?;
            let update = within(cutoff, client.receive(), Reason::ClientControlFailed).await?;
            let lease = sample(host, client, stopped).acquired(info, cutoff, update)?;
            record.matched_guarded_lease = true;
            let released = within(
                cutoff,
                client.leave_focus_with_outcome(),
                Reason::ClientControlFailed,
            )
            .await?;
            loop {
                if sample(host, client, stopped).released(info, cutoff, lease, released)? {
                    record.ordered_release_observed_before_expiry = true;
                    return Ok(());
                }
                within(cutoff, host.changed(), Reason::OwnerEndedEarly).await?;
            }
        }
    }

    #[cfg(all(windows, target_arch = "aarch64"))]
    pub(super) fn native_record() -> Record {
        native::record()
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::host_window::{Destroy, Unregister};
        use std::{
            cell::{Cell, RefCell},
            future::{pending, poll_fn},
            pin::pin,
            task::{Context, Poll, Waker},
            time::Duration,
        };
        use union_core::session::INITIAL_GENERATION;
        use union_core::wire::CAP_INPUT;

        struct CountDrop<'a>(&'a Cell<u32>);
        impl Drop for CountDrop<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }

        fn pending_ack(offset_ms: i32, expected: Result<u64, Reason>, expected_polls: u32) {
            let start = Instant::now();
            let cutoff = start + Duration::from_secs(5);
            let now = Cell::new(start);
            let publish = Cell::new(false);
            let polls = Cell::new(0);
            let drops = Cell::new(0);
            let lease = Cell::new(None);
            let guard = CountDrop(&drops);
            let (ready, poll_count, local_lease) = (&publish, &polls, &lease);
            let operation = async move {
                let _guard = guard;
                poll_fn(|_| {
                    poll_count.set(poll_count.get() + 1);
                    if ready.get() {
                        local_lease.set(Some(7));
                        Poll::Ready(Ok::<_, ()>(7))
                    } else {
                        Poll::Pending
                    }
                })
                .await
            };
            {
                let mut checked = pin!(within_by(
                    cutoff,
                    operation,
                    Reason::ClientControlFailed,
                    || now.get()
                ));
                let mut cx = Context::from_waker(Waker::noop());
                assert!(checked.as_mut().poll(&mut cx).is_pending());
                assert_eq!((polls.get(), drops.get(), lease.get()), (1, 0, None));
                publish.set(true);
                let offset = Duration::from_millis(u64::from(offset_ms.unsigned_abs()));
                now.set(if offset_ms < 0 {
                    cutoff - offset
                } else {
                    cutoff + offset
                });
                assert_eq!(checked.as_mut().poll(&mut cx), Poll::Ready(expected));
                assert_eq!(drops.get(), 1);
                assert_eq!(lease.get(), expected.ok(), "late ACK installed a lease");
                assert_eq!(polls.get(), expected_polls);
            }
            assert_eq!(drops.get(), 1);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn desktop_repair_pending_ack_never_repolls_at_cutoff() {
            pending_ack(0, Err(Reason::EvidenceTimeout), 1);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn desktop_repair_pending_ack_never_repolls_after_cutoff() {
            pending_ack(1, Err(Reason::EvidenceTimeout), 1);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn desktop_repair_pending_ack_can_complete_before_cutoff() {
            pending_ack(-1, Ok(7), 2);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn desktop_repair_success_crossing_inside_poll_is_not_evidence() {
            let now = Cell::new(Instant::now());
            let cutoff = now.get() + Duration::from_secs(5);
            let effects = Cell::new(0);
            let result = within_by(
                cutoff,
                async {
                    effects.set(effects.get() + 1);
                    now.set(cutoff);
                    Ok::<_, ()>(7)
                },
                Reason::ClientControlFailed,
                || now.get(),
            )
            .await;
            assert_eq!(result, Err(Reason::EvidenceTimeout));
            assert_eq!(
                effects.get(),
                1,
                "a started synchronous poll cannot be preempted"
            );
        }

        #[tokio::test(flavor = "current_thread")]
        async fn desktop_repair_failure_crossing_inside_poll_keeps_diagnostic() {
            let now = Cell::new(Instant::now());
            let cutoff = now.get() + Duration::from_secs(5);
            let result = within_by(
                cutoff,
                async {
                    now.set(cutoff);
                    Err::<(), _>(SessionFailure::Closed)
                },
                Reason::ClientControlFailed,
                || now.get(),
            )
            .await;
            assert_eq!(result, Err(Reason::ClientControlFailed));
        }

        struct TimerWake(tokio::sync::Notify);
        impl std::task::Wake for TimerWake {
            fn wake(self: std::sync::Arc<Self>) {
                self.0.notify_one();
            }
        }

        #[tokio::test(flavor = "current_thread")]
        async fn desktop_repair_timer_wakes_silent_pending_operation() {
            let cutoff = Instant::now() + Duration::from_millis(100);
            let started = Cell::new(false);
            let drops = Cell::new(0);
            let guard = CountDrop(&drops);
            let seen = &started;
            let silent = async move {
                let _guard = guard;
                seen.set(true);
                pending::<Result<(), SessionFailure>>().await
            };
            let mut bounded = pin!(within_by(
                cutoff,
                silent,
                Reason::ClientControlFailed,
                Instant::now
            ));
            let wake = std::sync::Arc::new(TimerWake(tokio::sync::Notify::new()));
            let waker = Waker::from(wake.clone());
            assert!(
                bounded
                    .as_mut()
                    .poll(&mut Context::from_waker(&waker))
                    .is_pending()
            );
            assert!(started.get());
            assert_eq!(drops.get(), 0);
            // The fallback only polls the notification, never the operation.
            tokio::time::timeout(Duration::from_secs(2), wake.0.notified())
                .await
                .unwrap();
            assert_eq!(
                bounded.as_mut().poll(&mut Context::from_waker(&waker)),
                Poll::Ready(Err(Reason::EvidenceTimeout))
            );
            assert_eq!(drops.get(), 1);
        }

        type Events = RefCell<Vec<&'static str>>;

        struct Peer<'a> {
            events: &'a Events,
            live: bool,
            idle: bool,
        }
        impl Peer<'_> {
            fn close(&mut self, kind: &'static str) {
                if std::mem::replace(&mut self.live, false) {
                    self.events.borrow_mut().push(kind);
                }
            }
            async fn shutdown(mut self) -> Result<(), SessionFailure> {
                self.events.borrow_mut().push("shutdown");
                self.close("normal close");
                self.drain().await
            }
            fn abort(mut self) -> impl Future<Output = Result<(), SessionFailure>> {
                self.events.borrow_mut().push("abort");
                self.close("failure close");
                self.drain()
            }
            async fn drain(self) -> Result<(), SessionFailure> {
                self.events.borrow_mut().push("idle wait");
                if self.idle {
                    Ok(())
                } else {
                    Err(SessionFailure::Timeout)
                }
            }
        }
        impl Drop for Peer<'_> {
            fn drop(&mut self) {
                self.close("implicit normal close");
            }
        }

        struct OwnerDrop<'a>(&'a Events);
        impl Drop for OwnerDrop<'_> {
            fn drop(&mut self) {
                self.0.borrow_mut().push("owner drop");
            }
        }

        #[tokio::test(flavor = "current_thread")]
        async fn desktop_repair_admission_failure_aborts_exact_existing_client() {
            let events = Events::default();
            for admitted_client in [true, false] {
                let mut record = Record::new(Reason::OwnerEndedEarly);
                finish_client(
                    &mut record,
                    admitted_client.then(|| Peer {
                        events: &events,
                        live: true,
                        idle: true,
                    }),
                    Err(Reason::AdmissionMismatch),
                    pending(),
                    Peer::shutdown,
                    Peer::abort,
                )
                .await;
                assert_eq!(record.final_reason(), Reason::AdmissionMismatch);
                assert_eq!(record.client_shutdown, admitted_client);
                let expected: &[_] = if admitted_client {
                    &["abort", "failure close", "idle wait"]
                } else {
                    &[]
                };
                assert_eq!(&*events.borrow(), expected);
                events.borrow_mut().clear();
            }
        }

        #[tokio::test(flavor = "current_thread")]
        async fn desktop_repair_evidence_failure_initiates_abort_then_drops_owner_before_idle() {
            let events = Events::default();
            let drop_guard = OwnerDrop(&events);
            let owner = async move {
                let _guard = drop_guard;
                panic!("failed evidence repolled the owner");
            };
            let mut record = Record::new(Reason::OwnerEndedEarly);
            finish_client(
                &mut record,
                Some(Peer {
                    events: &events,
                    live: true,
                    idle: false,
                }),
                Err(Reason::EvidenceTimeout),
                owner,
                Peer::shutdown,
                Peer::abort,
            )
            .await;
            assert_eq!(record.final_reason(), Reason::EvidenceTimeout);
            assert!(!record.client_shutdown);
            assert_eq!(
                &*events.borrow(),
                &["abort", "failure close", "owner drop", "idle wait"]
            );
        }

        #[tokio::test(flavor = "current_thread")]
        async fn desktop_repair_partial_client_drains_without_reclosing_or_overwriting_failure() {
            let events = RefCell::new(vec!["interrupted close"]);
            let mut record = Record::new(Reason::OwnerEndedEarly);
            finish_client(
                &mut record,
                Some(Peer {
                    events: &events,
                    live: false,
                    idle: true,
                }),
                Err(Reason::ClientControlFailed),
                pending(),
                Peer::shutdown,
                Peer::abort,
            )
            .await;
            assert!(record.client_shutdown);
            assert_eq!(record.final_reason(), Reason::ClientControlFailed);
            assert_eq!(
                &*events.borrow(),
                &["interrupted close", "abort", "idle wait"]
            );
        }

        #[tokio::test(flavor = "current_thread")]
        async fn desktop_repair_only_qualified_evidence_selects_normal_close() {
            let events = Events::default();
            let mut record = Record::new(Reason::OwnerEndedEarly);
            finish_client(
                &mut record,
                Some(Peer {
                    events: &events,
                    live: true,
                    idle: true,
                }),
                Ok(()),
                async {
                    events.borrow_mut().push("owner done");
                    Reason::DesktopEligible
                },
                Peer::shutdown,
                Peer::abort,
            )
            .await;
            assert_eq!(
                &*events.borrow(),
                &["shutdown", "normal close", "idle wait", "owner done"]
            );
            assert!(record.client_shutdown);
            // Transport cleanup alone does not replace the other evidence.
            assert_eq!(record.final_reason(), Reason::GrantMismatch);
            record.matched_guarded_lease = true;
            record.ordered_release_observed_before_expiry = true;
            record.native_cleanup_clean = true;
            record.listener_shutdown = true;
            record.releases_clear = true;
            assert_eq!(record.final_reason(), Reason::DesktopEligible);
        }

        const INFO: SessionInfo = SessionInfo {
            session: [7; 16],
            generation: INITIAL_GENERATION,
            capabilities: CAP_INPUT,
        };

        fn sample(now: Instant, lease_id: Option<u64>) -> Sample {
            Sample {
                host: HostStatus {
                    info: INFO,
                    lease_id,
                    last_ignored: None,
                    heartbeats: 0,
                },
                client: Some(INFO),
                client_lease: lease_id,
                stopped: false,
                now,
            }
        }

        #[tokio::test(flavor = "current_thread")]
        async fn desktop_readiness_never_polls_client_before_owner_signal() {
            let (send, receive) = oneshot::channel();
            let deadline = Instant::now() + Duration::from_secs(5);
            let attempts = Cell::new(0);
            let check = after_ready(receive, deadline, async {
                attempts.set(attempts.get() + 1);
                Ok(())
            });
            tokio::pin!(check);
            std::future::poll_fn(|cx| {
                assert!(check.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            assert_eq!(attempts.get(), 0);
            send.send(()).unwrap();
            assert_eq!(check.await, Ok(()));
            assert_eq!(attempts.get(), 1);

            let (send, receive) = oneshot::channel();
            drop(send);
            assert_eq!(
                after_ready(receive, deadline, async { panic!("missing owner") }).await,
                Err::<(), _>(Reason::OwnerEndedEarly),
            );
            let (send, receive) = oneshot::channel();
            send.send(()).unwrap();
            assert_eq!(
                after_ready(receive, Instant::now(), async { panic!("late owner") }).await,
                Err::<(), _>(Reason::EvidenceTimeout),
            );
        }

        #[test]
        fn desktop_ack_requires_matching_positive_id_and_exact_live_session() {
            let now = Instant::now();
            let cutoff = now + Duration::from_secs(1);
            let granted = sample(now, Some(9));
            assert_eq!(
                granted.acquired(INFO, cutoff, ClientUpdate::Acquired),
                Ok(9)
            );
            for bad in [
                sample(now, Some(0)),
                sample(now, None),
                Sample {
                    client_lease: Some(5),
                    ..granted
                },
                Sample {
                    client: None,
                    ..granted
                },
                Sample {
                    client: Some(SessionInfo {
                        session: [2; 16],
                        ..INFO
                    }),
                    ..granted
                },
                Sample {
                    host: HostStatus {
                        info: SessionInfo {
                            generation: 2,
                            ..INFO
                        },
                        ..granted.host
                    },
                    ..granted
                },
                Sample {
                    stopped: true,
                    ..granted
                },
            ] {
                assert!(bad.acquired(INFO, cutoff, ClientUpdate::Acquired).is_err());
            }
            assert!(
                granted
                    .acquired(INFO, cutoff, ClientUpdate::Ignored)
                    .is_err()
            );
            assert_eq!(
                sample(cutoff, Some(9)).acquired(INFO, cutoff, ClientUpdate::Acquired),
                Err(Reason::EvidenceTimeout)
            );
        }

        #[test]
        fn desktop_release_must_be_ordered_and_observed_before_original_cutoff() {
            let now = Instant::now();
            let cutoff = now + Duration::from_secs(1);
            let clear = sample(now, None);
            let ordered = FocusLeaveOutcome::Ordered;
            assert_eq!(clear.released(INFO, cutoff, 9, ordered), Ok(true));
            assert!(
                clear
                    .released(INFO, cutoff, 9, FocusLeaveOutcome::NoChange)
                    .is_err()
            );
            assert_eq!(
                Sample {
                    client_lease: None,
                    ..sample(now, Some(9))
                }
                .released(INFO, cutoff, 9, ordered),
                Ok(false)
            );
            assert!(
                Sample {
                    client_lease: None,
                    ..sample(now, Some(8))
                }
                .released(INFO, cutoff, 9, ordered)
                .is_err()
            );
            assert!(
                Sample {
                    stopped: true,
                    ..clear
                }
                .released(INFO, cutoff, 9, ordered)
                .is_err()
            );
            assert!(
                Sample {
                    client: None,
                    ..clear
                }
                .released(INFO, cutoff, 9, ordered)
                .is_err()
            );
            let mut ignored = clear;
            ignored.host.last_ignored = Some(union_core::session::SessionError::WrongSession);
            assert!(ignored.released(INFO, cutoff, 9, ordered).is_err());
            assert_eq!(
                sample(cutoff, None).released(INFO, cutoff, 9, ordered),
                Err(Reason::EvidenceTimeout)
            );
        }

        #[test]
        fn desktop_normal_control_end_requires_probe_shutdown_without_owner_stop() {
            let control = Ok(HostRunOutcome::ControlEnded);
            let local = Ok(HostRunOutcome::LocalStop);
            let failed = Err(SessionFailure::HostInputIneligible);
            let driver = End::<(), ()>::Driver;
            assert_eq!(
                owner_reason(&driver, None, Some(&control), false, true),
                Reason::DesktopEligible
            );
            for end in [
                End::<(), ()>::Closed,
                End::Deadline,
                End::Fault,
                End::NotReady(crate::host_window::ReadyFailure::PeerClosed),
            ] {
                assert_ne!(
                    owner_reason(&end, None, Some(&control), false, true),
                    Reason::DesktopEligible
                );
            }
            assert_ne!(
                owner_reason(&driver, None, Some(&control), false, false),
                Reason::DesktopEligible
            );
            assert_ne!(
                owner_reason(&driver, None, Some(&control), true, true),
                Reason::DesktopEligible
            );
            assert_ne!(
                owner_reason(
                    &driver,
                    Some(Fault::WindowLost),
                    Some(&control),
                    false,
                    true
                ),
                Reason::DesktopEligible
            );
            assert_ne!(
                owner_reason(&driver, None, Some(&local), false, true),
                Reason::DesktopEligible
            );
            assert_eq!(
                owner_reason(&driver, None, Some(&failed), false, false),
                Reason::EligibilityRefused
            );
        }

        #[test]
        fn desktop_record_requires_cleanup_both_idle_endpoints_and_successful_write_and_flush() {
            let mut record = Record::new(Reason::DesktopEligible);
            let mut bytes = Vec::new();
            assert_eq!(write_final(&mut bytes, record), ExitCode::FAILURE);
            record.matched_guarded_lease = true;
            record.ordered_release_observed_before_expiry = true;
            record.client_shutdown = true;
            record.listener_shutdown = true;
            record.releases_clear = true;
            let mut cleanup = Cleanup::<(), ()> {
                unregister: Unregister::Attempted(Ok(())),
                destroy: Destroy::Attempted(Ok(())),
                class: None,
            };
            record.native_cleanup_clean = cleanup_clean(Some(&cleanup));
            assert!(!record.native_cleanup_clean);
            assert!(!cleanup_clean::<(), ()>(None));
            bytes.clear();
            assert_eq!(write_final(&mut bytes, record), ExitCode::FAILURE);
            cleanup.class = Some(Ok(()));
            record.native_cleanup_clean = cleanup_clean(Some(&cleanup));
            bytes.clear();
            assert_eq!(write_final(&mut bytes, record), ExitCode::SUCCESS);
            assert_eq!(bytes.iter().filter(|&&b| b == b'\n').count(), 1);
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
                serde_json::json!({
                    "reason": "desktop_eligible", "matched_guarded_lease": true,
                    "ordered_release_observed_before_expiry": true, "native_cleanup_clean": true,
                    "client_shutdown": true, "listener_shutdown": true, "releases_clear": true,
                })
            );
            for incomplete in [
                Record {
                    matched_guarded_lease: false,
                    ..record
                },
                Record {
                    ordered_release_observed_before_expiry: false,
                    ..record
                },
                Record {
                    client_shutdown: false,
                    ..record
                },
                Record {
                    listener_shutdown: false,
                    ..record
                },
                Record {
                    releases_clear: false,
                    ..record
                },
            ] {
                assert_eq!(write_final(&mut Vec::new(), incomplete), ExitCode::FAILURE);
            }
            struct BrokenOutput {
                on_write: bool,
            }
            impl Write for BrokenOutput {
                fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                    if self.on_write {
                        Err(std::io::Error::other("modeled write"))
                    } else {
                        Ok(bytes.len())
                    }
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Err(std::io::Error::other("modeled flush"))
                }
            }
            for on_write in [true, false] {
                assert_eq!(
                    write_final(&mut BrokenOutput { on_write }, record),
                    ExitCode::FAILURE
                );
            }
        }
    }
}
