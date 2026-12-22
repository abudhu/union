//! One private window for an already-admitted B5 session. No native input effect.

use crate::{
    host_lifecycle::{NotificationEligibility, SessionEnd, TrialEligibility},
    windows_lifecycle::{Unregistration, WindowLiveness},
};
use std::{
    cell::{Cell, OnceCell, RefCell},
    future::Future,
    pin::Pin,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    time::Duration,
};
#[path = "host_window_trial.rs"]
#[cfg_attr(
    not(windows),
    allow(
        dead_code,
        reason = "native receipt adapter is compile-only on this platform"
    )
)]
mod key_receipts;

use tokio::time::{Instant, sleep_until};
use union_net::{HostRunOutcome, SessionFailure, ShiftTapHostAcquire};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Fault {
    StartupNotification,
    Callback,
    WindowLost,
}

// This is an observation from the owner, not a transport terminal. The order
// is the same priority used when a nested poll returns to the window owner.
#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum WindowStop {
    Deadline,
    Closed,
    Fault,
}

#[derive(Default)]
struct TrialPollEnd {
    active: Cell<bool>,
    observed: Cell<Option<WindowStop>>,
}

impl TrialPollEnd {
    fn watch(&self) -> TrialPoll<'_> {
        self.active.set(true);
        TrialPoll(self)
    }

    fn observe(&self, stop: WindowStop) {
        if self.active.get() && self.observed.get().is_none_or(|prior| prior < stop) {
            self.observed.set(Some(stop));
        }
    }
}

// Stop observing when the poll returns *or* unwinds. Later outer cleanup
// cannot supply a terminal for an otherwise cancelled or incomplete poll.
struct TrialPoll<'a>(&'a TrialPollEnd);

impl Drop for TrialPoll<'_> {
    fn drop(&mut self) {
        self.0.active.set(false);
    }
}

struct Dispatch<Route> {
    route: RefCell<Option<Route>>,
    closed: Cell<bool>,
    fault: Cell<Option<Fault>>,
    retired: Cell<bool>,
    trial_eligibility: Rc<TrialEligibility>,
    trial_poll_end: OnceCell<Rc<TrialPollEnd>>,
    liveness: WindowLiveness,
}

impl<Route> Default for Dispatch<Route> {
    fn default() -> Self {
        Self {
            route: RefCell::new(None),
            closed: Cell::new(false),
            fault: Cell::new(None),
            retired: Cell::new(false),
            trial_eligibility: Rc::default(),
            trial_poll_end: OnceCell::new(),
            liveness: WindowLiveness::default(),
        }
    }
}

impl<Route: Clone> Dispatch<Route> {
    fn fail(&self, fault: Fault) {
        self.trial_eligibility.veto();
        if self.fault.get().is_none() {
            self.fault.set(Some(fault));
        }
        self.observe_end(WindowStop::Fault);
    }

    fn window_lost(&self) {
        self.liveness.mark_lost();
        self.fail(Fault::WindowLost);
    }

    fn mark_closed(&self) {
        self.trial_eligibility.veto();
        self.closed.set(true);
        self.observe_end(WindowStop::Closed);
    }

    fn observe_end(&self, stop: WindowStop) {
        // Exact owner-thread scalar publication: no dispatch borrow, caller
        // code, stop send, or wake from here.
        if let Some(receipt) = self.trial_poll_end.get() {
            receipt.observe(stop);
        }
    }

    fn observe(&self, deliver: impl FnOnce(Route) -> NotificationEligibility) {
        if self.retired.get() || self.liveness.lost() {
            self.trial_eligibility.veto();
            return;
        }
        // Copy out just this attachment. No dispatch-state borrow survives a
        // call into the binding, where signaling may synchronously wake.
        let route = self.route.borrow().clone();
        if let Some(route) = route {
            if !matches!(deliver(route), NotificationEligibility::Inert) {
                self.trial_eligibility.veto();
            }
        } else {
            // No exact adapter exists yet to classify this actual callback.
            // Reject the start, without replay or claiming a valid lock/stop.
            self.fail(Fault::StartupNotification);
        }
    }

    fn retire(&self) {
        self.retired.set(true);
        self.route.replace(None);
    }

    fn stop<W, A>(&self, deadline: Instant) -> Option<End<W, A>> {
        if self.fault.get().is_some() {
            Some(End::Fault)
        } else if self.closed.get() {
            Some(End::Closed)
        } else if Instant::now() >= deadline {
            self.observe_end(WindowStop::Deadline);
            Some(End::Deadline)
        } else {
            None
        }
    }
}

#[derive(Debug)]
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "portable tests omit the native preflight")
)]
pub(crate) enum ReadyFailure {
    PriorStop,
    PeerClosed,
    Output,
}

#[derive(Debug)]
pub(crate) enum End<W, A> {
    Driver,
    Closed,
    Deadline,
    Fault,
    Window(W),
    Attach(A),
    NotReady(ReadyFailure),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Unregister<A> {
    NotAttached,
    MissingReceipt,
    SkippedWindowLost,
    Attempted(Result<(), A>),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Destroy<W> {
    NotCreated,
    SkippedWindowLost,
    Attempted(Result<(), W>),
}

#[derive(Debug)]
pub(crate) struct Cleanup<W, A> {
    pub(crate) unregister: Unregister<A>,
    pub(crate) destroy: Destroy<W>,
    pub(crate) class: Option<Result<(), W>>,
}

impl<W, A> Cleanup<W, A> {
    pub(crate) fn is_clean(&self) -> bool {
        matches!(self.unregister, Unregister::Attempted(Ok(())))
            && matches!(self.destroy, Destroy::Attempted(Ok(())))
            && matches!(self.class, Some(Ok(())))
    }
}

/// Retain on the owner thread before polling. None means teardown has not
/// completed (including a future dropped without ever being polled).
#[derive(Debug)]
#[must_use = "retain to read exact cleanup after cancellation"]
pub(crate) struct CleanupReceipt<W, A>(Rc<OnceCell<Cleanup<W, A>>>);

impl<W, A> CleanupReceipt<W, A> {
    fn pair() -> (Self, Self) {
        let slot = Rc::new(OnceCell::new());
        (Self(slot.clone()), Self(slot))
    }

    pub(crate) fn get(&self) -> Option<&Cleanup<W, A>> {
        self.0.get()
    }
}

type Run<W, A, F> = (CleanupReceipt<W, A>, F);

#[derive(Debug)]
#[must_use = "driver completion does not attest native cleanup"]
pub(crate) struct Outcome<W, A> {
    pub(crate) end: End<W, A>,
    pub(crate) fault: Option<Fault>,
    pub(crate) driver: Option<Result<HostRunOutcome, SessionFailure>>,
    #[cfg(test)]
    cleanup: CleanupReceipt<W, A>,
}

#[cfg(test)]
impl<W, A> Outcome<W, A> {
    pub(crate) fn cleanup(&self) -> &Cleanup<W, A> {
        self.cleanup.get().expect("completed owner cleanup")
    }

    /// Certifies only a driver result with normal owner and native retirement.
    /// A clean local stop does not identify a particular lifecycle message.
    pub(crate) fn clean_driver(&self) -> Option<HostRunOutcome> {
        match (&self.end, self.fault, &self.driver, self.cleanup.get()) {
            (End::Driver, None, Some(Ok(outcome)), Some(cleanup)) if cleanup.is_clean() => {
                Some(*outcome)
            }
            _ => None,
        }
    }
}

trait Receipt {
    type Error;
    fn read(self) -> Option<Unregistration<Self::Error>>;
}

// Only the operations on this window/class, not an application UI runtime.
trait Window {
    type Route: Clone;
    type Error;
    fn state(&self) -> &Dispatch<Self::Route>;
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "only the dormant key trial checks the post-retirement owner"
        )
    )]
    fn same_live(&self) -> bool;
    fn create(&mut self) -> Result<(), Self::Error>;
    fn prepared(&self) -> bool {
        true
    }
    fn defer_driver_after_full_batch(&self) -> bool {
        false
    }
    fn dispatch_one(&self, deadline: Instant) -> Result<bool, Self::Error>;
    fn destroy(&mut self) -> Destroy<Self::Error>;
    fn unregister_class(&mut self) -> Option<Result<(), Self::Error>>;
}

enum OwnerCleanup<W, A> {
    Ordinary(CleanupReceipt<W, A>),
    Trial(trial::TrialOwnerReceipt<W, A>),
}

impl<W, A> OwnerCleanup<W, A> {
    fn trial(&self) -> Option<&trial::TrialOwnerReceipt<W, A>> {
        match self {
            Self::Ordinary(_) => None,
            Self::Trial(receipt) => Some(receipt),
        }
    }
}

// The post-retirement phase owns only the window/class, not the former
// driver type or its connection borrow. The unregister result is read before
// this guard can escape to the exclusive listener owner.
struct RetiredWindow<W: Window, A> {
    window: W,
    unregister: Option<Unregister<A>>,
    cleanup: OwnerCleanup<W::Error, A>,
    trial_cleanup_started: bool,
}

impl<W: Window, A> RetiredWindow<W, A> {
    fn finish(&mut self) {
        match &self.cleanup {
            OwnerCleanup::Trial(receipt) => {
                if std::mem::replace(&mut self.trial_cleanup_started, true) {
                    return;
                }
                // No retry after unwind. Each field represents only a result
                // already returned by the corresponding operation.
                let destroy = self.window.destroy();
                receipt.record_destroy(destroy);
                let class = self.window.unregister_class();
                receipt.record_class(class);
            }
            OwnerCleanup::Ordinary(receipt) => {
                if let Some(unregister) = self.unregister.take() {
                    let cleanup = Cleanup {
                        unregister,
                        destroy: self.window.destroy(),
                        class: self.window.unregister_class(),
                    };
                    let _ = receipt.0.set(cleanup);
                }
            }
        }
    }
}

impl<W: Window, A> Drop for RetiredWindow<W, A> {
    fn drop(&mut self) {
        self.finish();
    }
}

struct Owner<W: Window, D, R: Receipt> {
    window: Option<RetiredWindow<W, R::Error>>,
    drive: Option<Pin<Box<D>>>,
    receipt: Option<R>,
}

fn read_unregister<R: Receipt>(receipt: R) -> Unregister<R::Error> {
    match receipt.read() {
        Some(Unregistration::Attempted(result)) => Unregister::Attempted(result),
        Some(Unregistration::SkippedWindowLost) => Unregister::SkippedWindowLost,
        None => Unregister::MissingReceipt,
    }
}

// Reading the source-owned registration receipt is non-effecting. On an
// unwind while dropping the drive, retain what unregister actually returned.
struct ReadTrialUnregister<'a, W, R: Receipt> {
    owner: &'a trial::TrialOwnerReceipt<W, R::Error>,
    receipt: Option<R>,
}

impl<W, R: Receipt> Drop for ReadTrialUnregister<'_, W, R> {
    fn drop(&mut self) {
        let unregister = self
            .receipt
            .take()
            .map_or(Unregister::NotAttached, read_unregister);
        self.owner.record_unregister(unregister);
    }
}

impl<W: Window, D, R: Receipt> Owner<W, D, R> {
    fn retire(&mut self) -> Option<RetiredWindow<W, R::Error>> {
        let window = self.window.as_mut()?;
        if let Some(receipt) = window.cleanup.trial() {
            // Do not read until the drive has unregistered, including when
            // its destructor unwinds. Clear the writer before any later drop.
            if receipt.unregister().is_none() {
                let read = ReadTrialUnregister {
                    owner: receipt,
                    receipt: self.receipt.take(),
                };
                window.window.state().retire();
                drop(self.drive.take());
                drop(read);
            }
            return self.window.take();
        }
        window.window.state().retire();
        // Even a never-polled drive owns its session and registration. Drop
        // it, then read the exact receipt before any further use of the HWND.
        if self.receipt.is_some() {
            window.unregister = Some(Unregister::MissingReceipt);
        }
        drop(self.drive.take());
        if let Some(receipt) = self.receipt.take() {
            window.unregister = Some(read_unregister(receipt));
        }
        self.window.take()
    }
}

impl<W: Window, D, R: Receipt> Drop for Owner<W, D, R> {
    fn drop(&mut self) {
        // Cancellation keeps the receipt but doesn't have an exclusive
        // listener borrow or a bounded release caller. Never attempt up here.
        drop(self.retire());
    }
}

const MESSAGES_PER_TURN: usize = 16;
const PUMP_INTERVAL: Duration = Duration::from_millis(10);

// Request a poll on the next owner turn without calling the outer task waker
// from a WndProc (or letting a caller's waker run teardown on that stack).
struct DriveWake(AtomicBool);

impl Wake for DriveWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }
}

// True means the batch exhausted its cap without observing an empty turn.
fn dispatch_batch<W: Window>(window: &W, deadline: Instant) -> Result<bool, W::Error> {
    for _ in 0..MESSAGES_PER_TURN {
        if window.state().stop::<(), ()>(deadline).is_some() || !window.dispatch_one(deadline)? {
            return Ok(false);
        }
    }
    Ok(true)
}

async fn drive_session<W, D, A, T>(
    window: &W,
    mut drive: Pin<&mut D>,
    deadline: Instant,
    announce_ready: &mut Option<impl FnOnce() -> Result<(), ReadyFailure>>,
    tap_acquire: Option<&Cell<TapOwnerAcquire>>,
) -> (End<W::Error, A>, Option<T>)
where
    W: Window,
    D: Future<Output = SessionEnd<Unregistration<A>, T>>,
{
    let state = window.state();
    let ready = Arc::new(DriveWake(AtomicBool::new(true)));
    let waker = Waker::from(ready.clone());
    loop {
        if let Some(end) = state.stop(deadline) {
            return (end, None);
        }
        let full_batch = match dispatch_batch(window, deadline) {
            Ok(full) => full,
            Err(error) => return (End::Window(error), None),
        };
        if let Some(end) = state.stop(deadline) {
            return (end, None);
        }
        if !window.prepared() {
            sleep_until((Instant::now() + PUMP_INTERVAL).min(deadline)).await;
            continue;
        }
        if let Some(trace) = tap_acquire
            && trace.get() == TapOwnerAcquire::NotObserved
        {
            trace.set(TapOwnerAcquire::Prepared);
        }
        if let Some(announce) = announce_ready.take() {
            // Actual registration and publication (and the first bounded
            // dispatch batch) are complete. No callback or route borrow
            // surrounds the launcher notification.
            if let Err(failure) = announce() {
                return (End::NotReady(failure), None);
            }
            if let Some(end) = state.stop(deadline) {
                return (end, None);
            }
        }
        // Leave the wake pending while the paired owner has more ordinary
        // window work. Latch focus above even when this turn hit the cap.
        if !(full_batch && window.defer_driver_after_full_batch())
            && ready.0.swap(false, Ordering::AcqRel)
        {
            // Ready includes the binding's unregister, which can reenter.
            let result = {
                let _trial_poll = state.trial_poll_end.get().map(|end| end.watch());
                if let Some(trace) = tap_acquire
                    && trace.get() == TapOwnerAcquire::Prepared
                {
                    trace.set(TapOwnerAcquire::DriverPolled);
                }
                drive.as_mut().poll(&mut Context::from_waker(&waker))
            };
            let stop = state.stop(deadline);
            if let Poll::Ready(end) = result {
                // Use the exact retained receipt for unregister regardless
                // of how the driver completes, including cancellation.
                return (stop.unwrap_or(End::Driver), Some(end.driver));
            }
            if let Some(end) = stop {
                return (end, None);
            }
        }
        sleep_until((Instant::now() + PUMP_INTERVAL).min(deadline)).await;
    }
}

type RetiredDrive<W, A, T> = (
    RetiredWindow<W, A>,
    Option<End<<W as Window>::Error, A>>,
    Option<T>,
);

async fn drive_owner<W, D, R, T>(
    window: W,
    deadline: Instant,
    attach: impl FnOnce(&W) -> Result<(W::Route, D, R), R::Error>,
    cleanup: OwnerCleanup<W::Error, R::Error>,
    announce_ready: impl FnOnce() -> Result<(), ReadyFailure>,
    tap_acquire: Option<&Cell<TapOwnerAcquire>>,
) -> RetiredDrive<W, R::Error, T>
where
    W: Window,
    R: Receipt,
    D: Future<Output = SessionEnd<Unregistration<R::Error>, T>>,
{
    let trial = cleanup.trial().cloned();
    let publish = |end| {
        if let Some(receipt) = &trial {
            receipt.record_end(end);
            None
        } else {
            Some(end)
        }
    };
    let mut announce_ready = Some(announce_ready);
    let mut owner = Owner {
        window: Some(RetiredWindow {
            window,
            unregister: Some(Unregister::NotAttached),
            cleanup,
            trial_cleanup_started: false,
        }),
        drive: None,
        receipt: None,
    };
    let window = &mut owner.window.as_mut().expect("live owner phase").window;
    let setup = window
        .state()
        .stop(deadline)
        .map_or_else(|| window.create().map_err(End::Window), Err)
        .and_then(|()| window.state().stop(deadline).map_or(Ok(()), Err));
    let (end, driver) = match setup {
        Err(end) => {
            let end = publish(end);
            // The unused attachment closure still owns the connection.
            drop(attach);
            (end, None)
        }
        Ok(()) => match attach(window) {
            Err(error) => (publish(End::Attach(error)), None),
            Ok((route, drive, receipt)) => {
                owner.drive = Some(Box::pin(drive));
                owner.receipt = Some(receipt);
                let state = window.state();
                if let Some(receipt) = &trial {
                    receipt.bind_poll_end(state);
                }
                state.route.replace(Some(route));
                let (end, driver) = drive_session(
                    window,
                    owner.drive.as_mut().unwrap().as_mut(),
                    deadline,
                    &mut announce_ready,
                    tap_acquire,
                )
                .await;
                let end = publish(end);
                // An unused ready closure can have a caller-owned destructor.
                drop(announce_ready.take());
                (end, driver)
            }
        },
    };
    (owner.retire().expect("live owner phase"), end, driver)
}

async fn own<W, D, R>(
    window: W,
    deadline: Instant,
    attach: impl FnOnce(&W) -> Result<(W::Route, D, R), R::Error>,
    cleanup: CleanupReceipt<W::Error, R::Error>,
    announce_ready: impl FnOnce() -> Result<(), ReadyFailure>,
) -> Outcome<W::Error, R::Error>
where
    W: Window,
    R: Receipt,
    D: Future<Output = SessionEnd<Unregistration<R::Error>>>,
{
    let (mut owner, end, driver) = drive_owner(
        window,
        deadline,
        attach,
        OwnerCleanup::Ordinary(cleanup),
        announce_ready,
        None,
    )
    .await;
    let mut end = end.expect("ordinary owner returns its terminal");
    owner.finish();
    let state = owner.window.state();
    // A close/fault arriving inside Ready unregister or cleanup cannot turn
    // into a clean driver-triggered exit. Keep any result already obtained.
    if matches!(end, End::Driver | End::Closed | End::Deadline) {
        if state.fault.get().is_some() {
            end = End::Fault;
        } else if state.closed.get() {
            end = End::Closed;
        }
    }
    Outcome {
        end,
        fault: state.fault.get(),
        driver,
        #[cfg(test)]
        cleanup: match &owner.cleanup {
            OwnerCleanup::Ordinary(receipt) => CleanupReceipt(receipt.0.clone()),
            OwnerCleanup::Trial(_) => unreachable!("ordinary owner receipt"),
        },
    }
}

#[cfg_attr(
    not(test),
    allow(dead_code, reason = "no native key trial caller is enabled")
)]
mod trial {
    use super::*;
    use union_core::lease::Key;
    use union_net::{KeyCleanupError, KeyReleaseConfirmError, KeyUpAttempt};

    struct TrialOwnerRecord<W, A> {
        end: OnceCell<End<W, A>>,
        poll_end: Rc<TrialPollEnd>,
        unregister: OnceCell<Unregister<A>>,
        destroy: OnceCell<Destroy<W>>,
        class: OnceCell<Option<Result<(), W>>>,
    }

    /// An absent field means the corresponding owner operation did not
    /// return. The owner terminal is independent of driver and release.
    #[must_use = "keep each exact trial-owner result"]
    pub(crate) struct TrialOwnerReceipt<W, A>(Rc<TrialOwnerRecord<W, A>>);

    impl<W, A> Clone for TrialOwnerReceipt<W, A> {
        fn clone(&self) -> Self {
            Self(self.0.clone())
        }
    }

    impl<W, A> TrialOwnerReceipt<W, A> {
        pub(super) fn pair() -> (Self, Self) {
            let read = Self(Rc::new(TrialOwnerRecord {
                end: OnceCell::new(),
                poll_end: Rc::default(),
                unregister: OnceCell::new(),
                destroy: OnceCell::new(),
                class: OnceCell::new(),
            }));
            (read.clone(), read)
        }
        pub(super) fn bind_poll_end<Route>(&self, state: &Dispatch<Route>) {
            assert!(state.trial_poll_end.set(self.0.poll_end.clone()).is_ok());
        }

        /// A completed owner result, or the last latched in-poll window stop
        /// if nested teardown unwound before a result returned. Neither attests cleanup.
        pub(crate) fn end(&self) -> Option<&End<W, A>> {
            // A returned owner result keeps the ordinary precedence. An
            // unwind inside the nested poll can only leave an observation.
            self.0
                .end
                .get()
                .or_else(|| match self.0.poll_end.observed.get()? {
                    WindowStop::Deadline => Some(&End::Deadline),
                    WindowStop::Closed => Some(&End::Closed),
                    WindowStop::Fault => Some(&End::Fault),
                })
        }
        pub(crate) fn unregister(&self) -> Option<&Unregister<A>> {
            self.0.unregister.get()
        }
        pub(crate) fn destroy(&self) -> Option<&Destroy<W>> {
            self.0.destroy.get()
        }
        pub(crate) fn class(&self) -> Option<&Option<Result<(), W>>> {
            self.0.class.get()
        }

        pub(super) fn record_end(&self, result: End<W, A>) {
            let _ = self.0.end.set(result);
        }
        pub(super) fn record_unregister(&self, result: Unregister<A>) {
            let _ = self.0.unregister.set(result);
        }
        pub(super) fn record_destroy(&self, result: Destroy<W>) {
            let _ = self.0.destroy.set(result);
        }
        pub(super) fn record_class(&self, result: Option<Result<(), W>>) {
            let _ = self.0.class.set(result);
        }
    }

    #[cfg(test)]
    impl<W: Clone, A: Clone> TrialOwnerReceipt<W, A> {
        pub(super) fn get(&self) -> Option<Cleanup<W, A>> {
            Some(Cleanup {
                unregister: self.unregister()?.clone(),
                destroy: self.destroy()?.clone(),
                class: self.class()?.clone(),
            })
        }
    }

    pub(super) enum ReleaseAttempt<P> {
        Empty,
        Pending(P),
    }

    // Only the owner path below can qualify a pending claim for the adapter.
    // This local wrapper is not the net delivery attestation.
    pub(super) struct QualifiedKeyRelease<P>(P);

    impl<P> QualifiedKeyRelease<P> {
        pub(super) fn into_pending(self) -> P {
            self.0
        }
    }

    // The only production implementation borrows the original SessionListener
    // for two separate turns. The observer never receives either authority.
    pub(super) trait TrialReleaseCustody<E> {
        type Pending;
        fn attempt(
            &mut self,
            up: impl FnOnce(Key) -> KeyUpAttempt<E>,
        ) -> Result<ReleaseAttempt<Self::Pending>, KeyCleanupError<E>>;
        fn settle(
            self,
            qualified: QualifiedKeyRelease<Self::Pending>,
        ) -> Result<(), KeyReleaseConfirmError>;
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum UpInsertion {
        Accepted,
        Refused,
        Uncertain,
    }

    #[derive(Debug)]
    pub(crate) enum UpObservation<E> {
        /// Qualified delivery of the exact original Down and this accepted Up, in order.
        Matched,
        Absent,
        Mismatched,
        Indeterminate(E),
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum ReleaseRefusal {
        OwnerIneligible,
        Abandoned,
        DrainInterrupted,
        ObservationInterrupted,
        DeliveryUnconfirmed,
        RegistrationUnsettled,
    }

    #[derive(Debug)]
    pub(crate) enum TrialRelease<E> {
        Refused(ReleaseRefusal),
        NoEffectOwed,
        Released,
        AttemptFailed(KeyCleanupError<E>),
        SettlementFailed(KeyReleaseConfirmError),
    }

    struct TrialReleaseRecord<E> {
        insertion: Cell<Option<UpInsertion>>,
        observation: OnceCell<UpObservation<E>>,
        terminal: OnceCell<TrialRelease<E>>,
    }

    #[must_use = "keep insertion, observation and release settlement separate"]
    pub(crate) struct TrialReleaseReceipt<E>(Rc<TrialReleaseRecord<E>>);

    impl<E> TrialReleaseReceipt<E> {
        pub(super) fn pair() -> (Self, TrialReleaseWrite<E>) {
            let record = Rc::new(TrialReleaseRecord {
                insertion: Cell::new(None),
                observation: OnceCell::new(),
                terminal: OnceCell::new(),
            });
            (
                Self(record.clone()),
                TrialReleaseWrite {
                    record,
                    interrupted: ReleaseRefusal::Abandoned,
                },
            )
        }

        pub(crate) fn insertion(&self) -> Option<UpInsertion> {
            self.0.insertion.get()
        }

        /// Raw collector outcome; it may be rejected by the post-collection fence.
        pub(crate) fn observation(&self) -> Option<&UpObservation<E>> {
            self.0.observation.get()
        }

        pub(crate) fn get(&self) -> Option<&TrialRelease<E>> {
            self.0.terminal.get()
        }
    }

    // The caller can read already-returned observations even after an unwind.
    pub(super) struct TrialReleaseWrite<E> {
        record: Rc<TrialReleaseRecord<E>>,
        interrupted: ReleaseRefusal,
    }

    impl<E> Drop for TrialReleaseWrite<E> {
        fn drop(&mut self) {
            let _ = self
                .record
                .terminal
                .set(TrialRelease::Refused(self.interrupted));
        }
    }

    #[must_use = "finish in the same owner turn or record abandoned custody"]
    pub(super) struct RetiredTrial<W: Window, A, E> {
        release: TrialReleaseWrite<E>,
        owner: RetiredWindow<W, A>,
        deadline: Instant,
    }

    impl<W: Window, A, E> RetiredTrial<W, A, E> {
        pub(super) fn finish(
            mut self,
            mut custody: impl TrialReleaseCustody<E>,
            mut sample: impl FnMut(&W) -> bool,
            mut up: impl FnMut(&W, Key) -> KeyUpAttempt<E>,
            mut observe: impl FnMut(&W, Key, Instant) -> UpObservation<E>,
        ) {
            let window = &self.owner.window;
            let receipt = self.owner.cleanup.trial().expect("trial owner receipt");
            let eligibility = &window.state().trial_eligibility;
            // Recheck the original owner, not just a live handle or last-good
            // desktop. Use the unchanged absolute owner cutoff, not a lease
            // extension (the lease may already have expired and retired).
            let current = || {
                eligibility.check(|| {
                    matches!(receipt.end(), Some(End::Driver))
                        && window.same_live()
                        && window.state().stop::<(), ()>(self.deadline).is_none()
                })
            };
            let mut qualified = || current() && eligibility.check(|| sample(window) && current());
            let result = 'release: {
                if !current() {
                    break 'release TrialRelease::Refused(ReleaseRefusal::OwnerIneligible);
                }
                if !matches!(receipt.unregister(), Some(Unregister::Attempted(Ok(())))) {
                    break 'release TrialRelease::Refused(ReleaseRefusal::RegistrationUnsettled);
                }
                self.release.interrupted = ReleaseRefusal::DrainInterrupted;
                let mut accepted = None;
                let attempt = custody.attempt(|key| {
                    // Exact confirmed Down only. No pump or await in the exclusive
                    // attempt; the recipient sample is bounded and snapshot-only.
                    if !qualified() {
                        return KeyUpAttempt::Vetoed;
                    }
                    let disposition = up(window, key);
                    self.release.record.insertion.set(match &disposition {
                        KeyUpAttempt::Accepted => {
                            accepted = Some(key);
                            Some(UpInsertion::Accepted)
                        }
                        KeyUpAttempt::Refused(_) => Some(UpInsertion::Refused),
                        KeyUpAttempt::Uncertain(_) => Some(UpInsertion::Uncertain),
                        KeyUpAttempt::Vetoed => None,
                    });
                    disposition
                });
                let pending = match attempt {
                    Ok(ReleaseAttempt::Pending(pending)) => pending,
                    Ok(ReleaseAttempt::Empty) => break 'release TrialRelease::NoEffectOwed,
                    Err(KeyCleanupError::Ineligible) => {
                        break 'release TrialRelease::Refused(ReleaseRefusal::OwnerIneligible);
                    }
                    Err(error) => break 'release TrialRelease::AttemptFailed(error),
                };
                let key = accepted.expect("pending requires unequivocal accepted up");
                // No listener, dispatch or registration borrow survives here.
                // A future collector may reenter window delivery, not the retired
                // driver. Bound it to this key, same HWND and original cutoff.
                self.release.interrupted = ReleaseRefusal::ObservationInterrupted;
                if !qualified() {
                    break 'release TrialRelease::Refused(ReleaseRefusal::OwnerIneligible);
                }
                let evidence = observe(window, key, self.deadline);
                let matched = matches!(evidence, UpObservation::Matched);
                let _ = self.release.record.observation.set(evidence);
                if !qualified() {
                    break 'release TrialRelease::Refused(ReleaseRefusal::OwnerIneligible);
                }
                if !matched {
                    break 'release TrialRelease::Refused(ReleaseRefusal::DeliveryUnconfirmed);
                }
                // Only this branch reborrows the listener. It cannot pump, invoke
                // a callback, renew a lease or clear a different admission.
                match custody.settle(QualifiedKeyRelease(pending)) {
                    Ok(()) => TrialRelease::Released,
                    Err(error) => TrialRelease::SettlementFailed(error),
                }
            };
            let _ = self.release.record.terminal.set(result);
            self.owner.finish();
        }
    }

    pub(super) async fn own_trial<W, D, R, E>(
        window: W,
        deadline: Instant,
        attach: impl FnOnce(&W) -> Result<(W::Route, D, R), R::Error>,
        cleanup: TrialOwnerReceipt<W::Error, R::Error>,
        release: TrialReleaseWrite<E>,
        announce_ready: impl FnOnce() -> Result<(), ReadyFailure>,
    ) -> RetiredTrial<W, R::Error, E>
    where
        W: Window,
        R: Receipt,
        D: Future<Output = SessionEnd<Unregistration<R::Error>, ()>>,
    {
        let (owner, _, _) = drive_owner(
            window,
            deadline,
            attach,
            OwnerCleanup::Trial(cleanup),
            announce_ready,
            None,
        )
        .await;
        RetiredTrial {
            release,
            owner,
            deadline,
        }
    }
}

#[derive(Clone, Copy)]
struct TapStroke {
    scan: u16,
    up: bool,
    marker: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TapEvidence {
    Refused,
    Attempted {
        inserted: u32,
        delivery: Option<key_receipts::Verdict>,
    },
}

impl TapEvidence {
    fn delivered(self) -> bool {
        matches!(
            self,
            Self::Attempted {
                inserted: 2,
                delivery: Some(key_receipts::Verdict::Matched)
            }
        )
    }
}

#[derive(Default)]
struct TapTurn(Cell<bool>);

impl TapTurn {
    fn attempt(
        &self,
        marker: usize,
        cutoff: Instant,
        eligible: impl FnOnce() -> bool,
        authorize: impl FnOnce() -> Result<(), SessionFailure>,
        insert: impl FnOnce([TapStroke; 2]) -> u32,
        collect: impl FnOnce() -> key_receipts::Verdict,
    ) -> Result<TapEvidence, SessionFailure> {
        if self.0.replace(true) || marker == 0 {
            return Ok(TapEvidence::Refused);
        }
        if Instant::now() >= cutoff {
            authorize()?;
            return Ok(TapEvidence::Refused);
        }
        let strokes = [
            TapStroke {
                scan: 0x2a,
                up: false,
                marker,
            },
            TapStroke {
                scan: 0x2a,
                up: true,
                marker,
            },
        ];
        let approved = eligible();
        // No dispatch, await, or further native snapshot after the transport
        // fence. A previously observed close/stop is not a recipient refusal.
        authorize()?;
        if !approved {
            return Ok(TapEvidence::Refused);
        }
        if Instant::now() >= cutoff {
            return Err(SessionFailure::Timeout);
        }
        let inserted = insert(strokes);
        // Partial/zero/invalid counts are not a pair. Never send another Up,
        // call the collector or infer continued release eligibility from them.
        let delivery = (inserted == 2).then(|| {
            if Instant::now() >= cutoff {
                key_receipts::Verdict::Absent
            } else {
                collect()
            }
        });
        Ok(TapEvidence::Attempted { inserted, delivery })
    }
}

fn tap_preflight(
    quiet: impl FnOnce() -> bool,
    preheld_clear: impl FnOnce() -> bool,
    same_desktop_and_recipient: impl FnOnce() -> bool,
) -> bool {
    // Even an empty Peek can dispatch sent callbacks. Only requalify after
    // that turn: desktop and exact recipient must still agree after sampling
    // the physical key. These are snapshots, not OS-atomic with insertion.
    quiet() && preheld_clear() && same_desktop_and_recipient()
}

// PM_QS dispatch can itself deliver sent callbacks. Only observing an empty
// relevant queue *and* surviving its callbacks is positive. Hitting the cap
// is not equivalent to observing no pending lifecycle message.
fn tap_dispatch_quiet<E>(
    mut dispatch: impl FnMut() -> Result<bool, E>,
    live: impl Fn() -> bool,
) -> bool {
    for _ in 0..MESSAGES_PER_TURN {
        if !live() {
            return false;
        }
        match dispatch() {
            Ok(true) => (),
            Ok(false) => return live(),
            Err(_) => return false,
        }
    }
    false
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TapCleanup {
    nc_destroy: bool,
    fault: Option<Fault>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum TapOwnerAcquire {
    #[default]
    NotObserved,
    Prepared,
    DriverPolled,
}

trait TapWindow: Window {
    // The returned read-only witness outlives native owner teardown.
    fn observe_cleanup(&self) -> impl FnOnce() -> TapCleanup + 'static;
}

async fn own_tap<W, D, R>(
    window: W,
    deadline: Instant,
    attach: impl FnOnce(&W) -> Result<(W::Route, D, R), R::Error>,
    owner: trial::TrialOwnerReceipt<W::Error, R::Error>,
    ready: impl FnOnce() -> Result<(), ReadyFailure>,
    tap_acquire: &Cell<TapOwnerAcquire>,
) -> (Option<Result<(), SessionFailure>>, TapCleanup)
where
    W: TapWindow,
    R: Receipt,
    D: Future<Output = SessionEnd<Unregistration<R::Error>, Result<(), SessionFailure>>>,
{
    let observe = window.observe_cleanup();
    let (mut retired, _, result) = drive_owner(
        window,
        deadline,
        attach,
        OwnerCleanup::Trial(owner),
        ready,
        Some(tap_acquire),
    )
    .await;
    retired.finish();
    drop(retired);
    (result, observe())
}

fn tap_pass<W, A>(
    receipts: &trial::TrialOwnerReceipt<W, A>,
    evidence: Option<TapEvidence>,
    drive: &Option<Result<(), SessionFailure>>,
    admission_retired: Option<bool>,
    idle: &Result<(), SessionFailure>,
    cleanup: Option<TapCleanup>,
) -> bool {
    evidence.is_some_and(TapEvidence::delivered)
        && matches!(drive, Some(Ok(())))
        && admission_retired == Some(true)
        && idle.is_ok()
        && cleanup
            == Some(TapCleanup {
                nc_destroy: true,
                fault: None,
            })
        && matches!(receipts.end(), Some(End::Driver))
        && matches!(receipts.unregister(), Some(Unregister::Attempted(Ok(()))))
        && matches!(receipts.destroy(), Some(Destroy::Attempted(Ok(()))))
        && matches!(receipts.class(), Some(Some(Ok(()))))
}

fn tap_terminal(
    receipts: &trial::TrialOwnerReceipt<impl std::fmt::Debug, impl std::fmt::Debug>,
    batch: Option<TapEvidence>,
    driver: &Option<Result<(), SessionFailure>>,
    admission_retired: Option<bool>,
    endpoint_idle: &Result<(), SessionFailure>,
    cleanup: Option<TapCleanup>,
) -> (bool, String) {
    let pass = tap_pass(
        receipts,
        batch,
        driver,
        admission_retired,
        endpoint_idle,
        cleanup,
    );
    let line = format!(
        "shift_tap result={} batch={batch:?} admission_retired={admission_retired:?} driver={driver:?} owner={:?} unregister={:?} destroy={:?} class={:?} endpoint_idle={endpoint_idle:?} cleanup={cleanup:?}",
        if pass { "PASS" } else { "FAIL" },
        receipts.end(),
        receipts.unregister(),
        receipts.destroy(),
        receipts.class(),
    );
    (pass, line)
}

fn tap_acquire_failure(
    pass: bool,
    trace: Option<(TapOwnerAcquire, ShiftTapHostAcquire)>,
) -> Option<String> {
    (!pass).then(|| match trace {
        Some((owner, net)) => {
            format!("union_tap_host_acquire_v1 owner_progress={owner:?} net_progress={net:?}")
        }
        None => "union_tap_host_acquire_v1 acquire_trace=unavailable".into(),
    })
}

fn contain_callback<T>(call: impl FnOnce() -> T, failed: impl FnOnce()) -> Option<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(call)) {
        Ok(value) => Some(value),
        Err(payload) => {
            // A user-defined panic payload can itself panic when dropped.
            std::mem::forget(payload);
            failed();
            None
        }
    }
}

#[cfg(all(windows, target_arch = "aarch64"))]
pub(super) mod native {
    use super::key_receipts::{
        Collector, Fields, PairedDelivery, Peek, ProvenanceRejection, ReceiptQueue, Rejection,
        Verdict, collect_from_queue,
    };
    use super::*;
    use crate::{
        host_lifecycle::{
            ObservedStop,
            native::{
                WindowEvents, attach_guarded, attach_shift_tap,
                key_trial::{TrialDesktop, TrialOwnerChecks, attach_key_trial},
            },
        },
        windows_lifecycle::{Retirement, native::Failure},
    };
    use std::io::Write as _;
    use tokio::runtime::{Handle, RuntimeFlavor};
    use union_core::lease::Key;
    use union_net::{
        HostConnection, KeyDownEffect, KeyTrialReceipt, SessionListener, ShiftTapListener,
    };
    use windows::{
        Win32::{
            Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
            System::{
                LibraryLoader::GetModuleHandleW,
                Performance::QueryPerformanceCounter,
                Threading::{GetCurrentProcessId, GetCurrentThreadId},
            },
            UI::{
                Input::{
                    GetCurrentInputMessageSource, IMDT_KEYBOARD, IMO_INJECTED,
                    INPUT_MESSAGE_SOURCE,
                    KeyboardAndMouse::{
                        GetActiveWindow, GetAsyncKeyState, GetFocus, INPUT, INPUT_0,
                        INPUT_KEYBOARD, IsWindowEnabled, KEYBDINPUT, KEYEVENTF_KEYUP,
                        KEYEVENTF_SCANCODE, SendInput, VK_LSHIFT,
                    },
                },
                WindowsAndMessaging::{
                    CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow,
                    DispatchMessageW, GetForegroundWindow, GetMessageExtraInfo,
                    GetWindowThreadProcessId, ISMEX_NOSEND, InSendMessageEx, IsWindowVisible, MSG,
                    PM_QS_INPUT, PM_QS_PAINT, PM_QS_POSTMESSAGE, PM_QS_SENDMESSAGE, PM_REMOVE,
                    PeekMessageW, RegisterClassW, SC_CLOSE, SWP_NOACTIVATE, SWP_NOMOVE,
                    SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetWindowPos,
                    UnregisterClassW, WA_INACTIVE, WINDOW_EX_STYLE, WM_ACTIVATE, WM_ACTIVATEAPP,
                    WM_CLOSE, WM_DESTROY, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_NCCREATE,
                    WM_NCDESTROY, WM_POWERBROADCAST, WM_QUIT, WM_SYSCOMMAND, WM_SYSKEYDOWN,
                    WM_SYSKEYUP, WM_TIMER, WM_WTSSESSION_CHANGE, WNDCLASSW, WS_CAPTION,
                    WS_OVERLAPPED, WS_SYSMENU,
                },
            },
        },
        core::{Error, PCWSTR, w},
    };

    const CLASS: PCWSTR = w!("Union.B5.HostWindow");

    #[derive(Debug)]
    #[allow(
        dead_code,
        reason = "preserve native errors internally without serializing them"
    )]
    pub(crate) enum WinFailure {
        Runtime,
        OwnerBusy,
        Module(Error),
        RegisterClass(Error),
        Create(Error),
        Quit,
        UnexpectedMessage,
        WindowLost,
        Destroy(Error),
        UnregisterClass(Error),
        TrialConfiguration,
        Counter(Error),
        Show(Error),
        ReceiptCutoff,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Identity {
        Idle,
        Creating,
        Live(HWND),
        Destroying(HWND),
        Gone,
    }

    struct Callbacks {
        identity: Cell<Identity>,
        dispatch: Dispatch<WindowEvents>,
        receipts: OnceCell<Collector>,
        trial_ready: Cell<bool>,
        owned_nc_destroy: Cell<bool>,
    }

    thread_local! {
        // A private class, one create in flight on this thread. No HWND
        // userdata pointer to dangle if final native destruction fails.
        static ACTIVE: RefCell<Option<Rc<Callbacks>>> = const { RefCell::new(None) };
    }

    // WinUser.h:91 (WNDPROC); WindowsAndMessaging 0.61.3:475
    // (DefWindowProcW, WinUser.h:4162). No default WM_CLOSE handling:
    // DefWindowProc would destroy the HWND before session retirement.
    unsafe extern "system" fn wndproc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        contain_callback(
            || {
                let state = ACTIVE.with(|slot| slot.borrow().clone());
                // First entry only, before default handling or callback-capable
                // work. No RefCell borrow survives a source query or dispatch.
                if let Some(state) = state.as_ref()
                    && let Some(receipts) = state.receipts.get()
                {
                    let at = message_fields(hwnd, message, wparam, lparam);
                    let live_owner = state.identity.get() == Identity::Live(hwnd)
                        && !state.dispatch.liveness.lost();
                    if let Some(result) = receipts.forward_default_query(at, live_owner, || {
                        // SAFETY: the OS supplied these original WndProc arguments.
                        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
                    }) {
                        return result;
                    }
                    if receipts.enter(at) {
                        let mut source = INPUT_MESSAGE_SOURCE::default();
                        // WinUser.h:4256,16118; windows 0.61.3 Input:26.
                        // Positive keyboard provenance rejects same-thread sends
                        // too; the marker is correlation, not sender authority.
                        let sourced = if unsafe { InSendMessageEx(None) } != ISMEX_NOSEND {
                            Err(ProvenanceRejection::Sent)
                        } else if unsafe { GetCurrentInputMessageSource(&mut source) }.is_err() {
                            Err(ProvenanceRejection::Unavailable)
                        } else if source.deviceType != IMDT_KEYBOARD {
                            Err(ProvenanceRejection::NotKeyboard)
                        } else if source.originId != IMO_INJECTED {
                            Err(ProvenanceRejection::WrongOrigin)
                        } else {
                            Ok(())
                        };
                        let marker = if sourced.is_ok() {
                            unsafe { GetMessageExtraInfo() }.0 as usize
                        } else {
                            0
                        };
                        receipts.sourced(at, sourced, marker);
                    }
                }
                if message == WM_NCCREATE {
                    let Some(state) = state.as_ref() else {
                        return LRESULT(0);
                    };
                    if state.identity.get() != Identity::Creating {
                        return LRESULT(0);
                    }
                    // This is the first nonclient create for our private
                    // class. Match it against the returned HWND before attach.
                    state.identity.set(Identity::Live(hwnd));
                }
                if let Some(state) = state {
                    let id = state.identity.get();
                    if id == Identity::Live(hwnd) || id == Identity::Destroying(hwnd) {
                        match message {
                            WM_KILLFOCUS | WM_ACTIVATE | WM_ACTIVATEAPP
                                if state.trial_ready.get() =>
                            {
                                if message == WM_KILLFOCUS
                                    || (message == WM_ACTIVATE
                                        && wparam.0 as u16 == WA_INACTIVE as u16)
                                    || (message == WM_ACTIVATEAPP && wparam.0 == 0)
                                {
                                    state.dispatch.trial_eligibility.veto();
                                }
                            }
                            WM_CLOSE => state.dispatch.mark_closed(),
                            WM_SYSCOMMAND
                                if state.receipts.get().is_some()
                                    && wparam.0 & 0xfff0 == SC_CLOSE as usize =>
                            {
                                state.dispatch.mark_closed()
                            }
                            WM_WTSSESSION_CHANGE | WM_POWERBROADCAST => {
                                state.dispatch.observe(|route| {
                                    route.observe(
                                        hwnd,
                                        message,
                                        wparam,
                                        lparam,
                                        &state.dispatch.trial_eligibility,
                                    )
                                });
                            }
                            WM_DESTROY | WM_NCDESTROY => {
                                if id != Identity::Destroying(hwnd) {
                                    state.dispatch.window_lost();
                                }
                                if message == WM_NCDESTROY {
                                    if id == Identity::Destroying(hwnd) {
                                        state.owned_nc_destroy.set(true);
                                    }
                                    state.identity.set(Identity::Gone);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                match message {
                    // Neither owner enters a system-menu, moving or sizing
                    // loop. The trial's close command is latched above.
                    WM_CLOSE | WM_WTSSESSION_CHANGE | WM_SYSCOMMAND => LRESULT(0),
                    WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP
                        if ACTIVE.with(|slot| {
                            slot.borrow()
                                .as_ref()
                                .is_some_and(|s| s.receipts.get().is_some())
                        }) =>
                    {
                        LRESULT(0)
                    }
                    WM_POWERBROADCAST => LRESULT(1),
                    // SAFETY: the OS supplied these original WndProc arguments.
                    _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
                }
            },
            || {
                // Non-panicking latch even when the lookup itself failed. No
                // fallback dispatch, driver poll, cancellation, or destruction.
                let _ = ACTIVE.try_with(|slot| {
                    if let Ok(slot) = slot.try_borrow()
                        && let Some(state) = slot.as_ref()
                    {
                        if let Some(receipts) = state.receipts.get() {
                            receipts.callback_unwound();
                        }
                        state.dispatch.fail(Fault::Callback);
                    }
                });
            },
        )
        .unwrap_or(LRESULT(0))
    }

    struct NativeWindow {
        state: Rc<Callbacks>,
        class: Option<(HINSTANCE, u16)>,
        hwnd: Option<HWND>,
        trial_key: Option<Key>,
        paired_delivery: Option<Rc<PairedDelivery>>,
    }

    impl NativeWindow {
        fn idle() -> Self {
            Self {
                state: Rc::new(Callbacks {
                    identity: Cell::new(Identity::Idle),
                    dispatch: Dispatch::default(),
                    receipts: OnceCell::new(),
                    trial_ready: Cell::new(false),
                    owned_nc_destroy: Cell::new(false),
                }),
                class: None,
                hwnd: None,
                trial_key: None,
                paired_delivery: None,
            }
        }

        fn is_live(&self, hwnd: HWND) -> bool {
            self.state.identity.get() == Identity::Live(hwnd) && !self.state().liveness.lost()
        }

        fn trial(key: Key) -> Self {
            let mut window = Self::idle();
            window.trial_key = Some(key);
            window
        }

        fn recipient(&self) -> bool {
            self.hwnd
                .is_some_and(|hwnd| current_recipient(&self.state, hwnd))
        }

        fn collect<E>(&self, key: Key, cutoff: Instant) -> trial::UpObservation<E> {
            let current = || {
                self.same_live()
                    && self.recipient()
                    && self
                        .state()
                        .trial_eligibility
                        .check(|| self.state().stop::<(), ()>(cutoff).is_none())
            };
            match collect_receipts(
                &self.state,
                self.hwnd,
                self.trial_key == Some(key),
                current,
                None,
            ) {
                Verdict::Matched => trial::UpObservation::Matched,
                Verdict::Absent => trial::UpObservation::Absent,
                Verdict::Mismatched => trial::UpObservation::Mismatched,
            }
        }
    }

    fn collect_receipts(
        owner: &Callbacks,
        hwnd: Option<HWND>,
        matching_key: bool,
        current: impl Fn() -> bool,
        paired_delivery: Option<&PairedDelivery>,
    ) -> Verdict {
        struct Queue(HWND);
        impl ReceiptQueue for Queue {
            type Message = MSG;

            fn peek(&mut self, kind: Peek, msg: &mut MSG) -> bool {
                let flags = match kind {
                    Peek::Control => PM_REMOVE | PM_QS_POSTMESSAGE | PM_QS_SENDMESSAGE,
                    Peek::Input => PM_REMOVE | PM_QS_INPUT,
                };
                // Same owned HWND filter and valid MSG output as the driver.
                unsafe { PeekMessageW(msg, Some(self.0), 0, 0, flags) }.as_bool()
            }
            fn owner_matches(&self, msg: &MSG) -> bool {
                msg.hwnd == self.0
            }
            fn fields(&self, msg: &MSG) -> Fields {
                message_fields(msg.hwnd, msg.message, msg.wParam, msg.lParam)
            }
            fn dispatch(&mut self, msg: &MSG) {
                // Exact immutable input-only MSG. No Rust borrow guards are held.
                unsafe { DispatchMessageW(msg) };
            }
        }
        collect_from_queue(
            owner.receipts.get(),
            hwnd.map(Queue),
            matching_key,
            current,
            paired_delivery,
        )
    }

    fn message_fields(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> Fields {
        Fields {
            owner: hwnd.0 as usize,
            message,
            wparam: wp.0,
            lparam: lp.0,
        }
    }

    fn current_recipient(owner: &Rc<Callbacks>, hwnd: HWND) -> bool {
        // Snapshot only: no focus force or reservation of the global input target.
        let same = ACTIVE.with(|slot| slot.borrow().as_ref().is_some_and(|s| Rc::ptr_eq(s, owner)));
        if !same
            || owner.identity.get() != Identity::Live(hwnd)
            || owner.dispatch.liveness.lost()
            || owner.receipts.get().is_none()
        {
            return false;
        }
        let mut process = 0;
        // WinUser.h:4849,5909,5915,7254,8619,10378; generated declarations inspected.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut process)) == GetCurrentThreadId()
                && process == GetCurrentProcessId()
                && IsWindowVisible(hwnd).as_bool()
                && IsWindowEnabled(hwnd).as_bool()
                && GetActiveWindow() == hwnd
                && GetFocus() == hwnd
                && GetForegroundWindow() == hwnd
        }
    }

    fn current_driver_window(owner: &Rc<Callbacks>, hwnd: HWND) -> bool {
        let same_owner = ACTIVE.with(|slot| {
            slot.borrow()
                .as_ref()
                .is_some_and(|active| Rc::ptr_eq(active, owner))
        });
        same_owner
            && owner.identity.get() == Identity::Live(hwnd)
            && !owner.dispatch.liveness.lost()
            && !owner.dispatch.retired.get()
    }

    fn current_driver_owner(owner: &Rc<Callbacks>, hwnd: HWND, deadline: Instant) -> bool {
        current_driver_window(owner, hwnd) && owner.dispatch.stop::<(), ()>(deadline).is_none()
    }

    impl Drop for NativeWindow {
        fn drop(&mut self) {
            ACTIVE.with(|slot| {
                let mut slot = slot.borrow_mut();
                if slot
                    .as_ref()
                    .is_some_and(|state| Rc::ptr_eq(state, &self.state))
                {
                    slot.take();
                }
            });
        }
    }

    fn class_atom(atom: u16) -> PCWSTR {
        // Win32's MAKEINTATOM: pass the atom in the low word, not a string.
        PCWSTR(usize::from(atom) as *const u16)
    }

    impl TapWindow for NativeWindow {
        fn observe_cleanup(&self) -> impl FnOnce() -> TapCleanup + 'static {
            let state = self.state.clone();
            move || TapCleanup {
                nc_destroy: state.owned_nc_destroy.get(),
                fault: state.dispatch.fault.get(),
            }
        }
    }

    impl Window for NativeWindow {
        type Route = WindowEvents;
        type Error = WinFailure;

        fn state(&self) -> &Dispatch<Self::Route> {
            &self.state.dispatch
        }

        fn same_live(&self) -> bool {
            self.hwnd.is_some_and(|hwnd| self.is_live(hwnd))
                && self.class.is_some()
                && ACTIVE.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .is_some_and(|active| Rc::ptr_eq(active, &self.state))
                })
        }

        fn prepared(&self) -> bool {
            if self.trial_key.is_none() {
                return true;
            }
            if self.state.trial_ready.get() {
                return true;
            }
            // Before the first driver poll only: let the operator select this
            // ordinary window naturally. No authority or deadline is extended.
            if self.recipient() {
                self.state.trial_ready.set(true);
                true
            } else {
                false
            }
        }

        fn create(&mut self) -> Result<(), WinFailure> {
            if let Some(key) = self.trial_key {
                if key
                    != (Key {
                        scan: 0x2a,
                        extended: false,
                    })
                {
                    return Err(WinFailure::TrialConfiguration);
                }
                let mut counter = 0;
                // Run-specific diagnostic correlation, not an authentication token.
                unsafe { QueryPerformanceCounter(&mut counter) }.map_err(WinFailure::Counter)?;
                let marker = ((counter as usize).rotate_left(17)
                    ^ unsafe { GetCurrentProcessId() } as usize)
                    | 1;
                self.state
                    .receipts
                    .set(match &self.paired_delivery {
                        Some(delivery) => Collector::paired(marker, delivery.clone()),
                        None => Collector::new(marker),
                    })
                    .map_err(|_| WinFailure::TrialConfiguration)?;
            }
            if !Handle::try_current()
                .is_ok_and(|handle| handle.runtime_flavor() == RuntimeFlavor::CurrentThread)
            {
                return Err(WinFailure::Runtime);
            }
            ACTIVE.with(|slot| {
                let mut slot = slot.borrow_mut();
                if slot.is_some() {
                    return Err(WinFailure::OwnerBusy);
                }
                *slot = Some(self.state.clone());
                Ok(())
            })?;
            // LibraryLoader 0.61.3:224 / libloaderapi.h:245. A null name
            // borrows the executable module; it isn't freed by this owner.
            // SAFETY: null is the documented executable-module selector.
            let module = unsafe { GetModuleHandleW(PCWSTR::null()) }.map_err(WinFailure::Module)?;
            let instance = HINSTANCE(module.0);
            let class = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: instance,
                lpszClassName: CLASS,
                ..Default::default()
            };
            // WindowsAndMessaging 0.61.3:1921 / WinUser.h:4302.
            // SAFETY: complete local class, static name and system callback.
            let atom = unsafe { RegisterClassW(&class) };
            if atom == 0 {
                return Err(WinFailure::RegisterClass(Error::from_win32()));
            }
            self.class = Some((instance, atom));
            self.state.identity.set(Identity::Creating);
            // WindowsAndMessaging 0.61.3:430 / WinUser.h:4445. Creation
            // synchronously enters WndProc. Ordinary owners remain hidden;
            // only the trial gets dimensions/caption and a no-activate show.
            // SAFETY: the matching class is owned here, and callbacks see the
            // reserved owner-thread slot without a Rust borrow across FFI.
            let hwnd = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class_atom(atom),
                    if self.trial_key.is_some() {
                        w!("Union Left Shift trial - select this window")
                    } else {
                        CLASS
                    },
                    if self.trial_key.is_some() {
                        WS_CAPTION | WS_SYSMENU
                    } else {
                        WS_OVERLAPPED
                    },
                    if self.trial_key.is_some() {
                        CW_USEDEFAULT
                    } else {
                        0
                    },
                    if self.trial_key.is_some() {
                        CW_USEDEFAULT
                    } else {
                        0
                    },
                    if self.trial_key.is_some() { 460 } else { 0 },
                    if self.trial_key.is_some() { 160 } else { 0 },
                    None,
                    None,
                    Some(instance),
                    None,
                )
            }
            .map_err(WinFailure::Create)?;
            self.hwnd = Some(hwnd);
            if !self.is_live(hwnd) {
                self.state().window_lost();
                return Err(WinFailure::WindowLost);
            }
            if let Some(receipts) = self.state.receipts.get() {
                receipts.bind(hwnd.0 as usize);
                // WinUser.h:4753 / generated WindowsAndMessaging:2279.
                // Show only. The operator must choose focus; never activate.
                unsafe {
                    SetWindowPos(
                        hwnd,
                        None,
                        0,
                        0,
                        0,
                        0,
                        SWP_SHOWWINDOW
                            | SWP_NOACTIVATE
                            | SWP_NOMOVE
                            | SWP_NOSIZE
                            | SWP_NOZORDER
                            | SWP_NOOWNERZORDER,
                    )
                }
                .map_err(WinFailure::Show)?;
            }
            Ok(())
        }

        fn defer_driver_after_full_batch(&self) -> bool {
            self.paired_delivery.is_some()
        }

        fn dispatch_one(&self, deadline: Instant) -> Result<bool, WinFailure> {
            let hwnd = self.hwnd.ok_or(WinFailure::WindowLost)?;
            // Only the paired owner handles ordinary input while waiting.
            // Keep the dormant local key trial's original ready-time filter.
            let scope = if self.paired_delivery.is_some() {
                OwnedPump::Ordinary
            } else {
                OwnedPump::TrialPreflight
            };
            dispatch_owned(&self.state, hwnd, deadline, scope)
        }

        fn destroy(&mut self) -> Destroy<WinFailure> {
            let Some(hwnd) = self.hwnd.take() else {
                return Destroy::NotCreated;
            };
            if !self.is_live(hwnd) {
                return Destroy::SkippedWindowLost;
            }
            self.state.identity.set(Identity::Destroying(hwnd));
            // WindowsAndMessaging 0.61.3:534 / WinUser.h:4514. Only the
            // creating thread may destroy it; WM_NCDESTROY ends identity.
            // SAFETY: still our exact HWND; driver is gone, receipt checked.
            let result = unsafe { DestroyWindow(hwnd) }.map_err(WinFailure::Destroy);
            if result.is_ok() && self.state.identity.get() != Identity::Gone {
                self.state().fail(Fault::WindowLost);
            }
            Destroy::Attempted(result)
        }

        fn unregister_class(&mut self) -> Option<Result<(), WinFailure>> {
            let (instance, atom) = self.class.take()?;
            // WindowsAndMessaging 0.61.3:2425 / WinUser.h:4319. Match the
            // owned class exactly; preserve failure even if destroy failed.
            // SAFETY: this is our successful registration and sole attempt.
            Some(
                unsafe { UnregisterClassW(class_atom(atom), Some(instance)) }
                    .map_err(WinFailure::UnregisterClass),
            )
        }
    }

    enum OwnedPump {
        Ordinary,
        TrialPreflight,
    }

    fn dispatch_owned(
        owner: &Callbacks,
        hwnd: HWND,
        deadline: Instant,
        scope: OwnedPump,
    ) -> Result<bool, WinFailure> {
        let mut msg = MSG::default();
        if owner.identity.get() != Identity::Live(hwnd) || owner.dispatch.liveness.lost() {
            return Err(WinFailure::WindowLost);
        }
        // WindowsAndMessaging 0.61.3:1842 / WinUser.h:3524,3543.
        // Peek can dispatch sent messages even when it returns false.
        // SAFETY: valid MSG output, and this task still owns this HWND.
        // A focus latch is not the start of the paired tap. Its waiting
        // owner can dispatch ordinary messages even after it latches focus.
        // The trial preflights keep their control-only filter once ready;
        // the verified Down/Up collector still owns the post-insertion read.
        let flags = if matches!(scope, OwnedPump::TrialPreflight) && owner.trial_ready.get() {
            PM_REMOVE | PM_QS_POSTMESSAGE | PM_QS_SENDMESSAGE | PM_QS_PAINT
        } else {
            PM_REMOVE
        };
        let available = unsafe { PeekMessageW(&mut msg, Some(hwnd), 0, 0, flags) }.as_bool();
        if !available {
            return Ok(false);
        }
        if msg.message == WM_QUIT {
            return Err(WinFailure::Quit);
        }
        if owner.identity.get() != Identity::Live(hwnd) || owner.dispatch.liveness.lost() {
            return Err(WinFailure::WindowLost);
        }
        if owner.dispatch.stop::<(), ()>(deadline).is_some() {
            return Ok(false);
        }
        // The HWND filter also includes children (none are owned here).
        // A timer callback would bypass WndProc; this owner sets no timers.
        if msg.hwnd != hwnd || (msg.message == WM_TIMER && msg.lParam.0 != 0) {
            return Err(WinFailure::UnexpectedMessage);
        }
        // WindowsAndMessaging 0.61.3:575 / WinUser.h:3468. The result
        // is message-specific, not status; WndProc latches any fault.
        // SAFETY: dequeued message for the still-owned exact window only.
        unsafe { DispatchMessageW(&msg) };
        Ok(true)
    }

    // Only this function crosses the trial's native effect boundary. WinUser.h
    // and windows 0.61.3 take a slice and the size of one INPUT. SendInput
    // serializes the records but is neither all-or-nothing nor HWND-targeted.
    fn shift_not_preheld() -> bool {
        // WinUser.h and Windows 0.61.3: high bit means already held. A zero
        // does not independently establish desktop or recipient eligibility.
        unsafe { GetAsyncKeyState(i32::from(VK_LSHIFT.0)) >= 0 }
    }

    fn insert_tap(strokes: [TapStroke; 2]) -> u32 {
        let batch = strokes.map(|stroke| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wScan: stroke.scan,
                    dwFlags: KEYEVENTF_SCANCODE
                        | if stroke.up {
                            KEYEVENTF_KEYUP
                        } else {
                            Default::default()
                        },
                    dwExtraInfo: stroke.marker,
                    ..Default::default()
                },
            },
        });
        // SAFETY: exactly two initialized keyboard records; call is synchronous
        // on the owning thread, with no pump/await/cleanup between records.
        unsafe { SendInput(&batch, std::mem::size_of::<INPUT>() as i32) }
    }

    /// Run once on the Windows ARM64 main thread after explicit enrollment and
    /// topology opt-in. Accept before creating the recipient. All cleanup is
    /// observed separately; a normal close cannot stand for guest evidence.
    pub(crate) async fn run_shift_tap(mut listener: ShiftTapListener) -> bool {
        use union_core::lease::Key;
        const KEY: Key = Key {
            scan: 0x2a,
            extended: false,
        };
        let (receipt, owner) = trial::TrialOwnerReceipt::pair();
        let attempt = Rc::new(Cell::new(None));
        let delivery = Rc::new(PairedDelivery::default());
        let owner_acquire = Cell::default();
        let mut net_acquire = ShiftTapHostAcquire::default();
        let (result, cleanup) = match listener.accept().await {
            Err(error) => (Some(Err(error)), None),
            Ok(connection) => {
                let deadline = Instant::now() + Duration::from_secs(14);
                let mut window = NativeWindow::trial(KEY);
                window.paired_delivery = Some(delivery.clone());
                let observed_delivery = delivery.clone();
                let desktop = Rc::new(TrialDesktop::new(window.state().trial_eligibility.clone()));
                let effect = attempt.clone();
                let observation = owner.clone();
                let net_trace = &mut net_acquire;
                let (result, cleanup) =
                    own_tap(
                        window,
                        deadline,
                        move |window| {
                            let hwnd = window.hwnd.expect("created exact recipient");
                            let liveness = window.state().liveness.clone();
                            let callbacks = window.state.clone();
                            let current = callbacks.clone();
                            let ending = callbacks.clone();
                            let checking = callbacks.clone();
                            let reading = desktop.clone();
                            let marker = callbacks
                                .receipts
                                .get()
                                .expect("collector prepared")
                                .marker();
                            let checks = TrialOwnerChecks {
                                eligibility: callbacks.dispatch.trial_eligibility.clone(),
                                current: move || current_driver_window(&current, hwnd),
                                // Do not turn the owner's clock into a notification
                                // stop. The fence has both original time bounds.
                                ended: move || {
                                    ending.dispatch.closed.get()
                                        || ending.dispatch.fault.get().is_some()
                                },
                            };
                            let sample = move |cutoff| {
                                let live = || {
                                    current_driver_owner(&checking, hwnd, cutoff)
                                        && checking.dispatch.trial_eligibility.check(|| true)
                                };
                                // Run ordinary dispatch to a positively quiet turn,
                                // even when the owner's previous batch hit its cap.
                                tap_preflight(
                                    || {
                                        tap_dispatch_quiet(
                                            || {
                                                dispatch_owned(
                                                    &checking,
                                                    hwnd,
                                                    cutoff,
                                                    OwnedPump::TrialPreflight,
                                                )
                                            },
                                            live,
                                        )
                                    },
                                    shift_not_preheld,
                                    || desktop.observe(|| current_recipient(&checking, hwnd)),
                                ) && live()
                            };
                            let tap =
                            move |cutoff, authorize: &dyn Fn() -> Result<(), SessionFailure>| {
                                let turn = TapTurn::default();
                                let current = || {
                                    current_driver_owner(&callbacks, hwnd, cutoff)
                                        && callbacks
                                            .dispatch
                                            .trial_eligibility
                                            .check(|| current_recipient(&callbacks, hwnd))
                                };
                                let evidence = turn.attempt(
                                    marker,
                                    cutoff,
                                    || {
                                        tap_preflight(
                                            || {
                                                tap_dispatch_quiet(
                                                    || {
                                                        dispatch_owned(
                                                            &callbacks,
                                                            hwnd,
                                                            cutoff,
                                                            OwnedPump::TrialPreflight,
                                                        )
                                                    },
                                                    || {
                                                        current_driver_owner(
                                                            &callbacks, hwnd, cutoff,
                                                        ) && !callbacks
                                                            .dispatch
                                                            .trial_eligibility
                                                            .vetoed()
                                                    },
                                                )
                                            },
                                            shift_not_preheld,
                                            || reading.recheck(current),
                                        )
                                    },
                                    authorize,
                                    |batch| {
                                        let inserted = insert_tap(batch);
                                        effect.set(Some(TapEvidence::Attempted {
                                            inserted,
                                            delivery: None,
                                        }));
                                        inserted
                                    },
                                    || observed_delivery.observe(|| {
                                        if !reading.recheck(current) {
                                            observed_delivery.note(Rejection::ScopeLost);
                                            return Verdict::Absent;
                                        }
                                        let receipt = collect_receipts(
                                            &callbacks, Some(hwnd), true, current,
                                            Some(&observed_delivery),
                                        );
                                        if !reading.recheck(current) || Instant::now() >= cutoff {
                                            observed_delivery.note(Rejection::ScopeLost);
                                            return Verdict::Absent;
                                        }
                                        receipt
                                    }),
                                )?;
                                effect.set(Some(evidence));
                                Ok(evidence.delivered())
                            };
                            // SAFETY: exact successful HWND creation on this thread;
                            // WndProc copies the route, no borrow surrounds lifecycle calls.
                            unsafe {
                                attach_shift_tap(
                                    hwnd,
                                    liveness,
                                    (connection, net_trace),
                                    deadline,
                                    checks,
                                    move |error| observation.record_end(End::Attach(error.clone())),
                                    (sample, tap),
                                )
                            }
                        },
                        owner,
                        || Ok(()),
                        &owner_acquire,
                    )
                    .await;
                (result, Some(cleanup))
            }
        };
        let teardown = listener.shutdown().await;
        let idle = teardown.endpoint_idle;
        let retired = teardown.admission_retired;
        let (pass, line) = tap_terminal(&receipt, attempt.get(), &result, retired, &idle, cleanup);
        println!("{line}");
        if let Some(diagnostic) =
            tap_acquire_failure(pass, cleanup.map(|_| (owner_acquire.get(), net_acquire)))
        {
            eprintln!("{diagnostic}");
        }
        if let Some(diagnostic) = delivery.failure_line(pass) {
            // Diagnostics must not turn a broken stderr sink into a new verdict.
            let _ = writeln!(std::io::stderr().lock(), "{diagnostic}");
        }
        pass
    }

    impl Receipt for Retirement<Failure> {
        type Error = Failure;

        fn read(self) -> Option<Unregistration<Failure>> {
            self.outcome().cloned()
        }
    }

    /// Run one admitted Standard + CAP_INPUT connection, without executing
    /// permits. Use a dedicated owner thread with a current-thread Tokio
    /// runtime (time enabled) and no other User32 windows. The deadline bounds
    /// cooperative work, not a stuck native call; supervision is out of band.
    /// `LocalStop` alone does not identify a Windows notification. `observed`
    /// must be fresh for this run; `ready` runs once outside callbacks.
    pub(crate) fn run<'a>(
        connection: HostConnection<'a>,
        deadline: Instant,
        observed: ObservedStop,
        ready: impl FnOnce() -> Result<(), ReadyFailure> + 'a,
    ) -> Run<WinFailure, Failure, impl Future<Output = Outcome<WinFailure, Failure>> + 'a> {
        let window = NativeWindow::idle();
        let (receipt, cleanup) = CleanupReceipt::pair();
        let pre_ready = observed.clone();
        let future = own(
            window,
            deadline,
            move |window| {
                let hwnd = window.hwnd.expect("created the exact owner HWND");
                let liveness = window.state().liveness.clone();
                let owner = window.state.clone();
                let current_owner = move || current_driver_owner(&owner, hwnd, deadline);
                // SAFETY: create verified this private HWND/thread; only its WndProc
                // feeds the route and latches loss on this exact witness. No dispatch
                // borrow is held across registration, polling or retirement.
                unsafe { attach_guarded(hwnd, liveness, connection, observed, current_owner) }
            },
            cleanup,
            move || {
                if pre_ready.get().is_some() {
                    return Err(ReadyFailure::PriorStop);
                }
                ready()
            },
        );
        (receipt, future)
    }

    /// Dormant until a separately reviewed private input adapter owns it.
    #[allow(dead_code, reason = "no native key trial caller is enabled")]
    pub(crate) mod key_trial {
        use super::*;
        use crate::host_window::trial::{
            QualifiedKeyRelease, ReleaseAttempt, RetiredTrial, TrialOwnerReceipt,
            TrialReleaseCustody, TrialReleaseReceipt, own_trial,
        };
        use union_net::{
            KeyCleanupError, KeyReleaseAttempt, KeyReleaseAttestor, KeyReleaseConfirmError,
            KeyTrialRun, KeyUpAttempt, PendingKeyRelease,
        };

        struct ListenerCustody<'a> {
            listener: &'a RefCell<SessionListener>,
            receipt: &'a KeyTrialReceipt,
            attestor: KeyReleaseAttestor,
        }

        impl<E> TrialReleaseCustody<E> for ListenerCustody<'_> {
            type Pending = PendingKeyRelease;

            fn attempt(
                &mut self,
                up: impl FnOnce(Key) -> KeyUpAttempt<E>,
            ) -> Result<ReleaseAttempt<Self::Pending>, KeyCleanupError<E>> {
                let result = self
                    .listener
                    .borrow_mut()
                    .attempt_key_trial_release(self.receipt, up)?;
                Ok(match result {
                    KeyReleaseAttempt::NoEffectOwed => ReleaseAttempt::Empty,
                    KeyReleaseAttempt::Pending(pending) => ReleaseAttempt::Pending(pending),
                })
            }

            fn settle(
                self,
                qualified: QualifiedKeyRelease<Self::Pending>,
            ) -> Result<(), KeyReleaseConfirmError> {
                let delivery = self.attestor.attest_delivery(qualified.into_pending())?;
                self.listener
                    .borrow_mut()
                    .confirm_key_trial_release(delivery)
            }
        }

        /// Output of the exact window-owning drive, without its listener borrow.
        /// The same-thread caller must finish it synchronously in that turn;
        /// dropping it records refusal, destroys the window and leaves custody.
        #[must_use]
        pub(crate) struct OwnedKeyTrial<E, Recipient> {
            window: RetiredTrial<NativeWindow, Failure, E>,
            receipt: Rc<KeyTrialReceipt>,
            attestor: KeyReleaseAttestor,
            desktop: Rc<TrialDesktop>,
            recipient: Rc<Recipient>,
        }

        impl<E, Recipient: Fn(HWND) -> bool> OwnedKeyTrial<E, Recipient> {
            /// Call once, synchronously after the borrowed drive ends. The
            /// private adapter must snapshot the original recipient without
            /// pumping, attempt insertion once, then collect only qualified
            /// ordered Down/Up delivery for the exact attempt and HWND before
            /// the supplied cutoff. Collection may dispatch that evidence but
            /// must not poll transport, await, or drive lifecycle work. These
            /// checks are not OS input containment or a hard native deadline.
            pub(crate) fn release(
                self,
                listener: &RefCell<SessionListener>,
                mut up: impl FnMut(HWND, Key, usize) -> KeyUpAttempt<E>,
            ) {
                let Self {
                    window,
                    receipt,
                    attestor,
                    desktop,
                    recipient,
                } = self;
                window.finish(
                    ListenerCustody {
                        listener,
                        receipt: &receipt,
                        attestor,
                    },
                    |window| {
                        desktop.recheck(|| {
                            window.recipient() && recipient(window.hwnd.expect("live owned HWND"))
                        })
                    },
                    |window, key| {
                        up(
                            window.hwnd.expect("live owned HWND"),
                            key,
                            window
                                .state
                                .receipts
                                .get()
                                .expect("trial collector prepared")
                                .marker(),
                        )
                    },
                    |window, key, cutoff| window.collect(key, cutoff),
                );
            }
        }

        type TrialRun<E, F> = (
            Rc<KeyTrialReceipt>,
            TrialOwnerReceipt<WinFailure, Failure>,
            TrialReleaseReceipt<E>,
            F,
        );

        /// Not an ordinary host route. Prepare an ordinary visible trial-only
        /// recipient without activation; wait for operator focus before driving.
        /// The future adapter must still supply authorization and effect-replaced
        /// Down/Up boundaries. The marker is per-run correlation, not authority.
        pub(crate) fn run<'a, E: 'a, Recipient: Fn(HWND) -> bool + 'a>(
            connection: HostConnection<'a>,
            deadline: Instant,
            observed: ObservedStop,
            key: Key,
            recipient: Recipient,
            mut down: impl FnMut(HWND, Key, usize) -> KeyDownEffect + 'a,
            ready: impl FnOnce() -> Result<(), ReadyFailure> + 'a,
        ) -> TrialRun<E, impl Future<Output = OwnedKeyTrial<E, Recipient>> + 'a> {
            let (receipt, request, attestor) = KeyTrialRun::for_owned_key(key);
            let receipt = Rc::new(receipt);
            let owner_receipt = receipt.clone();
            let window = NativeWindow::trial(key);
            let desktop = Rc::new(TrialDesktop::new(window.state().trial_eligibility.clone()));
            let sample = desktop.clone();
            let recipient = Rc::new(recipient);
            let check = recipient.clone();
            let (cleanup, cleanup_write) = TrialOwnerReceipt::pair();
            let attach_write = cleanup_write.clone();
            let (release, release_write) = TrialReleaseReceipt::pair();
            let pre_ready = observed.clone();
            let future = own_trial(
                window,
                deadline,
                move |window| {
                    let hwnd = window.hwnd.expect("created the exact owner HWND");
                    let liveness = window.state().liveness.clone();
                    let owner = window.state.clone();
                    let end_owner = owner.clone();
                    let recipient_owner = owner.clone();
                    let marker = owner
                        .receipts
                        .get()
                        .expect("trial collector prepared")
                        .marker();
                    let eligibility = owner.dispatch.trial_eligibility.clone();
                    // SAFETY: same exact owner/thread and registration contract as
                    // the logical-only path. The notify waker only defers polling.
                    unsafe {
                        attach_key_trial(
                            hwnd,
                            liveness,
                            connection,
                            (observed, move |error| {
                                attach_write.record_end(End::Attach(error.clone()))
                            }),
                            TrialOwnerChecks {
                                eligibility,
                                current: move || current_driver_window(&owner, hwnd),
                                ended: move || {
                                    end_owner.dispatch.stop::<(), ()>(deadline).is_some()
                                },
                            },
                            request,
                            (
                                move || {
                                    sample.observe(|| {
                                        current_recipient(&recipient_owner, hwnd) && check(hwnd)
                                    })
                                },
                                move |key| down(hwnd, key, marker),
                            ),
                        )
                    }
                },
                cleanup_write,
                release_write,
                move || {
                    if pre_ready.get().is_some() {
                        return Err(ReadyFailure::PriorStop);
                    }
                    ready()
                },
            );
            (receipt, cleanup, release, async move {
                OwnedKeyTrial {
                    window: future.await,
                    receipt: owner_receipt,
                    attestor,
                    desktop,
                    recipient,
                }
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::trial::{
        QualifiedKeyRelease, ReleaseAttempt, ReleaseRefusal, RetiredTrial, TrialOwnerReceipt,
        TrialRelease, TrialReleaseCustody, TrialReleaseReceipt, UpInsertion, UpObservation,
        own_trial,
    };
    use super::*;
    use crate::{
        host_lifecycle::{Events, NotificationStop, ObservedStop, WindowRegistration, bind},
        windows_lifecycle::{Notifications, Retirement, Stop, StopOwner},
    };
    use std::collections::VecDeque;
    use union_net::{
        KeyCleanupError, KeyDownAccounting, KeyReleaseConfirmError, KeyTrialEnd, KeyUpAttempt,
    };

    #[test]
    fn unresolved_lifecycle_during_attach_stays_faulted_after_publish() {
        let dispatch = Dispatch::<()>::default();
        dispatch.observe(|_| panic!("no installed route"));
        dispatch.route.replace(Some(()));
        assert_eq!(dispatch.fault.get(), Some(Fault::StartupNotification));
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Failure {
        Class,
        Create,
        Attach,
        Dispatch,
        Unregister,
        Destroy,
        RemoveClass,
    }

    #[derive(Clone, Copy)]
    enum Event {
        Noop,
        Lock,
        Close,
        CallbackPanic,
        Lost,
        UnrelatedLifecycle,
        Unwind,
    }

    type Route = Events<StopOwner<TestNotifications>>;
    type TestAttachment<F> = (Route, F, TestReceipt);

    #[derive(Default)]
    struct Model {
        state: Dispatch<Route>,
        trace: RefCell<Vec<&'static str>>,
        messages: RefCell<VecDeque<Event>>,
        calls: Cell<usize>,
        polls: Cell<usize>,
        during_attach: Cell<Option<Event>>,
        during_unregister: Cell<Option<Event>>,
        during_destroy: Cell<Option<Event>>,
        during_drive_drop: Cell<Option<Event>>,
        startup_failure: Option<Failure>,
        dispatch_failure: bool,
        teardown_failure: bool,
        tap_destroy_missing: bool,
        tap_destroy_seen: Cell<bool>,
        missing_receipt: bool,
        observed: ObservedStop,
        recorded_down: Rc<OnceCell<KeyDownAccounting>>,
        guarded_trial: bool,
        guard_votes: RefCell<VecDeque<bool>>,
        before_qualification: Cell<Option<Event>>,
        during_class: Cell<Option<Event>>,
        recorded_end: Rc<OnceCell<Result<KeyTrialEnd, SessionFailure>>>,
        old_route: RefCell<Option<Route>>,
        preparation_blocked: Cell<bool>,
        defer_full_batches: bool,
    }

    impl Model {
        fn log(&self, event: &'static str) {
            self.trace.borrow_mut().push(event);
        }

        fn callback(&self, event: Event) {
            let polls = self.polls.get();
            match event {
                Event::Noop => {}
                Event::Close => self.state.mark_closed(),
                Event::Lost => self.state.window_lost(),
                Event::Unwind => panic!("fixture unwind"),
                Event::UnrelatedLifecycle => self.state.observe(|route| {
                    route.deliver_classified(
                        |_| None,
                        &self.observed,
                        NotificationStop::Other,
                        || panic!("unrelated"),
                    )
                }),
                Event::CallbackPanic => assert!(
                    contain_callback(
                        || panic!("callback fault"),
                        || self.state.fail(Fault::Callback),
                    )
                    .is_none()
                ),
                Event::Lock => self.state.observe(|route| {
                    // Reentrant delivery and mutable access are possible only
                    // after copying the outer route out of dispatch state.
                    assert!(self.state.route.try_borrow_mut().is_ok());
                    self.state.observe(|_| NotificationEligibility::Inert);
                    route.deliver_classified(
                        StopOwner::take_stop,
                        &self.observed,
                        NotificationStop::Lock,
                        || self.state.trial_eligibility.veto(),
                    )
                }),
            }
            assert_eq!(self.polls.get(), polls, "callback must not drive inline");
        }

        fn attach(
            self: &Rc<Self>,
            terminal: Terminal,
        ) -> Result<
            TestAttachment<impl Future<Output = SessionEnd<Unregistration<Failure>>> + use<>>,
            Failure,
        > {
            let (route, drive, receipt) = bind(
                self.clone(),
                || StopOwner::attach(1, TestNotifications(self.clone())),
                |model, stop| TestDrive {
                    model,
                    stop,
                    terminal,
                },
            )?;
            self.old_route.replace(Some(route.clone()));
            Ok((route, drive.run(), TestReceipt(self.clone(), receipt)))
        }
    }

    struct TestReceipt(Rc<Model>, Retirement<Failure>);

    impl Receipt for TestReceipt {
        type Error = Failure;
        fn read(self) -> Option<Unregistration<Failure>> {
            self.0.log("receipt");
            if self.0.missing_receipt {
                None
            } else {
                self.1.outcome().cloned()
            }
        }
    }

    enum Terminal {
        Pending,
        Control,
        Error,
    }

    struct TestNotifications(Rc<Model>);

    impl Notifications for TestNotifications {
        type Window = u8;
        type Error = Failure;

        fn register(&mut self, window: u8) -> Result<u32, Failure> {
            assert_eq!(window, 1);
            self.0.log("attach");
            if let Some(event) = self.0.during_attach.take() {
                self.0.callback(event);
            }
            if self.0.startup_failure == Some(Failure::Attach) {
                Err(Failure::Attach)
            } else {
                Ok(42)
            }
        }

        fn unregister(&mut self, window: u8) -> Result<(), Failure> {
            assert_eq!(window, 1);
            self.0.log("unregister");
            if let Some(event) = self.0.during_unregister.take() {
                self.0.callback(event);
            }
            if self.0.teardown_failure {
                Err(Failure::Unregister)
            } else {
                Ok(())
            }
        }

        fn window_lost(&self) -> bool {
            self.0.state.liveness.lost()
        }
    }

    impl WindowRegistration for StopOwner<TestNotifications> {
        type Error = Failure;
        type Retirement = Unregistration<Failure>;

        fn close(self) -> Self::Retirement {
            self.retire()
        }
    }

    struct TestDrive {
        stop: Stop,
        model: Rc<Model>,
        terminal: Terminal,
    }

    impl Drop for TestDrive {
        fn drop(&mut self) {
            self.model.log("retire");
            if let Some(event) = self.model.during_drive_drop.take() {
                self.model.callback(event);
            }
        }
    }

    impl Future for TestDrive {
        type Output = Result<HostRunOutcome, SessionFailure>;
        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            self.model.log("poll");
            self.model.polls.set(self.model.polls.get() + 1);
            let driver = match Pin::new(&mut self.stop).poll(cx) {
                Poll::Ready(()) => Ok(HostRunOutcome::LocalStop),
                Poll::Pending => match self.terminal {
                    Terminal::Pending => return Poll::Pending,
                    Terminal::Control => Ok(HostRunOutcome::ControlEnded),
                    Terminal::Error => Err(SessionFailure::EndOfControl),
                },
            };
            Poll::Ready(driver)
        }
    }

    #[derive(Default)]
    struct TestWindow {
        model: Rc<Model>,
        class: bool,
        live: bool,
    }

    impl TapWindow for TestWindow {
        fn observe_cleanup(&self) -> impl FnOnce() -> TapCleanup + 'static {
            let model = self.model.clone();
            move || TapCleanup {
                nc_destroy: model.tap_destroy_seen.get(),
                fault: model.state.fault.get(),
            }
        }
    }

    impl Window for TestWindow {
        type Route = Route;
        type Error = Failure;

        fn state(&self) -> &Dispatch<Self::Route> {
            &self.model.state
        }

        fn same_live(&self) -> bool {
            self.live && self.class && !self.model.state.liveness.lost()
        }

        fn prepared(&self) -> bool {
            !self.model.preparation_blocked.get()
        }

        fn defer_driver_after_full_batch(&self) -> bool {
            self.model.defer_full_batches
        }

        fn create(&mut self) -> Result<(), Failure> {
            self.model.log("register class");
            if self.model.startup_failure == Some(Failure::Class) {
                return Err(Failure::Class);
            }
            self.class = true;
            self.model.log("create");
            if self.model.startup_failure == Some(Failure::Create) {
                return Err(Failure::Create);
            }
            self.live = true;
            Ok(())
        }

        fn dispatch_one(&self, _: Instant) -> Result<bool, Failure> {
            assert!(self.live);
            self.model.calls.set(self.model.calls.get() + 1);
            if self.model.dispatch_failure {
                return Err(Failure::Dispatch);
            }
            let event = self.model.messages.borrow_mut().pop_front();
            if let Some(event) = event {
                self.model.callback(event);
            }
            Ok(event.is_some())
        }

        fn destroy(&mut self) -> Destroy<Failure> {
            if !std::mem::take(&mut self.live) {
                return Destroy::NotCreated;
            }
            if self.model.state.liveness.lost() {
                return Destroy::SkippedWindowLost;
            }
            self.model.log("destroy");
            assert!(self.model.state.retired.get());
            assert!(self.model.state.route.borrow().is_none());
            match self.model.during_destroy.take() {
                // The old loss test exercises a teardown fault after the
                // legitimate destroy begins, not observed prior destruction.
                Some(Event::Lost) => self.model.state.fail(Fault::WindowLost),
                Some(event) => self.model.callback(event),
                None => {}
            }
            if self.model.tap_destroy_missing {
                self.model.state.fail(Fault::WindowLost);
            } else {
                self.model.tap_destroy_seen.set(true);
            }
            Destroy::Attempted(if self.model.teardown_failure {
                Err(Failure::Destroy)
            } else {
                Ok(())
            })
        }

        fn unregister_class(&mut self) -> Option<Result<(), Failure>> {
            if !std::mem::take(&mut self.class) {
                return None;
            }
            self.model.log("unregister class");
            if let Some(event) = self.model.during_class.take() {
                self.model.callback(event);
            }
            Some(if self.model.teardown_failure {
                Err(Failure::RemoveClass)
            } else {
                Ok(())
            })
        }
    }

    fn run(
        model: &Rc<Model>,
        terminal: Terminal,
        deadline: Instant,
    ) -> impl Future<Output = Outcome<Failure, Failure>> + '_ {
        run_retained(model, terminal, deadline).1
    }

    fn run_retained(
        model: &Rc<Model>,
        terminal: Terminal,
        deadline: Instant,
    ) -> Run<Failure, Failure, impl Future<Output = Outcome<Failure, Failure>> + use<>> {
        run_with_ready(model, terminal, deadline, || Ok(()))
    }

    fn run_with_ready<F: FnOnce() -> Result<(), ReadyFailure>>(
        model: &Rc<Model>,
        terminal: Terminal,
        deadline: Instant,
        ready: F,
    ) -> Run<Failure, Failure, impl Future<Output = Outcome<Failure, Failure>> + use<F>> {
        let (receipt, cleanup) = CleanupReceipt::pair();
        let future = own(
            TestWindow {
                model: model.clone(),
                ..Default::default()
            },
            deadline,
            |window| window.model.attach(terminal),
            cleanup,
            ready,
        );
        (receipt, future)
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(30)
    }

    fn retired(model: &Model, polls: usize) {
        let mut expected = vec!["register class", "create", "attach"];
        expected.extend(std::iter::repeat_n("poll", polls));
        expected.extend([
            "retire",
            "unregister",
            "receipt",
            "destroy",
            "unregister class",
        ]);
        assert_eq!(*model.trace.borrow(), expected);
        assert!(model.old_route.borrow().as_ref().unwrap().is_retired());
    }

    macro_rules! time_only_tests {
        ($(fn $name:ident() $body:block)*) => {$(
            #[test]
            fn $name() {
                tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                    .unwrap()
                    .block_on(async $body);
            }
        )*};
    }

    time_only_tests! {

    fn paired_owner_acquire_receipt_observes_preparation_and_actual_first_poll() {
        let mut missed = Vec::new();
        for (held, refuse_ready, wanted) in [
            (true, false, TapOwnerAcquire::NotObserved),
            (false, true, TapOwnerAcquire::Prepared),
            (false, false, TapOwnerAcquire::DriverPolled),
        ] {
            let model = Rc::new(Model::default());
            model.preparation_blocked.set(held);
            let (receipt, owner) = TrialOwnerReceipt::pair();
            let trace = Cell::default();
            {
                let mut work = std::pin::pin!(own_tap(
                    TestWindow { model: model.clone(), ..Default::default() },
                    Instant::now() + Duration::from_secs(60),
                    |window| {
                        let model = window.model.clone();
                        let polling = model.clone();
                        let (route, drive, record) = bind((), || StopOwner::attach(1, TestNotifications(model.clone())),
                            move |(), _| std::future::poll_fn(move |_| {
                                polling.polls.set(polling.polls.get()+1);
                                Poll::<Result<(), SessionFailure>>::Pending
                            }))?;
                        model.old_route.replace(Some(route.clone()));
                        Ok((route, drive.run(), TestReceipt(model.clone(), record)))
                    }, owner, || if refuse_ready { Err(ReadyFailure::Output) } else { Ok(()) },
                    &trace,
                ));
                let first = work.as_mut().poll(&mut Context::from_waker(Waker::noop()));
                if refuse_ready {
                    assert!(matches!(first, Poll::Ready((None, _))));
                    assert!(matches!(receipt.end(), Some(End::NotReady(ReadyFailure::Output))));
                } else {
                    assert!(first.is_pending());
                    assert!(receipt.end().is_none());
                }
                assert_eq!(model.polls.get(), usize::from(!held && !refuse_ready));
            }
            assert!(model.old_route.borrow().as_ref().unwrap().is_retired());
            assert_eq!(receipt.unregister(), Some(&Unregister::Attempted(Ok(()))));
            if trace.get() != wanted { missed.push((trace.get(), wanted)); }
            assert_eq!(tap_acquire_failure(false, Some((trace.get(), ShiftTapHostAcquire::NotObserved))),
                Some(format!("union_tap_host_acquire_v1 owner_progress={:?} net_progress=NotObserved", trace.get())));
        }
        assert_eq!(tap_acquire_failure(false, None).as_deref(),
            Some("union_tap_host_acquire_v1 acquire_trace=unavailable"));
        assert!(missed.is_empty(), "missing preparation/poll milestone: {missed:?}");
    }

    fn tap_owner_vetoes_earlier_close_or_saturation_and_requires_every_retirement_receipt() {
        for (events, fail_teardown, missing, idle_ok, pass) in [
            (vec![], false, false, true, true),
            (vec![], true, false, true, false),
            (vec![], false, true, true, false),
            (vec![], false, false, false, false),
            (vec![Event::Close], false, false, true, false),
            ([vec![Event::Noop; MESSAGES_PER_TURN], vec![Event::Close]].concat(), false, false, true, false),
        ] {
            let quiet = events.is_empty();
            let model = Rc::new(Model { teardown_failure: fail_teardown, missing_receipt: missing, ..Model::default() });
            let attempt = Rc::new(Cell::new(None));
            let (receipt, owner) = TrialOwnerReceipt::pair();
            let end = deadline();
            let (driver, cleanup) = own_tap(TestWindow { model: model.clone(), ..Default::default() }, end,
                |window| {
                    let model = window.model.clone();
                    let attempt = attempt.clone();
                    let (route, drive, record) = bind(model.clone(),
                        || StopOwner::attach(1, TestNotifications(model.clone())),
                        |model, _stop| async move {
                            struct Retire(Rc<Model>);
                            impl Drop for Retire { fn drop(&mut self) { self.0.log("retire"); } }
                            let _retire = Retire(model.clone());
                            let window = TestWindow { model: model.clone(), live: true, class: true };
                            let ready = || model.state.stop::<(), ()>(end).is_none()
                                && model.state.trial_eligibility.check(|| true);
                            let evidence = TapTurn::default().attempt(42, end,
                                || tap_dispatch_quiet(|| window.dispatch_one(end), ready),
                                || Ok(()),
                                |_| { model.log("batch"); 2 },
                                || { model.log("qualify"); key_receipts::Verdict::Matched })?;
                            attempt.set(Some(evidence));
                            if evidence.delivered() { Ok(()) } else { Err(SessionFailure::ShiftTapIncomplete) }
                        },
                    )?;
                    model.old_route.replace(Some(route.clone()));
                    Ok((route, drive.run(), TestReceipt(model, record)))
                }, owner, || { model.messages.borrow_mut().extend(events); Ok(()) }, &Cell::default()).await;
            model.log("idle");
            let idle = if idle_ok { Ok(()) } else { Err(SessionFailure::Timeout) };
            assert_eq!(tap_pass(&receipt, attempt.get(), &driver, Some(true), &idle, Some(cleanup)), pass);
            assert!(!tap_pass(&receipt, attempt.get(), &driver, Some(false), &idle, Some(cleanup)));
            assert!(!tap_pass(&receipt, attempt.get(), &driver, None, &idle, Some(cleanup)));
            let mut trace = vec!["register class", "create", "attach"];
            if quiet { trace.extend(["batch", "qualify"]); }
            trace.extend(["retire", "unregister", "receipt", "destroy", "unregister class", "idle"]);
            assert_eq!(*model.trace.borrow(), trace);
            assert!(model.old_route.borrow().as_ref().unwrap().is_retired());
        }
    }

    fn tap_repair_terminal_requires_native_witness_and_no_sticky_teardown_fault() {
        let mut falsely_passed = Vec::new();
        for (missing, destroy, class, first) in [
            (false, None, None, None),
            (true, None, None, Some(Fault::WindowLost)),
            (false, Some(Event::CallbackPanic), None, Some(Fault::Callback)),
            (false, None, Some(Event::CallbackPanic), Some(Fault::Callback)),
            (true, Some(Event::CallbackPanic), Some(Event::Lost), Some(Fault::Callback)),
        ] {
            let model = Rc::new(Model { tap_destroy_missing: missing, ..Model::default() });
            model.during_destroy.set(destroy);
            model.during_class.set(class);
            let (receipt, owner) = TrialOwnerReceipt::pair();
            let (driver, cleanup) = own_tap(TestWindow { model: model.clone(), ..Default::default() }, deadline(), |window| {
                let model = window.model.clone();
                let (route, drive, record) = bind((), || StopOwner::attach(1, TestNotifications(model.clone())),
                    |(), _| async { Ok(()) })?;
                Ok((route, drive.run(), TestReceipt(model, record)))
            }, owner, || Ok(()), &Cell::default()).await;
            assert_eq!(cleanup, TapCleanup { nc_destroy: !missing, fault: first });
            assert!(matches!(driver, Some(Ok(()))));
            assert!(matches!(receipt.end(), Some(End::Driver)));
            assert_eq!(receipt.unregister(), Some(&Unregister::Attempted(Ok(()))));
            assert_eq!(receipt.destroy(), Some(&Destroy::Attempted(Ok(()))));
            assert_eq!(receipt.class(), Some(&Some(Ok(()))));
            let batch = Some(TapEvidence::Attempted { inserted: 2, delivery: Some(key_receipts::Verdict::Matched) });
            let (pass, line) = tap_terminal(&receipt, batch, &driver, Some(true), &Ok(()), Some(cleanup));
            if first.is_none() {
                assert!(pass);
                assert_eq!(line, "shift_tap result=PASS batch=Some(Attempted { inserted: 2, delivery: Some(Matched) }) admission_retired=Some(true) driver=Some(Ok(())) owner=Some(Driver) unregister=Some(Attempted(Ok(()))) destroy=Some(Attempted(Ok(()))) class=Some(Some(Ok(()))) endpoint_idle=Ok(()) cleanup=Some(TapCleanup { nc_destroy: true, fault: None })");
                assert_eq!(tap_acquire_failure(pass, Some((TapOwnerAcquire::DriverPolled, ShiftTapHostAcquire::AckWriteComplete))), None);
                println!("{line}"); // production formatter, not a native run
            } else if pass || line.contains("result=PASS") {
                falsely_passed.push(line);
            }
        }
        assert!(falsely_passed.is_empty(), "nominal cleanup must not conceal faults: {falsely_passed:?}");
    }

    fn readiness_follows_route_publish_and_cannot_override_startup_or_output_failure() {
        let ready_calls = Cell::new(0);
        let model = Rc::new(Model::default());
        model.during_attach.set(Some(Event::Close));
        let outcome = run_with_ready(&model, Terminal::Control, deadline(), || {
            ready_calls.set(ready_calls.get() + 1);
            Ok(())
        }).1.await;
        assert!(matches!(outcome.end, End::Closed));
        assert_eq!(ready_calls.get(), 0);
        retired(&model, 0);

        let model = Rc::new(Model::default());
        let (receipt, drive) = run_with_ready(&model, Terminal::Control, deadline(), || {
            assert!(!model.old_route.borrow().as_ref().unwrap().is_retired());
            assert_eq!(*model.trace.borrow(), ["register class", "create", "attach"]);
            ready_calls.set(ready_calls.get() + 1);
            Err(ReadyFailure::Output)
        });
        let outcome = drive.await;
        assert!(matches!(outcome.end, End::NotReady(ReadyFailure::Output)));
        assert!(outcome.driver.is_none());
        assert!(receipt.get().is_some_and(Cleanup::is_clean));
        assert_eq!(ready_calls.get(), 1);
        retired(&model, 0);
    }

    fn trial_preparation_withholds_ready_and_driver_without_extending_cutoff() {
        for expire in [false, true] {
            let model = Rc::new(Model::default());
            model.preparation_blocked.set(true);
            let calls = Cell::new(0);
            let until = Instant::now() + if expire { PUMP_INTERVAL * 2 } else { Duration::from_secs(30) };
            let (_, run) = run_with_ready(&model, Terminal::Control, until, || {
                calls.set(calls.get() + 1); Ok(())
            });
            let mut run = Box::pin(run);
            assert!(run.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
            assert_eq!(calls.get(), 0);
            assert_eq!(model.polls.get(), 0);
            if !expire { model.preparation_blocked.set(false); }
            let outcome = run.await;
            assert!(if expire { matches!(outcome.end, End::Deadline) } else { matches!(outcome.end, End::Driver) });
            assert_eq!(calls.get(), usize::from(!expire));
            assert_eq!(model.polls.get(), usize::from(!expire));
            retired(&model, usize::from(!expire));
        }
    }

    fn final_lock_record_requires_the_retained_native_receipt_and_distinguishes_timeout() {
        use crate::host_lock_check::{Reason, Record};
        use crate::host_lifecycle::NotificationStop::{Lock, Other};

        for (fail_cleanup, observed, reason) in [
            (false, Lock, Reason::LockRetired),
            (true, Lock, Reason::NativeCleanupFailed),
            (false, Other, Reason::OtherStop),
        ] {
            let model = Rc::new(Model { teardown_failure: fail_cleanup, ..Default::default() });
            model.messages.borrow_mut().push_back(Event::Lock);
            let (receipt, drive) = run_retained(&model, Terminal::Control, deadline());
            let outcome = drive.await;
            let mut record = Record::from_owner(&outcome, &receipt, Some(observed));
            assert!(record.local_stop);
            assert_eq!(record.lock_observed, observed == Lock);
            assert_eq!(record.native_cleanup_clean, !fail_cleanup);
            record.client_shutdown = true;
            record.listener_shutdown = true;
            record.releases_clear = true;
            assert_eq!(record.final_reason(), reason);
            let (missing, _) = CleanupReceipt::pair();
            let mut record = Record::from_owner(&outcome, &missing, Some(observed));
            record.client_shutdown = true;
            record.listener_shutdown = true;
            record.releases_clear = true;
            assert_ne!(record.final_reason(), Reason::LockRetired);
        }
        let model = Rc::new(Model::default());
        let (receipt, drive) = run_retained(&model, Terminal::Pending, Instant::now());
        let outcome = drive.await;
        let record = Record::from_owner(&outcome, &receipt, None);
        assert_eq!(record.final_reason(), Reason::LockTimeout);
        assert!(!record.native_cleanup_clean);
    }

    fn startup_lock_unknown_or_close_never_polls_the_attached_drive() {
        for event in [Event::Lock, Event::Close] {
            let model = Rc::new(Model::default());
            model.during_attach.set(Some(event));
            let outcome = run(&model, Terminal::Control, deadline()).await;
            match event {
                Event::Lock => {
                    assert!(matches!(outcome.end, End::Fault));
                    assert_eq!(outcome.fault, Some(Fault::StartupNotification));
                }
                Event::Close => assert!(matches!(outcome.end, End::Closed)),
                _ => unreachable!(),
            }
            assert!(outcome.driver.is_none());
            assert_eq!(outcome.cleanup().unregister, Unregister::Attempted(Ok(())));
            retired(&model, 0);
        }
    }

    fn real_wake_is_deferred_to_owner_turn_and_ready_unregister_can_reenter() {
        let model = Rc::new(Model::default());
        model.during_unregister.set(Some(Event::Lock));
        model.during_destroy.set(Some(Event::Lock));
        let mut owner = Box::pin(run(&model, Terminal::Pending, deadline()));
        assert!(
            owner
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        model.callback(Event::Lock);
        assert_eq!(model.polls.get(), 1);
        let outcome = owner.await;
        assert!(matches!(outcome.end, End::Driver));
        assert_eq!(outcome.clean_driver(), Some(HostRunOutcome::LocalStop));
        assert!(matches!(
            outcome.driver,
            Some(Ok(HostRunOutcome::LocalStop))
        ));
        assert_eq!(outcome.cleanup().unregister, Unregister::Attempted(Ok(())));
        assert_eq!(outcome.cleanup().destroy, Destroy::Attempted(Ok(())));
        assert_eq!(outcome.cleanup().class, Some(Ok(())));
        retired(&model, 2);
    }

    fn close_overrides_queued_lock_and_ready_unregister_result() {
        for reentrant in [false, true] {
            let model = Rc::new(Model::default());
            model.messages.borrow_mut().push_back(Event::Lock);
            if reentrant {
                model.during_unregister.set(Some(Event::Close));
            } else {
                model.messages.borrow_mut().push_back(Event::Close);
            }
            let outcome = run(&model, Terminal::Pending, deadline()).await;
            assert!(matches!(outcome.end, End::Closed));
            assert_eq!(outcome.clean_driver(), None);
            if reentrant {
                assert!(matches!(
                    outcome.driver,
                    Some(Ok(HostRunOutcome::LocalStop))
                ));
            } else {
                assert!(outcome.driver.is_none());
            }
            retired(&model, usize::from(reentrant));
        }
    }

    fn registration_and_dispatch_failures_clean_up_only_acquired_resources() {
        for (error, trace) in [
            (Failure::Class, "register class"),
            (Failure::Create, "register class,create,unregister class"),
            (
                Failure::Attach,
                "register class,create,attach,destroy,unregister class",
            ),
            (
                Failure::Dispatch,
                "register class,create,attach,retire,unregister,receipt,destroy,unregister class",
            ),
        ] {
            let model = Rc::new(Model {
                startup_failure: Some(error),
                dispatch_failure: error == Failure::Dispatch,
                ..Default::default()
            });
            let outcome = run(&model, Terminal::Control, deadline()).await;
            let failure = match outcome.end {
                End::Attach(failure) | End::Window(failure) => failure,
                _ => unreachable!(),
            };
            assert_eq!(failure, error);
            assert!(outcome.driver.is_none());
            assert_eq!(model.trace.borrow().join(","), trace);
        }
    }

    fn cancellation_without_poll_and_while_pending_never_reuses_route() {
        let first = Rc::new(Model::default());
        drop(run(&first, Terminal::Pending, deadline()));
        assert!(first.trace.borrow().is_empty());
        let unpolled = Rc::new(Model::default());
        let mut window = TestWindow { model: unpolled.clone(), ..Default::default() };
        window.create().unwrap();
        let (route, drive, receipt) = unpolled.attach(Terminal::Pending).unwrap();
        window.state().route.replace(Some(route));
        drop(Owner {
            window: Some(RetiredWindow {
                window,
                unregister: Some(Unregister::NotAttached),
                cleanup: OwnerCleanup::Ordinary(CleanupReceipt(Rc::new(OnceCell::new()))),
                trial_cleanup_started: false,
            }),
            drive: Some(Box::pin(drive)),
            receipt: Some(receipt),
        });
        retired(&unpolled, 0);

        let mut owner = Box::pin(run(&first, Terminal::Pending, deadline()));
        assert!(
            owner
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        first.during_unregister.set(Some(Event::Lock));
        assert!(tokio::time::timeout_at(Instant::now(), owner).await.is_err());
        retired(&first, 1);
        let next = Rc::new(Model::default());
        let mut owner = Box::pin(run(&next, Terminal::Pending, deadline()));
        assert!(
            owner
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        first.callback(Event::Lock);
        assert!(
            owner
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        drop(owner);
        retired(&next, 1);
    }

    fn cancelled_pending_owner_publishes_all_first_attempt_errors() {
        let model = Rc::new(Model { teardown_failure: true, ..Default::default() });
        let (receipt, unstarted) = run_retained(&model, Terminal::Pending, deadline());
        assert!(receipt.get().is_none());
        drop(unstarted);
        assert!(receipt.get().is_none());
        assert!(model.trace.borrow().is_empty());

        let (receipt, expired) = run_retained(&model, Terminal::Pending, Instant::now());
        let outcome = expired.await;
        let cleanup = receipt.get().expect("polled, no acquired resources");
        assert!(std::ptr::eq(cleanup, outcome.cleanup()));
        assert_eq!(cleanup.unregister, Unregister::NotAttached);
        assert_eq!(cleanup.destroy, Destroy::NotCreated);
        assert_eq!(cleanup.class, None);
        assert!(model.trace.borrow().is_empty());
        assert!(outcome.clean_driver().is_none());

        let (receipt, owner) = run_retained(&model, Terminal::Pending, deadline());
        let mut owner = Box::pin(owner);
        assert!(owner.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
        assert!(receipt.get().is_none());
        drop(owner);
        retired(&model, 1);
        let cleanup = receipt.get().expect("completed cancellation cleanup was retained");
        assert_eq!(cleanup.unregister, Unregister::Attempted(Err(Failure::Unregister)));
        assert_eq!(cleanup.destroy, Destroy::Attempted(Err(Failure::Destroy)));
        assert_eq!(cleanup.class, Some(Err(Failure::RemoveClass)));
    }

    fn attached_window_loss_skips_stale_cleanup_on_stop_cancel_and_ready() {
        for (cancel, inside_ready) in [(false, false), (true, false), (false, true)] {
            let model = Rc::new(Model { teardown_failure: true, ..Default::default() });
            let (receipt, owner) = run_retained(&model, Terminal::Pending, deadline());
            let mut owner = Box::pin(owner);
            assert!(owner.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
            assert!(!model.old_route.borrow().as_ref().unwrap().is_retired());
            if inside_ready {
                model.during_drive_drop.set(Some(Event::Lost));
                model.callback(Event::Lock);
            } else {
                model.callback(Event::Lost);
            }
            if cancel {
                drop(owner);
            } else {
                let outcome = owner.await;
                assert!(matches!(outcome.end, End::Fault));
                assert_eq!(outcome.fault, Some(Fault::WindowLost));
                assert!(outcome.clean_driver().is_none());
                assert!(std::ptr::eq(receipt.get().unwrap(), outcome.cleanup()));
                if inside_ready {
                    assert!(matches!(outcome.driver, Some(Ok(HostRunOutcome::LocalStop))));
                } else {
                    assert!(outcome.driver.is_none());
                }
            }
            let mut trace = vec!["register class", "create", "attach", "poll"];
            if inside_ready {
                trace.push("poll");
            }
            trace.extend(["retire", "receipt", "unregister class"]);
            assert_eq!(*model.trace.borrow(), trace, "no native call on the lost window");
            assert!(model.old_route.borrow().as_ref().unwrap().is_retired());
            let cleanup = receipt.get().expect("cleanup receipt follows exact attachment");
            assert_eq!(cleanup.unregister, Unregister::SkippedWindowLost);
            assert_eq!(cleanup.destroy, Destroy::SkippedWindowLost);
            assert_eq!(cleanup.class, Some(Err(Failure::RemoveClass)));
        }
    }

    fn reentrant_window_loss_keeps_the_attempt_boundary() {
        for (during_attach, expected) in [
            (true, Unregister::SkippedWindowLost),
            (false, Unregister::Attempted(Err(Failure::Unregister))),
        ] {
            let model = Rc::new(Model { teardown_failure: true, ..Default::default() });
            if during_attach {
                model.during_attach.set(Some(Event::Lost));
            } else {
                model.during_unregister.set(Some(Event::Lost));
            }
            let outcome = run(&model, Terminal::Control, deadline()).await;
            assert_eq!(outcome.fault, Some(Fault::WindowLost));
            assert!(outcome.clean_driver().is_none());
            assert_eq!(outcome.cleanup().unregister, expected);
            assert_eq!(outcome.cleanup().destroy, Destroy::SkippedWindowLost);
            assert_eq!(outcome.cleanup().class, Some(Err(Failure::RemoveClass)));
            assert_eq!(model.polls.get(), usize::from(!during_attach));
            let trace = model.trace.borrow();
            assert_eq!(trace.iter().filter(|&&e| e == "unregister").count(), usize::from(!during_attach));
            assert!(!trace.contains(&"destroy"));
            assert!(model.old_route.borrow().as_ref().unwrap().is_retired());
        }
    }

    fn paired_owner_defers_the_first_poll_without_losing_its_wake() {
        let model = Rc::new(Model { defer_full_batches: true, ..Default::default() });
        model.messages.borrow_mut().extend([Event::Noop; 2 * MESSAGES_PER_TURN + 1]);
        let outcome = run(&model, Terminal::Control, deadline()).await;
        assert_eq!(outcome.clean_driver(), Some(HostRunOutcome::ControlEnded));
        assert_eq!(model.calls.get(), 2 * MESSAGES_PER_TURN + 2);
        assert!(model.messages.borrow().is_empty());
        retired(&model, 1);
    }

    fn paired_owner_observes_a_queued_close_before_its_first_poll() {
        let model = Rc::new(Model { defer_full_batches: true, ..Default::default() });
        model.messages.borrow_mut().extend([Event::Noop; MESSAGES_PER_TURN]);
        model.messages.borrow_mut().push_back(Event::Close);
        let outcome = run(&model, Terminal::Control, deadline()).await;
        assert!(matches!(outcome.end, End::Closed));
        assert!(outcome.driver.is_none());
        assert_eq!(model.calls.get(), MESSAGES_PER_TURN + 1);
        retired(&model, 0);
    }

    fn dispatch_is_bounded_and_an_expired_deadline_does_not_create() {
        let model = Rc::new(Model::default());
        model
            .messages
            .borrow_mut()
            .extend([Event::Noop; MESSAGES_PER_TURN * 2]);
        let outcome = run(&model, Terminal::Control, deadline()).await;
        assert!(matches!(
            outcome.driver,
            Some(Ok(HostRunOutcome::ControlEnded))
        ));
        assert_eq!(model.calls.get(), MESSAGES_PER_TURN);
        retired(&model, 1);
        let model = Rc::new(Model::default());
        let outcome = run(&model, Terminal::Control, Instant::now()).await;
        assert!(matches!(outcome.end, End::Deadline));
        assert!(model.trace.borrow().is_empty());
    }

    fn callback_failure_window_loss_and_missing_receipt_are_not_clean() {
        let missing = Rc::new(Model { missing_receipt: true, ..Default::default() });
        let outcome = run(&missing, Terminal::Control, deadline()).await;
        assert!(matches!(outcome.end, End::Driver));
        assert_eq!(outcome.cleanup().unregister, Unregister::MissingReceipt);
        assert_eq!(outcome.clean_driver(), None);
        retired(&missing, 1);
        for (event, fault) in [
            (Event::CallbackPanic, Fault::Callback),
            (Event::Lost, Fault::WindowLost),
        ] {
            let model = Rc::new(Model::default());
            model.during_destroy.set(Some(event));
            let outcome = run(&model, Terminal::Control, deadline()).await;
            assert!(matches!(outcome.end, End::Fault));
            assert_eq!(outcome.fault, Some(fault));
            assert!(matches!(
                outcome.driver,
                Some(Ok(HostRunOutcome::ControlEnded))
            ));
            assert_eq!(outcome.clean_driver(), None);
            retired(&model, 1);
        }
    }

    fn driver_and_each_cleanup_failure_are_independent_without_retries() {
        let model = Rc::new(Model {
            teardown_failure: true,
            ..Default::default()
        });
        let outcome = run(&model, Terminal::Error, deadline()).await;
        assert!(matches!(outcome.end, End::Driver));
        assert_eq!(outcome.clean_driver(), None);
        assert!(matches!(
            outcome.driver,
            Some(Err(SessionFailure::EndOfControl))
        ));
        assert_eq!(
            outcome.cleanup().unregister,
            Unregister::Attempted(Err(Failure::Unregister))
        );
        assert_eq!(outcome.cleanup().destroy, Destroy::Attempted(Err(Failure::Destroy)));
        assert_eq!(outcome.cleanup().class, Some(Err(Failure::RemoveClass)));
        retired(&model, 1);
    }
    }
    fn start_trial<'a>(
        model: Rc<Model>,
        listener: &'a Cell<bool>,
        terminal: Terminal,
        deadline: Instant,
    ) -> (
        TrialOwnerReceipt<Failure, Failure>,
        TrialReleaseReceipt<Failure>,
        impl Future<Output = RetiredTrial<TestWindow, Failure, Failure>> + 'a,
    ) {
        start_trial_ready(model, listener, terminal, deadline, || Ok(()))
    }

    fn start_trial_ready<'a>(
        model: Rc<Model>,
        listener: &'a Cell<bool>,
        terminal: Terminal,
        deadline: Instant,
        ready: impl FnOnce() -> Result<(), ReadyFailure> + 'a,
    ) -> (
        TrialOwnerReceipt<Failure, Failure>,
        TrialReleaseReceipt<Failure>,
        impl Future<Output = RetiredTrial<TestWindow, Failure, Failure>> + 'a,
    ) {
        let (cleanup, cleanup_write) = TrialOwnerReceipt::pair();
        let (release, release_write) = TrialReleaseReceipt::pair();
        let (down, end) = (model.recorded_down.clone(), model.recorded_end.clone());
        let future = own_trial(
            TestWindow {
                model,
                ..Default::default()
            },
            deadline,
            move |window| {
                let model = &window.model;
                let observed = model.observed.clone();
                let (route, bound, receipt) = bind(
                    listener,
                    || StopOwner::attach(1, TestNotifications(model.clone())),
                    |listener, stop| {
                        let driver = TestDrive {
                            model: model.clone(),
                            stop,
                            terminal,
                        };
                        async move {
                            assert!(!listener.get());
                            if driver.model.guarded_trial {
                                let model = &driver.model;
                                if let Some(event) = model.before_qualification.take() {
                                    model.callback(event);
                                }
                                if !model.state.trial_eligibility.check(|| {
                                    model.guard_votes.borrow_mut().pop_front().unwrap_or(true)
                                }) {
                                    end.set(Err(SessionFailure::HostInputIneligible)).unwrap();
                                    return;
                                }
                                // This is an attempted, known no-effect double, not input.
                                down.set(KeyDownAccounting::NoEffect).unwrap();
                            } else {
                                down.set(KeyDownAccounting::Recorded).unwrap();
                            }
                            let end_result = match driver.await {
                                Ok(HostRunOutcome::ControlEnded) => Ok(KeyTrialEnd::MatchingUp),
                                Ok(HostRunOutcome::LocalStop) => {
                                    assert_eq!(observed.get(), Some(NotificationStop::Lock));
                                    Ok(KeyTrialEnd::LocalStop)
                                }
                                Err(failure) => Err(failure),
                            };
                            end.set(end_result).unwrap();
                        }
                    },
                )?;
                model.old_route.replace(Some(route.clone()));
                Ok((route, bound.run(), TestReceipt(model.clone(), receipt)))
            },
            cleanup_write,
            release_write,
            ready,
        );
        (cleanup, release, future)
    }

    struct R2Capture {
        model: Rc<Model>,
        step: &'static str,
        unwinds: bool,
    }

    impl Drop for R2Capture {
        fn drop(&mut self) {
            self.model.log(self.step);
            if self.unwinds {
                std::panic::panic_any(self.step);
            }
        }
    }

    time_only_tests! {

    fn r2_nested_poll_keeps_window_end_before_teardown_unwinds() {
        for (event, drop_panics, unregister_panics) in [
            (Event::Close, true, false),
            (Event::Close, false, true),
            (Event::CallbackPanic, false, true),
        ] {
            let model = Rc::new(Model::default());
            if unregister_panics {
                model.during_unregister.set(Some(Event::Unwind));
            }
            let (cleanup, cleanup_write) = TrialOwnerReceipt::pair();
            let (release, release_write) = TrialReleaseReceipt::<Failure>::pair();
            let mut run = Box::pin(own_trial(
                TestWindow { model: model.clone(), ..Default::default() },
                deadline(),
                |window| {
                    let model = &window.model;
                    let (route, bound, receipt) = bind(
                        model.clone(),
                        || StopOwner::attach(1, TestNotifications(model.clone())),
                        |model, _stop| {
                            let capture = R2Capture {
                                model, step: "retire", unwinds: drop_panics,
                            };
                            std::future::poll_fn(move |_| {
                                let model = &capture.model;
                                model.log("poll");
                                assert_eq!(model.polls.replace(1), 0, "no ordinary repoll");
                                model.callback(event);
                                // This is inside the nested drive, before Attached::run
                                // drops it and unregisters in that very same poll.
                                model.recorded_end.set(Err(SessionFailure::EndOfControl)).unwrap();
                                Poll::Ready(())
                            })
                        },
                    )?;
                    model.old_route.replace(Some(route.clone()));
                    Ok((route, bound.run(), TestReceipt(model.clone(), receipt)))
                },
                cleanup_write,
                release_write,
                || Ok(()),
            ));
            let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = run.as_mut().poll(&mut Context::from_waker(Waker::noop()));
            })).expect_err("teardown must unwind before Attached::run returns");
            assert_eq!(panic.downcast_ref::<&str>().copied(), Some(if drop_panics { "retire" } else { "fixture unwind" }));
            drop(run);
            assert!(matches!(model.recorded_end.get(), Some(Err(SessionFailure::EndOfControl))));
            assert!(match event {
                Event::Close => matches!(cleanup.end(), Some(End::Closed)),
                Event::CallbackPanic => matches!(cleanup.end(), Some(End::Fault)),
                _ => unreachable!(),
            }, "lost observed window end: {:?}", cleanup.end());
            assert_eq!(cleanup.unregister(), Some(&if unregister_panics {
                Unregister::MissingReceipt
            } else {
                Unregister::Attempted(Ok(()))
            }));
            assert_eq!(cleanup.destroy(), Some(&Destroy::Attempted(Ok(()))));
            assert_eq!(cleanup.class(), Some(&Some(Ok(()))));
            assert!(matches!(release.get(), Some(TrialRelease::Refused(ReleaseRefusal::Abandoned))));
            retired(&model, 1);
        }
    }

    fn r2_attach_error_is_kept_before_unused_down_capture_unwinds() {
        // Also exercise a callback during failed registration: the returned
        // Attach error is the owner terminal, not an invented driver outcome.
        for event in [None, Some(Event::Close), Some(Event::CallbackPanic)] {
            let model = Rc::new(Model { startup_failure: Some(Failure::Attach), ..Default::default() });
            model.during_attach.set(event);
            let (cleanup, cleanup_write) = TrialOwnerReceipt::pair();
            let error_write = cleanup_write.clone();
            let (release, release_write) = TrialReleaseReceipt::<Failure>::pair();
            let mut run = Box::pin(own_trial(
                TestWindow { model: model.clone(), ..Default::default() },
                deadline(),
                |window| {
                    let model = &window.model;
                    let down = R2Capture { model: model.clone(), step: "unused down dropped", unwinds: true };
                    let (route, bound, receipt) = crate::host_lifecycle::bind_trial(
                        (),
                        || StopOwner::attach(1, TestNotifications(model.clone())),
                        move |(), _stop| -> std::future::Ready<()> {
                            drop(down);
                            panic!("failed attachment admitted the driver")
                        },
                        |error| error_write.record_end(End::Attach(*error)),
                    )?;
                    Ok((route, bound.run(), TestReceipt(model.clone(), receipt)))
                },
                cleanup_write,
                release_write,
                || panic!("failed attachment announced readiness"),
            ));
            let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = run.as_mut().poll(&mut Context::from_waker(Waker::noop()));
            })).expect_err("unused down capture must unwind");
            assert_eq!(panic.downcast_ref::<&str>().copied(), Some("unused down dropped"));
            drop(run);
            assert!(matches!(cleanup.end(), Some(End::Attach(Failure::Attach))), "lost exact attach error: {:?}", cleanup.end());
            assert_eq!(cleanup.unregister(), Some(&Unregister::NotAttached));
            assert_eq!(cleanup.destroy(), Some(&Destroy::Attempted(Ok(()))));
            assert_eq!(cleanup.class(), Some(&Some(Ok(()))));
            assert!(model.recorded_down.get().is_none() && model.recorded_end.get().is_none());
            assert!(matches!(release.get(), Some(TrialRelease::Refused(ReleaseRefusal::Abandoned))));
            assert_eq!(model.polls.get(), 0);
            assert_eq!(*model.trace.borrow(), ["register class", "create", "attach", "unused down dropped", "destroy", "unregister class"]);
        }
    }

    fn review_guard_failure_cannot_be_erased_before_release() {
        let model = Rc::new(Model { guarded_trial: true, ..Default::default() });
        let gate = &model.state.trial_eligibility;
        assert!(gate.check(|| true));
        assert!(!gate.check(|| false));
        let listener = Cell::new(false);
        let (_cleanup, release, run) = start_trial(model.clone(), &listener, Terminal::Control, deadline());
        run.await.finish_fixture(|_| panic!("positive recovery sample must not run"), |_| panic!("no effect after observed loss"));
        assert!(model.recorded_down.get().is_none());
        assert!(matches!(model.recorded_end.get(), Some(Err(SessionFailure::HostInputIneligible))));
        assert!(matches!(release.get(), Some(TrialRelease::Refused(ReleaseRefusal::OwnerIneligible))));
    }

    fn review_lifecycle_classifier_does_not_split_down_and_release() {
        let model = Rc::new(Model { guarded_trial: true, ..Default::default() });
        model.before_qualification.set(Some(Event::UnrelatedLifecycle));
        let listener = Cell::new(false);
        let (_cleanup, release, run) = start_trial(model.clone(), &listener, Terminal::Control, deadline());
        let window = run.await;
        assert!(matches!(model.recorded_down.get(), Some(KeyDownAccounting::NoEffect)));
        assert_eq!(model.observed.get(), None);
        let custody = ReleaseDouble { model: &model, exclusive: &listener, empty: true, wrong: false, settlement_error: None };
        window.finish(custody, |_| panic!("empty never samples"), |_, _| panic!("empty never attempts"), |_, _, _| panic!("empty never observes"));
        assert!(matches!(release.get(), Some(TrialRelease::NoEffectOwed)));
    }

    fn review_unknown_or_loss_during_registration_sample_and_unregister_fails_closed() {
        let listener = Cell::new(false);
        for stage in 0..3 {
            let model = Rc::new(Model { guarded_trial: true, ..Default::default() });
            match stage {
                0 => model.during_attach.set(Some(Event::UnrelatedLifecycle)),
                1 => model.before_qualification.set(Some(Event::Lock)),
                _ => model.during_unregister.set(Some(Event::UnrelatedLifecycle)),
            }
            let (_cleanup, release, run) = start_trial(model.clone(), &listener, Terminal::Control, deadline());
            run.await.finish_fixture(|_| panic!("ineligible before sample"), |_| panic!("not qualified"));
            assert_eq!(model.recorded_down.get().is_some(), stage == 2);
            assert_eq!(model.observed.get(), (stage == 1).then_some(NotificationStop::Lock));
            assert!(matches!(release.get(), Some(TrialRelease::Refused(ReleaseRefusal::OwnerIneligible))));
        }
    }

    fn review_trial_owner_end_and_partial_cleanup_survive_unwind() {
        let listener = Cell::new(false);
        for unwind_class in [false, true] {
            let model = Rc::new(Model::default());
            let (cleanup, release, run) = start_trial_ready(model.clone(), &listener, Terminal::Pending, deadline(), || Err(ReadyFailure::Output));
            let owner = run.await;
            assert!(matches!(cleanup.end(), Some(End::NotReady(ReadyFailure::Output))));
            assert_eq!(cleanup.unregister(), Some(&Unregister::Attempted(Ok(()))));
            if unwind_class {
                model.during_class.set(Some(Event::Unwind));
            } else {
                model.during_destroy.set(Some(Event::Unwind));
            }
            assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                owner.finish_fixture(|_| panic!("not ready"), |_| panic!("not ready"));
            })).is_err());
            assert!(matches!(cleanup.end(), Some(End::NotReady(ReadyFailure::Output))));
            assert_eq!(cleanup.unregister(), Some(&Unregister::Attempted(Ok(()))));
            assert_eq!(cleanup.destroy(), unwind_class.then_some(&Destroy::Attempted(Ok(()))));
            assert!(cleanup.class().is_none());
            assert!(matches!(release.get(), Some(TrialRelease::Refused(ReleaseRefusal::OwnerIneligible))));
            assert!(model.recorded_end.get().is_none());
            assert_eq!(model.trace.borrow().iter().filter(|&&e| e == "unregister").count(), 1);
            assert_eq!(model.trace.borrow().iter().filter(|&&e| e == "destroy").count(), 1);
            assert_eq!(model.trace.borrow().iter().filter(|&&e| e == "unregister class").count(), usize::from(unwind_class));
        }
    }

    fn review_trial_owner_unpolled_pending_and_unregister_panic_do_not_invent_results() {
        let listener = Cell::new(false);
        for scenario in 0..3 {
            let model = Rc::new(Model::default());
            let (cleanup, release, run) = start_trial(model.clone(), &listener, if scenario == 1 { Terminal::Pending } else { Terminal::Control }, deadline());
            let mut run = Box::pin(run);
            if scenario == 1 {
                assert!(run.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
            } else if scenario == 2 {
                model.during_unregister.set(Some(Event::Unwind));
                assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _ = run.as_mut().poll(&mut Context::from_waker(Waker::noop()));
                })).is_err());
            }
            drop(run);
            assert!(cleanup.end().is_none());
            assert_eq!(cleanup.unregister(), match scenario {
                0 => None,
                1 => Some(&Unregister::Attempted(Ok(()))),
                _ => Some(&Unregister::MissingReceipt),
            });
            assert_eq!(cleanup.destroy(), (scenario > 0).then_some(&Destroy::Attempted(Ok(()))));
            assert_eq!(cleanup.class(), (scenario > 0).then_some(&Some(Ok(()))));
            assert_eq!(model.recorded_end.get().is_some(), scenario == 2);
            assert!(matches!(release.get(), Some(TrialRelease::Refused(ReleaseRefusal::Abandoned))));
            assert_eq!(model.trace.borrow().iter().filter(|&&e| e == "unregister").count(), usize::from(scenario > 0));
        }
    }
    fn key_trial_drains_once_in_original_owner_after_orderly_or_interrupted_control() {
        for terminal in [Terminal::Control, Terminal::Error] {
            let orderly = matches!(terminal, Terminal::Control);
            let model = Rc::new(Model::default());
            let mut listener = Cell::new(false);
            let (cleanup, release, run) = start_trial(model.clone(), &listener, terminal, deadline());
            let retired = run.await;
            assert!(match model.recorded_end.get() {
                Some(Ok(KeyTrialEnd::MatchingUp)) => orderly,
                Some(Err(SessionFailure::EndOfControl)) => !orderly,
                _ => false,
            });
            assert!(matches!(model.recorded_down.get(), Some(KeyDownAccounting::Recorded)));
            assert!(cleanup.get().is_none());
            assert!(release.get().is_none());
            let exclusive = &mut listener;
            retired.finish_fixture(
                |_| true,
                |window| {
                    assert!(Rc::ptr_eq(&window.model, &model));
                    assert!(window.live && window.class);
                    assert!(window.state().retired.get());
                    assert!(model.old_route.borrow().as_ref().unwrap().is_retired());
                    assert_eq!(*model.trace.borrow(), ["register class", "create", "attach", "poll", "retire", "unregister", "receipt"]);
                    assert!(!exclusive.replace(true));
                    model.log("up");
                    Ok(())
                },
            );
            assert!(matches!(release.get(), Some(TrialRelease::Released)));
            assert!(cleanup.get().is_some_and(|result| result.is_clean()));
            assert_eq!(&model.trace.borrow()[6..], ["receipt", "up", "destroy", "unregister class"]);
        }
    }

    fn key_trial_ready_teardown_and_reentrant_sample_do_not_release_a_lost_owner() {
        for ready_loss in [false, true] {
            let model = Rc::new(Model::default());
            if ready_loss {
                model.during_unregister.set(Some(Event::Lost));
            }
            let listener = Cell::new(false);
            let (cleanup, release, run) = start_trial(model.clone(), &listener, Terminal::Control, deadline());
            run.await.finish_fixture(
                |_| {
                    assert!(!ready_loss, "no sample for a lost owner");
                    model.callback(Event::Lost);
                    true
                },
                |_| panic!("no effect after owner loss"),
            );
            assert_eq!(model.polls.get(), 1);
            assert!(matches!(model.recorded_end.get(), Some(Ok(KeyTrialEnd::MatchingUp))));
            assert!(matches!(model.recorded_down.get(), Some(KeyDownAccounting::Recorded)));
            assert!(matches!(release.get(), Some(TrialRelease::Refused(ReleaseRefusal::OwnerIneligible))));
            let cleanup = cleanup.get().expect("independent cleanup result");
            assert_eq!(cleanup.unregister, Unregister::Attempted(Ok(())));
            assert_eq!(cleanup.destroy, Destroy::SkippedWindowLost);
            assert_eq!(cleanup.class, Some(Ok(())));
        }
    }

    fn key_trial_pending_cancellation_and_unwind_keep_independent_receipts() {
        let listener = Cell::new(false);
        let model = Rc::new(Model::default());
        let (cleanup, release, run) = start_trial(model.clone(), &listener, Terminal::Pending, deadline());
        let mut run = Box::pin(run);
        assert!(run.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
        drop(run);
        assert_eq!(model.polls.get(), 1);
        assert!(model.recorded_end.get().is_none());
        assert!(matches!(model.recorded_down.get(), Some(KeyDownAccounting::Recorded)));
        assert!(matches!(release.get(), Some(TrialRelease::Refused(ReleaseRefusal::Abandoned))));
        assert!(cleanup.get().is_some_and(|result| result.is_clean()));
        retired(&model, 1);

        let model = Rc::new(Model::default());
        let (cleanup, release, run) = start_trial(model.clone(), &listener, Terminal::Control, deadline());
        let window = run.await;
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            window.finish_fixture(|_| true, |_| panic!("uncertain up"));
        })).is_err());
        assert!(matches!(model.recorded_end.get(), Some(Ok(KeyTrialEnd::MatchingUp))));
        assert!(matches!(release.get(), Some(TrialRelease::Refused(ReleaseRefusal::DrainInterrupted))));
        assert!(cleanup.get().is_some_and(|result| result.is_clean()));
        retired(&model, 1);
    }

    fn key_trial_observed_stop_wakes_but_does_not_authorize_release() {
        let model = Rc::new(Model::default());
        let listener = Cell::new(false);
        let (cleanup, release, run) = start_trial(model.clone(), &listener, Terminal::Pending, deadline());
        let mut run = Box::pin(run);
        assert!(run.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
        model.messages.borrow_mut().push_back(Event::Lock);
        run.await.finish_fixture(|_| panic!("notification already vetoes release"), |_| panic!("not authority"));
        assert_eq!(model.polls.get(), 2);
        assert!(matches!(model.recorded_end.get(), Some(Ok(KeyTrialEnd::LocalStop))));
        assert!(matches!(release.get(), Some(TrialRelease::Refused(ReleaseRefusal::OwnerIneligible))));
        assert!(cleanup.get().is_some_and(|result| result.is_clean()));
        retired(&model, 2);
    }

    fn key_trial_closed_fault_or_deadline_never_repolls_or_drains() {
        for event in [Some(Event::Close), Some(Event::CallbackPanic), None] {
            let model = Rc::new(Model::default());
            let listener = Cell::new(false);
            let until = if event.is_none() { Instant::now() + PUMP_INTERVAL * 3 } else { deadline() };
            let (cleanup, release, run) = start_trial(model.clone(), &listener, Terminal::Pending, until);
            let mut run = Box::pin(run);
            assert!(run.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
            if let Some(event) = event {
                model.messages.borrow_mut().push_back(event);
            }
            run.await.finish_fixture(|_| panic!("owner veto already latched"), |_| panic!("no effect"));
            assert_eq!(model.polls.get(), 1);
            assert!(model.recorded_end.get().is_none());
            assert!(matches!(release.get(), Some(TrialRelease::Refused(ReleaseRefusal::OwnerIneligible))));
            assert!(cleanup.get().is_some_and(|result| result.is_clean()));
        }
    }
    fn key_trial_refuses_unsettled_registration_and_wrong_desktop() {
        for failure in [None, Some(Failure::Unregister)] {
            let model = Rc::new(Model { teardown_failure: failure.is_some(), ..Default::default() });
            let listener = Cell::new(false);
            let (cleanup, release, run) = start_trial(model.clone(), &listener, Terminal::Control, deadline());
            run.await.finish_fixture(
                |_| { assert!(failure.is_none(), "no sample after unregister failure"); false },
                |_| panic!("no effect without registration retirement and a current input owner"),
            );
            assert!(matches!(model.recorded_end.get(), Some(Ok(KeyTrialEnd::MatchingUp))));
            assert!(matches!(model.recorded_down.get(), Some(KeyDownAccounting::Recorded)));
            let expected = if failure.is_some() { ReleaseRefusal::RegistrationUnsettled } else { ReleaseRefusal::OwnerIneligible };
            assert!(matches!(release.get(), Some(TrialRelease::Refused(reason)) if *reason == expected));
            assert_eq!(cleanup.get().unwrap().unregister, Unregister::Attempted(failure.map_or(Ok(()), Err)));
            assert_eq!(model.polls.get(), 1);
        }
    }

    fn key_trial_failed_up_and_abandoned_retired_guard_have_distinct_receipts() {
        for attempt in [false, true] {
            let model = Rc::new(Model::default());
            let listener = Cell::new(false);
            let (cleanup, release, run) = start_trial(model.clone(), &listener, Terminal::Control, deadline());
            let window = run.await;
            if attempt {
                window.finish_fixture(|_| true, |window| {
                    assert!(window.live);
                    window.model.log("up");
                    Err(union_net::KeyCleanupError::UpUncertain(Failure::Destroy))
                });
                assert!(matches!(release.get(), Some(TrialRelease::AttemptFailed(KeyCleanupError::UpUncertain(Failure::Destroy)))));
                assert_eq!(&model.trace.borrow()[6..], ["receipt", "up", "destroy", "unregister class"]);
            } else {
                drop(window);
                assert!(matches!(release.get(), Some(TrialRelease::Refused(ReleaseRefusal::Abandoned))));
                retired(&model, 1);
            }
            assert!(matches!(model.recorded_end.get(), Some(Ok(KeyTrialEnd::MatchingUp))));
            assert!(cleanup.get().is_some_and(|result| result.is_clean()));
            assert_eq!(model.polls.get(), 1);
        }
    }
    }
    impl RetiredTrial<TestWindow, Failure, Failure> {
        fn finish_fixture(
            self,
            sample: impl FnMut(&TestWindow) -> bool,
            attempt: impl FnOnce(&TestWindow) -> Result<(), KeyCleanupError<Failure>>,
        ) {
            struct Custody;
            impl TrialReleaseCustody<Failure> for Custody {
                type Pending = ();
                fn attempt(
                    &mut self,
                    up: impl FnOnce(union_core::lease::Key) -> KeyUpAttempt<Failure>,
                ) -> Result<ReleaseAttempt<()>, KeyCleanupError<Failure>> {
                    match up(SHIFT) {
                        KeyUpAttempt::Vetoed => Err(KeyCleanupError::Ineligible),
                        KeyUpAttempt::Uncertain(error) => Err(KeyCleanupError::UpUncertain(error)),
                        KeyUpAttempt::Refused(error) => Err(KeyCleanupError::UpRefused(error)),
                        KeyUpAttempt::Accepted => Ok(ReleaseAttempt::Pending(())),
                    }
                }
                fn settle(self, _: QualifiedKeyRelease<()>) -> Result<(), KeyReleaseConfirmError> {
                    Ok(())
                }
            }
            let mut attempt = Some(attempt);
            self.finish(
                Custody,
                sample,
                |window, _| match attempt.take().unwrap()(window) {
                    Ok(()) => KeyUpAttempt::Accepted,
                    Err(KeyCleanupError::UpUncertain(error)) => KeyUpAttempt::Uncertain(error),
                    Err(other) => panic!("unexpected fixture outcome: {other:?}"),
                },
                |_, _, _| UpObservation::Matched,
            );
        }
    }
    const SHIFT: union_core::lease::Key = union_core::lease::Key {
        scan: 0x2a,
        extended: false,
    };

    struct ReleaseDouble<'a> {
        model: &'a Model,
        exclusive: &'a Cell<bool>,
        empty: bool,
        wrong: bool,
        settlement_error: Option<KeyReleaseConfirmError>,
    }

    impl TrialReleaseCustody<Failure> for ReleaseDouble<'_> {
        type Pending = union_core::lease::Key;
        fn attempt(
            &mut self,
            up: impl FnOnce(union_core::lease::Key) -> KeyUpAttempt<Failure>,
        ) -> Result<ReleaseAttempt<Self::Pending>, KeyCleanupError<Failure>> {
            assert!(self.model.state.route.try_borrow_mut().is_ok());
            assert!(!self.exclusive.replace(true));
            let _in_borrow = ReleaseBorrow(self.exclusive);
            if self.wrong {
                return Err(KeyCleanupError::WrongTrial);
            }
            if self.empty {
                return Ok(ReleaseAttempt::Empty);
            }
            match up(SHIFT) {
                KeyUpAttempt::Accepted => Ok(ReleaseAttempt::Pending(SHIFT)),
                KeyUpAttempt::Vetoed => Err(KeyCleanupError::Ineligible),
                KeyUpAttempt::Refused(e) => Err(KeyCleanupError::UpRefused(e)),
                KeyUpAttempt::Uncertain(e) => Err(KeyCleanupError::UpUncertain(e)),
            }
        }
        fn settle(
            self,
            qualified: QualifiedKeyRelease<Self::Pending>,
        ) -> Result<(), KeyReleaseConfirmError> {
            assert_eq!(qualified.into_pending(), SHIFT);
            assert!(!self.exclusive.get());
            self.model.log("settle");
            self.settlement_error.map_or(Ok(()), Err)
        }
    }

    struct ReleaseBorrow<'a>(&'a Cell<bool>);
    impl Drop for ReleaseBorrow<'_> {
        fn drop(&mut self) {
            self.0.set(false);
        }
    }

    time_only_tests! {
    fn confirm_once_owner_observes_only_after_borrow_ends_and_before_destroy() {
        for mode in 0..10 {
            let model = Rc::new(Model::default());
            let listener = Cell::new(false);
            let (cleanup, release, run) = start_trial(model.clone(), &listener, Terminal::Control, deadline());
            let retired = run.await;
            let exclusive = Cell::new(false);
            let custody = ReleaseDouble {
                model: &model,
                exclusive: &exclusive,
                empty: mode == 7,
                wrong: mode == 8,
                settlement_error: (mode == 9).then_some(KeyReleaseConfirmError::WrongAttestor),
            };
            let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                retired.finish(custody, |_| mode != 6, |window, key| {
                    assert!(exclusive.get(), "one insertion in the attempt borrow");
                    assert_eq!(key, SHIFT);
                    assert!(Rc::ptr_eq(&window.model, &model) && window.same_live());
                    assert_eq!(cleanup.unregister(), Some(&Unregister::Attempted(Ok(()))));
                    assert!(cleanup.destroy().is_none());
                    model.log("up");
                    match mode {
                        4 => KeyUpAttempt::Refused(Failure::Destroy),
                        5 => KeyUpAttempt::Uncertain(Failure::Dispatch),
                        _ => KeyUpAttempt::Accepted,
                    }
                }, |window, key, cutoff| {
                    assert!(!exclusive.get(), "no listener borrow during observation");
                    assert!(window.state().route.try_borrow_mut().is_ok());
                    assert!(model.old_route.borrow().as_ref().unwrap().is_retired());
                    assert!(Rc::ptr_eq(&window.model, &model) && window.same_live());
                    assert!(cleanup.destroy().is_none());
                    assert!(Instant::now() < cutoff);
                    assert_eq!(key, SHIFT);
                    assert_eq!(release.insertion(), Some(UpInsertion::Accepted));
                    assert!(release.get().is_none(), "insertion alone is not settlement");
                    model.log("observe");
                    match mode {
                        0 | 9 => UpObservation::Matched,
                        1 => UpObservation::Absent,
                        2 => { model.callback(Event::Lost); UpObservation::Matched },
                        3 => panic!("collector interrupted"),
                        _ => panic!("cannot collect without an accepted Up"),
                    }
                });
            }));
            assert_eq!(model.polls.get(), 1, "same turn must not drive again");
            assert!(!exclusive.get());
            assert!(matches!(model.recorded_end.get(), Some(Ok(KeyTrialEnd::MatchingUp))));
            assert!(matches!(model.recorded_down.get(), Some(KeyDownAccounting::Recorded)));
            assert_eq!(unwind.is_err(), mode == 3);
            let trace = model.trace.borrow();
            let stages = &trace[5..];
            match mode {
                0 => {
                    assert_eq!(stages, ["unregister", "receipt", "up", "observe", "settle", "destroy", "unregister class"]);
                    assert!(matches!(release.get(), Some(TrialRelease::Released)));
                }
                1 => assert!(matches!(release.get(), Some(TrialRelease::Refused(ReleaseRefusal::DeliveryUnconfirmed)))),
                2 => assert!(matches!(release.get(), Some(TrialRelease::Refused(ReleaseRefusal::OwnerIneligible)))),
                3 => assert!(matches!(release.get(), Some(TrialRelease::Refused(ReleaseRefusal::ObservationInterrupted)))),
                4 => assert!(matches!(release.get(), Some(TrialRelease::AttemptFailed(KeyCleanupError::UpRefused(Failure::Destroy))))),
                5 => assert!(matches!(release.get(), Some(TrialRelease::AttemptFailed(KeyCleanupError::UpUncertain(Failure::Dispatch))))),
                6 => assert!(matches!(release.get(), Some(TrialRelease::Refused(ReleaseRefusal::OwnerIneligible)))),
                7 => assert!(matches!(release.get(), Some(TrialRelease::NoEffectOwed))),
                8 => assert!(matches!(release.get(), Some(TrialRelease::AttemptFailed(KeyCleanupError::WrongTrial)))),
                9 => {
                    assert!(matches!(release.get(), Some(TrialRelease::SettlementFailed(KeyReleaseConfirmError::WrongAttestor))));
                    assert!(matches!(release.observation(), Some(UpObservation::Matched)));
                    assert_eq!(stages, ["unregister", "receipt", "up", "observe", "settle", "destroy", "unregister class"]);
                }
                _ => unreachable!(),
            }
            assert_eq!(stages.contains(&"up"), mode < 6 || mode == 9);
            assert_eq!(stages.contains(&"observe"), mode < 4 || mode == 9);
            assert_eq!(stages.contains(&"settle"), matches!(mode, 0 | 9));
            assert_eq!(cleanup.destroy(), Some(&if mode == 2 { Destroy::SkippedWindowLost } else { Destroy::Attempted(Ok(())) }));
            assert_eq!(cleanup.class(), Some(&Some(Ok(()))));
            if mode < 4 || mode == 9 { assert_eq!(release.insertion(), Some(UpInsertion::Accepted)); }
        }
    }
    }

    time_only_tests! {
    fn trial_receipts_original_owner_collects_pair_only_outside_release_borrow() {
        use key_receipts::{Collector, Fields, Verdict};
        let model = Rc::new(Model::default());
        let listener = Cell::new(false);
        let (cleanup, release, run) = start_trial(model.clone(), &listener, Terminal::Control, deadline());
        let retired = run.await;
        let collector = Collector::new(19);
        collector.bind(7);
        let custody = ReleaseDouble { model: &model, exclusive: &listener, empty: false, wrong: false, settlement_error: None };
        retired.finish(custody, |_| true, |window, key| {
            assert!(listener.get());
            assert!(Rc::ptr_eq(&window.model, &model));
            assert_eq!(key, SHIFT);
            model.log("up");
            KeyUpAttempt::Accepted
        }, |window, key, cutoff| {
            assert!(!listener.get());
            assert!(window.state().route.try_borrow_mut().is_ok());
            assert!(Rc::ptr_eq(&window.model, &model) && window.same_live());
            assert_eq!(key, SHIFT);
            assert!(Instant::now() < cutoff);
            assert!(cleanup.destroy().is_none());
            assert!(collector.start());
            for up in [false, true] {
                let at = Fields { owner: 7, message: if up { 0x101 } else { 0x100 }, wparam: 0x10,
                    lparam: ((0x2a << 16) | 1 | if up { 0xc000_0000u32 } else { 0 }) as isize };
                assert!(collector.open(11, at));
                assert!(collector.enter(at));
                collector.sourced(at, Ok(()), 19);
                collector.close(11);
            }
            model.log("collect");
            match collector.verdict() { Verdict::Matched => UpObservation::Matched, Verdict::Absent => UpObservation::Absent, Verdict::Mismatched => UpObservation::Mismatched }
        });
        assert!(matches!(release.get(), Some(TrialRelease::Released)));
        assert_eq!(&model.trace.borrow()[5..], ["unregister", "receipt", "up", "collect", "settle", "destroy", "unregister class"]);
    }

    fn owner_compares_delivery_and_keeps_the_actual_observation() {
        for mode in 0..3 {
            let model = Rc::new(Model::default());
            let listener = Cell::new(false);
            let (cleanup, release, run) = start_trial(model.clone(), &listener, Terminal::Control, deadline());
            let custody = ReleaseDouble { model: &model, exclusive: &listener, empty: false, wrong: false, settlement_error: None };
            run.await.finish(custody, |_| true, |_, _| KeyUpAttempt::Accepted, |_, _, _| {
                match mode {
                    0 => UpObservation::Mismatched,
                    1 => UpObservation::Indeterminate(Failure::Dispatch),
                    _ => { model.callback(Event::Lost); UpObservation::Matched },
                }
            });
            assert_eq!(release.insertion(), Some(UpInsertion::Accepted));
            assert!(matches!((mode, release.observation()),
                (0, Some(UpObservation::Mismatched)) | (1, Some(UpObservation::Indeterminate(Failure::Dispatch))) | (2, Some(UpObservation::Matched))));
            let reason = if mode == 2 { ReleaseRefusal::OwnerIneligible } else { ReleaseRefusal::DeliveryUnconfirmed };
            assert!(matches!(release.get(), Some(TrialRelease::Refused(x)) if *x==reason));
            assert!(cleanup.destroy().is_some());
            assert!(!model.trace.borrow().contains(&"settle"));
        }
    }
    }
}

#[cfg(test)]
mod tap_turn_tests {
    use super::key_receipts::{Collector, Fields, PairedDelivery, Verdict};
    use super::*;

    #[test]
    fn paired_receipt_requires_collect_entry_not_just_insertion_or_failure() {
        for count in [0, 1, 2, 3] {
            let delivery = PairedDelivery::default();
            let outcome = TapTurn::default()
                .attempt(
                    19,
                    Instant::now() + Duration::from_secs(1),
                    || true,
                    || Ok(()),
                    |_| count,
                    || delivery.observe(|| Verdict::Absent),
                )
                .unwrap();
            assert_eq!(
                outcome,
                TapEvidence::Attempted {
                    inserted: count,
                    delivery: (count == 2).then_some(Verdict::Absent),
                },
            );
            assert_eq!(delivery.failure_line(false).is_some(), count == 2);
        }
    }

    #[test]
    fn tap_repair_final_native_preflight_precedes_one_fixed_batch() {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        enum Case {
            Clear,
            Partial,
            QuietLoss,
            Held,
            DesktopLoss,
            Sticky,
            Stop,
            Close,
        }
        let mut violations = Vec::new();
        for case in [
            Case::Clear,
            Case::Partial,
            Case::QuietLoss,
            Case::Held,
            Case::DesktopLoss,
            Case::Sticky,
            Case::Stop,
            Case::Close,
        ] {
            let trace = RefCell::new(Vec::new());
            let quiet = Cell::new(false);
            let sticky = Cell::new(false);
            let turn = TapTurn::default();
            let cutoff = Instant::now() + Duration::from_secs(1);
            let result = turn.attempt(
                19,
                cutoff,
                || {
                    tap_preflight(
                        || {
                            trace.borrow_mut().push("dispatch");
                            quiet.set(true);
                            case != Case::QuietLoss
                        },
                        || {
                            trace.borrow_mut().push("preheld");
                            case != Case::Held
                        },
                        || {
                            trace.borrow_mut().push("desktop and focus");
                            sticky.set(true);
                            case != Case::DesktopLoss || !quiet.get()
                        },
                    )
                },
                || {
                    trace.borrow_mut().push("fence");
                    match (sticky.get(), case) {
                        (true, Case::Sticky) => Err(SessionFailure::HostInputIneligible),
                        (true, Case::Stop) => Err(SessionFailure::ShiftTapIncomplete),
                        (true, Case::Close) => Err(SessionFailure::Closed),
                        _ => Ok(()),
                    }
                },
                |batch| {
                    trace.borrow_mut().push("insert");
                    assert_eq!(
                        batch.map(|s| (s.scan, s.up, s.marker)),
                        [(0x2a, false, 19), (0x2a, true, 19)]
                    );
                    if case == Case::Partial { 1 } else { 2 }
                },
                || {
                    trace.borrow_mut().push("deliver");
                    Verdict::Matched
                },
            );
            let (typed, expected): (_, &[_]) = match case {
                Case::Clear => (
                    matches!(
                        result,
                        Ok(TapEvidence::Attempted {
                            inserted: 2,
                            delivery: Some(Verdict::Matched)
                        })
                    ),
                    &[
                        "dispatch",
                        "preheld",
                        "desktop and focus",
                        "fence",
                        "insert",
                        "deliver",
                    ],
                ),
                Case::Partial => (
                    matches!(
                        result,
                        Ok(TapEvidence::Attempted {
                            inserted: 1,
                            delivery: None
                        })
                    ),
                    &[
                        "dispatch",
                        "preheld",
                        "desktop and focus",
                        "fence",
                        "insert",
                    ],
                ),
                Case::QuietLoss => (
                    matches!(result, Ok(TapEvidence::Refused)),
                    &["dispatch", "fence"],
                ),
                Case::Held => (
                    matches!(result, Ok(TapEvidence::Refused)),
                    &["dispatch", "preheld", "fence"],
                ),
                Case::DesktopLoss => (
                    matches!(result, Ok(TapEvidence::Refused)),
                    &["dispatch", "preheld", "desktop and focus", "fence"],
                ),
                Case::Sticky | Case::Stop | Case::Close => (
                    match case {
                        Case::Sticky => matches!(result, Err(SessionFailure::HostInputIneligible)),
                        Case::Stop => matches!(result, Err(SessionFailure::ShiftTapIncomplete)),
                        Case::Close => matches!(result, Err(SessionFailure::Closed)),
                        _ => unreachable!(),
                    },
                    &["dispatch", "preheld", "desktop and focus", "fence"],
                ),
            };
            if !typed || trace.borrow().as_slice() != expected {
                violations.push((case, result, trace.into_inner()));
            }
            assert!(matches!(
                turn.attempt(
                    19,
                    cutoff,
                    || panic!("no repeat preflight"),
                    || panic!("no repeat fence"),
                    |_| panic!("no repeat insert"),
                    || panic!("no repeat delivery")
                ),
                Ok(TapEvidence::Refused)
            ));
        }
        assert!(
            violations.is_empty(),
            "wrong final ordering, terminal, or effect: {violations:?}"
        );
    }

    #[test]
    fn tap_counts_one_fixed_batch_and_only_collects_after_exact_two() {
        for count in [0, 1, 2, 3] {
            let trace = RefCell::new(Vec::new());
            let turn = TapTurn::default();
            let collector = Collector::new(73);
            collector.bind(77);
            let cutoff = Instant::now() + Duration::from_secs(1);
            let outcome = turn
                .attempt(
                    73,
                    cutoff,
                    || true,
                    || Ok(()),
                    |batch| {
                        trace.borrow_mut().push("insert");
                        assert_eq!(
                            batch.map(|s| (s.scan, s.up, s.marker)),
                            [(0x2a, false, 73), (0x2a, true, 73)]
                        );
                        count
                    },
                    || {
                        trace.borrow_mut().push("collect");
                        assert!(collector.start());
                        for (i, (message, bits)) in [(0x100, 0x002a0001_u32), (0x101, 0xc02a0001)]
                            .into_iter()
                            .enumerate()
                        {
                            let fields = Fields {
                                owner: 77,
                                message,
                                wparam: 0x10,
                                lparam: bits as isize,
                            };
                            assert!(collector.open(i + 1, fields));
                            assert!(collector.enter(fields));
                            collector.sourced(fields, Ok(()), 73);
                            collector.close(i + 1);
                        }
                        collector.verdict()
                    },
                )
                .unwrap();
            assert_eq!(
                outcome,
                TapEvidence::Attempted {
                    inserted: count,
                    delivery: (count == 2).then_some(Verdict::Matched)
                }
            );
            assert_eq!(outcome.delivered(), count == 2);
            assert_eq!(
                turn.attempt(
                    73,
                    cutoff,
                    || panic!("retry gate"),
                    || panic!("retry fence"),
                    |_| panic!("retry insertion"),
                    || panic!("retry collection")
                )
                .unwrap(),
                TapEvidence::Refused
            );
            assert_eq!(
                trace.borrow().as_slice(),
                if count == 2 {
                    &["insert", "collect"][..]
                } else {
                    &["insert"][..]
                }
            );
        }
    }

    #[test]
    fn tap_refuses_veto_expiry_and_does_not_promote_insertion() {
        let later = Instant::now() + Duration::from_secs(1);
        for (marker, cutoff, eligible) in [
            (0, later, true),
            (99, Instant::now(), true),
            (99, later, false),
        ] {
            assert_eq!(
                TapTurn::default()
                    .attempt(
                        marker,
                        cutoff,
                        || eligible,
                        || Ok(()),
                        |_| panic!("vetoed"),
                        || panic!("nothing to collect")
                    )
                    .unwrap(),
                TapEvidence::Refused
            );
        }
        for negative in [Verdict::Absent, Verdict::Mismatched] {
            let outcome = TapTurn::default()
                .attempt(99, later, || true, || Ok(()), |_| 2, || negative)
                .unwrap();
            assert_eq!(
                outcome,
                TapEvidence::Attempted {
                    inserted: 2,
                    delivery: Some(negative)
                }
            );
            assert!(!outcome.delivered());
        }
    }
}
