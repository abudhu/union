//! B5 lifetime of one admitted host session on an existing owned window.
//! No window procedure, new session admission, or native input effects.

use crate::windows_lifecycle::{StopSignal, send_stop};
use std::{
    cell::{Cell, RefCell},
    future::Future,
    rc::{Rc, Weak},
};

use union_net::{HostRunOutcome, SessionFailure};

/// The exact trial's irreversible eligibility loss. It is separate from the
/// notification attribution: only the attached adapter can identify a WTS stop.
#[derive(Default)]
pub(super) struct TrialEligibility(Cell<bool>);

impl TrialEligibility {
    pub(super) fn veto(&self) {
        self.0.set(true);
    }

    #[cfg(all(windows, target_arch = "aarch64"))]
    pub(super) fn vetoed(&self) -> bool {
        self.0.get()
    }

    pub(super) fn check(&self, sample: impl FnOnce() -> bool) -> bool {
        if !self.0.get() && !sample() {
            self.veto();
        }
        // The sample itself can reenter dispatch and observe a loss.
        !self.0.get()
    }
}

#[derive(Clone, Copy)]
pub(super) enum NotificationEligibility {
    Inert,
    Loss,
    Unknown,
}

#[derive(Debug)]
#[cfg_attr(
    all(windows, target_arch = "aarch64", not(test)),
    expect(
        dead_code,
        reason = "the B5 window owner reads the separate retirement receipt"
    )
)]
pub(super) struct SessionEnd<R, D = Result<HostRunOutcome, SessionFailure>> {
    pub(super) driver: D,
    pub(super) unregister: R,
}

pub(super) trait WindowRegistration {
    type Error;
    type Retirement;

    fn close(self) -> Self::Retirement;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum NotificationStop {
    Lock,
    Other,
}

/// The exact notification that took this attachment's one-shot, if any.
#[derive(Clone, Default)]
pub(super) struct ObservedStop(Rc<Cell<Option<NotificationStop>>>);

impl ObservedStop {
    pub(super) fn get(&self) -> Option<NotificationStop> {
        self.0.get()
    }
}

// Keep a rejected/unknown sample out of transport stop attribution. The two
// owner predicates are read-only: exact identity vs a known owner terminal.
#[cfg(all(windows, target_arch = "aarch64"))]
pub(super) fn trial_driver_checks<'a>(
    eligibility: &'a TrialEligibility,
    observed: &'a ObservedStop,
    current_owner: &'a impl Fn() -> bool,
    owner_ended: &'a impl Fn() -> bool,
    sample: &'a impl Fn() -> bool,
) -> (impl Fn() -> bool + 'a, impl Fn() -> bool + 'a) {
    let stopped = move || {
        let stopped = observed.get().is_some() || owner_ended();
        if stopped {
            eligibility.veto();
        }
        stopped
    };
    let eligible = move || {
        eligibility
            .check(|| windows_desktop::with_current_owner(|| !stopped() && current_owner(), sample))
    };
    (stopped, eligible)
}

#[cfg(any(test, all(windows, target_arch = "aarch64")))]
pub(crate) mod windows_desktop;

type WindowSlot<A> = RefCell<Option<A>>;

pub(super) struct Events<A>(Weak<WindowSlot<A>>);

impl<A> Clone for Events<A> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<A> Events<A> {
    #[cfg(test)]
    pub(super) fn is_retired(&self) -> bool {
        self.0.upgrade().is_none_or(|slot| slot.borrow().is_none())
    }

    #[cfg(test)]
    pub(super) fn deliver(&self, take_stop: impl FnOnce(&mut A) -> Option<StopSignal>) {
        self.forward(take_stop, || {});
    }

    #[cfg(test)]
    pub(super) fn deliver_observed(
        &self,
        take_stop: impl FnOnce(&mut A) -> Option<StopSignal>,
        observed: &ObservedStop,
        kind: NotificationStop,
    ) {
        self.deliver_classified(take_stop, observed, kind, || {});
    }

    pub(super) fn deliver_classified(
        &self,
        take_stop: impl FnOnce(&mut A) -> Option<StopSignal>,
        observed: &ObservedStop,
        kind: NotificationStop,
        before_wake: impl FnOnce(),
    ) -> NotificationEligibility {
        self.forward(take_stop, || {
            observed.0.set(Some(kind));
            before_wake();
        })
    }

    fn forward(
        &self,
        take_stop: impl FnOnce(&mut A) -> Option<StopSignal>,
        consumed: impl FnOnce(),
    ) -> NotificationEligibility {
        let Some(slot) = self.0.upgrade() else {
            return NotificationEligibility::Unknown;
        };
        let signal = {
            let mut slot = slot.borrow_mut();
            let Some(owner) = slot.as_mut() else {
                return NotificationEligibility::Unknown;
            };
            take_stop(owner)
        };
        // Only extraction of the original sender is evidence. Publish it
        // before wake, with no route borrow and no I/O on the callback stack.
        if signal.is_some() {
            consumed();
            // Sending can synchronously reenter this route through the waker.
            send_stop(signal);
            NotificationEligibility::Loss
        } else {
            NotificationEligibility::Inert
        }
    }
}

struct Registration<A: WindowRegistration>(Rc<WindowSlot<A>>);

impl<A: WindowRegistration> Registration<A> {
    fn unregister(&self) -> Option<A::Retirement> {
        // Detach the route and end the borrow before the native call. A
        // reentrant notification during unregister sees an empty slot.
        let owner = self.0.borrow_mut().take();
        owner.map(A::close)
    }
}

impl<A: WindowRegistration> Drop for Registration<A> {
    fn drop(&mut self) {
        // The adapter publishes the sole attempt in its retirement receipt.
        let _ = self.unregister();
    }
}

pub(super) struct Attached<Drive, A: WindowRegistration> {
    // Before the first poll, the captured self drops in field order.
    drive: Drive,
    registration: Registration<A>,
}

impl<Drive, A> Attached<Drive, A>
where
    Drive: Future,
    A: WindowRegistration,
{
    pub(super) async fn run(self) -> SessionEnd<A::Retirement, Drive::Output> {
        let Self {
            registration,
            drive,
        } = self;
        // Await by value: the nested future drops before unregister on Ready,
        // and before the registration local when cancelled while suspended.
        let driver = drive.await;
        let unregister = registration.unregister().expect("attached registration");
        SessionEnd { driver, unregister }
    }
}

type Binding<A, Drive, Receipt> = (Events<A>, Attached<Drive, A>, Receipt);

pub(super) fn bind<C, A, S, R, F>(
    connection: C,
    attach: impl FnOnce() -> Result<(A, S, R), A::Error>,
    drive: impl FnOnce(C, S) -> F,
) -> Result<Binding<A, F, R>, A::Error>
where
    A: WindowRegistration,
    F: Future,
{
    let (window, stop, receipt) = attach()?;
    let slot = Rc::new(RefCell::new(Some(window)));
    let events = Events(Rc::downgrade(&slot));
    let attached = Attached {
        drive: drive(connection, stop),
        registration: Registration(slot),
    };
    Ok((events, attached, receipt))
}

// Attach can return a typed error while bind still owns the unadmitted
// connection and unused drive/effect captures. Publish it before `?` in bind.
pub(super) fn bind_trial<C, A, S, R, F>(
    connection: C,
    attach: impl FnOnce() -> Result<(A, S, R), A::Error>,
    drive: impl FnOnce(C, S) -> F,
    record_failure: impl FnOnce(&A::Error),
) -> Result<Binding<A, F, R>, A::Error>
where
    A: WindowRegistration,
    F: Future,
{
    bind(connection, || attach().inspect_err(record_failure), drive)
}

#[cfg(all(windows, target_arch = "aarch64"))]
pub(super) mod native {
    use super::{
        Events, NotificationEligibility, NotificationStop, ObservedStop, SessionEnd,
        TrialEligibility, WindowRegistration, bind, bind_trial, trial_driver_checks,
        windows_desktop,
    };
    use crate::windows_lifecycle::{
        Retirement, Unregistration, WindowLiveness,
        native::{Failure, OwnedWindowLifecycle},
    };
    use std::{cell::Cell, future::Future, rc::Rc};
    use union_core::lease::Key;
    use union_net::{HostConnection, KeyDownEffect, KeyTrialRun};
    use windows::Win32::{
        Foundation::{HANDLE, HWND, LPARAM, WPARAM},
        UI::WindowsAndMessaging::{WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK},
    };

    impl WindowRegistration for OwnedWindowLifecycle {
        type Error = Failure;
        type Retirement = Unregistration<Failure>;

        fn close(self) -> Self::Retirement {
            OwnedWindowLifecycle::close(self)
        }
    }

    /// Stop-only route for this attachment. After retirement it is inert, even
    /// if the owner subsequently binds another session to the same window.
    pub(crate) struct WindowEvents(Events<OwnedWindowLifecycle>, ObservedStop);

    impl Clone for WindowEvents {
        fn clone(&self) -> Self {
            Self(self.0.clone(), self.1.clone())
        }
    }

    impl WindowEvents {
        pub(crate) fn observe(
            &self,
            window: HWND,
            message: u32,
            wparam: WPARAM,
            lparam: LPARAM,
            eligibility: &TrialEligibility,
        ) -> NotificationEligibility {
            // This labels evidence, not policy: only the adapter classifies
            // the notification and can extract this exact attachment's stop.
            let kind = if message == WM_WTSSESSION_CHANGE && wparam.0 == WTS_SESSION_LOCK as usize {
                NotificationStop::Lock
            } else {
                NotificationStop::Other
            };
            self.0.deliver_classified(
                |owner| owner.take_notification_stop(window, message, wparam, lparam),
                &self.1,
                kind,
                || eligibility.veto(),
            )
        }
    }

    type WindowBinding<Drive> = (WindowEvents, Drive, Retirement<Failure>);

    /// Attach on the owner thread, then drive exactly this already-admitted
    /// connection on that thread. No work is spawned. Keep the receipt on the
    /// owner thread to inspect unregister on cancellation as well as completion.
    /// A local stop does not confirm OS input release. `current_owner` must
    /// verify the exact window/thread and sticky local vetoes without FFI or
    /// retaining a dispatch borrow. Observe only for Acquire or while leased.
    ///
    /// The future must be polled or cancelled outside notification forwarding.
    /// Its waker must schedule a poll, not poll or cancel inline, even if it
    /// synchronously dispatches another notification.
    ///
    /// # Safety
    /// `window` must be a live, ordinary top-level Union HWND owned by this
    /// thread. Exclusively own its notification registration and supply this
    /// exact instance's sticky witness for unexpected destruction, including
    /// reentrant dispatch during registration or teardown. Do not leak the
    /// future or reuse the HWND after an unregister failure. Route only actual
    /// dispatch for this window's current attachment on its owner thread.
    ///
    /// The window owner must copy out the route and release all borrows of its
    /// dispatch state before forwarding. Separately, it must keep that state
    /// unborrowed throughout this call (including native registration), every
    /// poll (including ready teardown), and any cancellation/drop of the future
    /// (including before its first poll): registration and unregister can
    /// reenter dispatch. The caller must enforce and verify this at the actual
    /// owner call sites and remains responsible for FFI unwind containment and
    /// later HWND destruction.
    pub(crate) unsafe fn attach_guarded<'a>(
        window: HWND,
        liveness: WindowLiveness,
        connection: HostConnection<'a>,
        observed: ObservedStop,
        current_owner: impl Fn() -> bool + 'a,
    ) -> Result<
        WindowBinding<impl Future<Output = SessionEnd<Unregistration<Failure>>> + 'a>,
        Failure,
    > {
        let stops = observed.clone();
        let (events, drive, receipt) = bind(
            connection,
            // SAFETY: the owner supplies the exact HWND and loss witness,
            // including for reentrant callbacks and cancellation.
            move || unsafe { OwnedWindowLifecycle::attach(window, liveness) },
            move |connection, stop| {
                connection.run_until_local_stop_guarded(stop, move || {
                    windows_desktop::with_current_owner(
                        || current_owner() && stops.get().is_none(),
                        windows_desktop::native::interactive,
                    )
                })
            },
        )?;
        Ok((WindowEvents(events, observed), drive.run(), receipt))
    }

    use super::SessionFailure;
    use key_trial::TrialOwnerChecks;
    use tokio::time::Instant;
    use union_net::{ShiftTapHost, ShiftTapHostAcquire};

    type TapWindowEnd = SessionEnd<Unregistration<Failure>, Result<(), SessionFailure>>;

    /// Same exact HWND, reentrancy, lifetime and wake contract as attach_guarded.
    pub(crate) unsafe fn attach_shift_tap<'a>(
        window: HWND,
        liveness: WindowLiveness,
        (connection, acquire_trace): (ShiftTapHost<'a>, &'a mut ShiftTapHostAcquire),
        deadline: Instant,
        owner: TrialOwnerChecks<impl Fn() -> bool + 'a, impl Fn() -> bool + 'a>,
        record_failure: impl FnOnce(&Failure),
        effects: (
            impl Fn(Instant) -> bool + 'a,
            impl FnOnce(
                Instant,
                &dyn Fn() -> Result<(), SessionFailure>,
            ) -> Result<bool, SessionFailure>
            + 'a,
        ),
    ) -> Result<WindowBinding<impl Future<Output = TapWindowEnd> + 'a>, Failure> {
        let observed = ObservedStop::default();
        let stops = observed.clone();
        let (sample, tap) = effects;
        let (events, drive, receipt) = bind_trial(
            connection,
            // SAFETY: caller keeps this exact HWND/thread live and does not
            // hold WndProc dispatch borrows across registration or teardown.
            move || unsafe { OwnedWindowLifecycle::attach(window, liveness) },
            move |connection, stop| async move {
                let (stopped, _) = trial_driver_checks(
                    &owner.eligibility,
                    &stops,
                    &owner.current,
                    &owner.ended,
                    &|| true,
                );
                let eligible = |cutoff| {
                    owner.eligibility.check(|| {
                        windows_desktop::with_current_owner(
                            || !stopped() && (owner.current)(),
                            || sample(cutoff),
                        )
                    })
                };
                connection
                    .run_with_acquire_trace(
                        (deadline.into_std(), Some(acquire_trace)),
                        stop,
                        &stopped,
                        || owner.eligibility.vetoed() || !(owner.current)(),
                        eligible,
                        |cutoff, final_check| tap(Instant::from_std(cutoff), final_check),
                    )
                    .await
            },
            record_failure,
        )?;
        Ok((WindowEvents(events, observed), drive.run(), receipt))
    }

    #[allow(dead_code, reason = "no native key trial caller is enabled")]
    pub(crate) mod key_trial {
        use super::*;

        /// Sticky identity of the ordinary owner thread's input desktop. Once
        /// qualified through the existing full check, use only local sampling
        /// while a key might be held. The private adapter must also prove that
        /// this exact HWND is the intended current recipient, not just live.
        pub(crate) struct TrialDesktop {
            desktop: Cell<Option<HANDLE>>,
            eligibility: Rc<TrialEligibility>,
        }

        impl TrialDesktop {
            pub(crate) fn new(eligibility: Rc<TrialEligibility>) -> Self {
                Self {
                    desktop: Cell::new(None),
                    eligibility,
                }
            }

            pub(crate) fn observe(&self, recipient: impl FnOnce() -> bool) -> bool {
                self.eligibility.check(|| {
                    let Some(desktop) = windows_desktop::native::ordinary_desktop() else {
                        return false;
                    };
                    let current = self.desktop.get();
                    if current.is_some_and(|current| current != desktop)
                        || (current.is_none() && !windows_desktop::native::interactive())
                        || windows_desktop::native::ordinary_desktop() != Some(desktop)
                        || !windows_desktop::native::receives_input(desktop)
                        || !recipient()
                    {
                        return false;
                    }
                    self.desktop.set(Some(desktop));
                    true
                })
            }

            pub(crate) fn recheck(&self, recipient: impl FnOnce() -> bool) -> bool {
                self.eligibility
                    .check(|| self.desktop.get().is_some() && self.observe(recipient))
            }
        }

        pub(crate) struct TrialOwnerChecks<Current, Ended> {
            pub(crate) eligibility: Rc<TrialEligibility>,
            pub(crate) current: Current,
            pub(crate) ended: Ended,
        }

        /// Same safety and wake contract as `attach_guarded`. Neither ordinary
        /// admission nor a lifecycle wake proves post-retirement eligibility.
        pub(crate) unsafe fn attach_key_trial<'a>(
            window: HWND,
            liveness: WindowLiveness,
            connection: HostConnection<'a>,
            observation: (ObservedStop, impl FnOnce(&Failure)),
            owner: TrialOwnerChecks<impl Fn() -> bool + 'a, impl Fn() -> bool + 'a>,
            request: KeyTrialRun,
            effects: (
                impl Fn() -> bool + 'a,
                impl FnMut(Key) -> KeyDownEffect + 'a,
            ),
        ) -> Result<
            WindowBinding<impl Future<Output = SessionEnd<Unregistration<Failure>, ()>> + 'a>,
            Failure,
        > {
            let (observed, record_failure) = observation;
            let (sample, down) = effects;
            let stops = observed.clone();
            let (events, drive, receipt) = bind_trial(
                connection,
                // SAFETY: same exact owner, registration and liveness contract.
                move || unsafe { OwnedWindowLifecycle::attach(window, liveness) },
                move |connection, stop| async move {
                    let (stopped, eligible) = trial_driver_checks(
                        &owner.eligibility,
                        &stops,
                        &owner.current,
                        &owner.ended,
                        &sample,
                    );
                    connection
                        .run_key_trial(request, stop, stopped, eligible, down)
                        .await;
                },
                record_failure,
            )?;
            Ok((WindowEvents(events, observed), drive.run(), receipt))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::OnceCell,
        pin::Pin,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Context, Poll, Wake, Waker},
    };
    use tokio::sync::oneshot;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Failure {
        Attach,
        Unregister,
    }

    type Trace = Rc<RefCell<Vec<(&'static str, u8)>>>;
    type Receipt = Rc<OnceCell<Result<(), Failure>>>;
    type TestEnd = SessionEnd<Result<(), Failure>>;
    type TestBinding<Drive> = (Events<Owner>, Pin<Box<Drive>>, Receipt);

    struct Owner {
        window: u8,
        sender: Option<oneshot::Sender<()>>,
        unregister: Result<(), Failure>,
        receipt: Receipt,
        trace: Trace,
        reenter: Option<Box<dyn FnOnce()>>,
    }

    impl Owner {
        fn observe(&mut self, window: u8) -> Option<StopSignal> {
            if self.window == window {
                self.owner_lost()
            } else {
                None
            }
        }

        fn owner_lost(&mut self) -> Option<StopSignal> {
            let signal = self.sender.take();
            if signal.is_some() {
                self.trace.borrow_mut().push(("signal", self.window));
            }
            signal
        }
    }

    impl WindowRegistration for Owner {
        type Error = Failure;
        type Retirement = Result<(), Failure>;

        fn close(mut self) -> Result<(), Failure> {
            send_stop(self.owner_lost());
            self.trace.borrow_mut().push(("unregister", self.window));
            if let Some(reenter) = self.reenter.take() {
                reenter();
            }
            self.receipt.set(self.unregister).unwrap();
            self.unregister
        }
    }

    struct Session {
        id: u8,
        trace: Trace,
    }

    impl Drop for Session {
        fn drop(&mut self) {
            self.trace.borrow_mut().push(("retire session", self.id));
        }
    }

    struct ScriptedDrive {
        session: Session,
        stop: oneshot::Receiver<()>,
        terminal: Option<Result<HostRunOutcome, SessionFailure>>,
    }

    impl Future for ScriptedDrive {
        type Output = Result<HostRunOutcome, SessionFailure>;

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            let session = &self.session;
            session.trace.borrow_mut().push(("poll", session.id));
            if Pin::new(&mut self.stop).poll(cx).is_ready() {
                return Poll::Ready(Ok(HostRunOutcome::LocalStop));
            }
            self.terminal.take().map_or(Poll::Pending, Poll::Ready)
        }
    }

    impl Drop for ScriptedDrive {
        fn drop(&mut self) {
            let session = &self.session;
            session.trace.borrow_mut().push(("drop drive", session.id));
        }
    }

    fn make_session(
        trace: &Trace,
        window: u8,
        id: u8,
        terminal: Option<Result<HostRunOutcome, SessionFailure>>,
        unregister: Result<(), Failure>,
        reenter: Option<Box<dyn FnOnce()>>,
    ) -> TestBinding<impl Future<Output = TestEnd> + use<>> {
        let (events, drive, receipt) = bind(
            Session {
                id,
                trace: Rc::clone(trace),
            },
            move || {
                trace.borrow_mut().push(("attach", window));
                let (sender, stop) = oneshot::channel();
                let receipt = Receipt::default();
                let owner = Owner {
                    window,
                    sender: Some(sender),
                    unregister,
                    receipt: Rc::clone(&receipt),
                    trace: Rc::clone(trace),
                    reenter,
                };
                Ok((owner, stop, receipt))
            },
            |session, stop| {
                trace.borrow_mut().push(("make drive", session.id));
                ScriptedDrive {
                    session,
                    stop,
                    terminal,
                }
            },
        )
        .unwrap();
        (events, Box::pin(drive.run()), receipt)
    }

    fn poll<F: Future>(drive: Pin<&mut F>) -> Poll<F::Output> {
        drive.poll(&mut Context::from_waker(Waker::noop()))
    }

    fn end<F: Future<Output = TestEnd>>(drive: Pin<&mut F>) -> TestEnd {
        match poll(drive) {
            Poll::Ready(end) => end,
            Poll::Pending => panic!("expected a retired session"),
        }
    }

    thread_local! {
        static WAKE_ROUTE: RefCell<Option<Events<Owner>>> = const { RefCell::new(None) };
    }

    #[derive(Default)]
    struct NestedWake(AtomicUsize);

    impl Wake for NestedWake {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            // Mark a later poll due, then dispatch synchronously without polling.
            assert_eq!(self.0.fetch_add(1, Ordering::Relaxed), 0);
            let route = WAKE_ROUTE.with(|slot| slot.borrow_mut().take()).unwrap();
            let mut forwarded = 0;
            for window in [1, 2] {
                route.deliver(|owner| {
                    forwarded += 1;
                    assert!(owner.sender.is_none(), "stop was not consumed before wake");
                    owner.observe(window)
                });
            }
            assert_eq!(forwarded, 2, "nested notifications must reach the owner");
        }
    }

    fn check_synchronous_wake_reentry(explicit_loss: bool) {
        let trace = Trace::default();
        let (events, mut drive, receipt) = make_session(&trace, 1, 41, None, Ok(()), None);
        let wake = Arc::new(NestedWake::default());
        let waker = Waker::from(Arc::clone(&wake));
        let mut cx = Context::from_waker(&waker);
        assert!(drive.as_mut().poll(&mut cx).is_pending());
        WAKE_ROUTE.with(|slot| {
            assert!(
                slot.borrow_mut()
                    .replace(Events(events.0.clone()))
                    .is_none()
            );
        });

        if explicit_loss {
            events.deliver(Owner::owner_lost);
        } else {
            events.deliver(|owner| owner.observe(1));
        }
        assert_eq!(wake.0.load(Ordering::Relaxed), 1);
        assert!(receipt.get().is_none());
        assert_eq!(
            *trace.borrow(),
            [
                ("attach", 1),
                ("make drive", 41),
                ("poll", 41),
                ("signal", 1)
            ]
        );

        let result = end(drive.as_mut());
        assert!(matches!(result.driver, Ok(HostRunOutcome::LocalStop)));
        assert_eq!(result.unregister, Ok(()));
        drop(drive);
        assert_eq!(receipt.get(), Some(&Ok(())));
        assert_eq!(
            *trace.borrow(),
            [
                ("attach", 1),
                ("make drive", 41),
                ("poll", 41),
                ("signal", 1),
                ("poll", 41),
                ("drop drive", 41),
                ("retire session", 41),
                ("unregister", 1),
            ]
        );
    }

    #[test]
    fn synchronous_wake_reentry_from_same_window_notification() {
        check_synchronous_wake_reentry(false);
    }

    #[test]
    fn synchronous_wake_reentry_from_explicit_owner_loss() {
        check_synchronous_wake_reentry(true);
    }

    #[test]
    fn lock_stops_only_the_bound_session() {
        let trace = Trace::default();
        let (a, mut first, receipt_a) = make_session(&trace, 1, 41, None, Ok(()), None);
        let (b, mut second, receipt_b) = make_session(&trace, 2, 42, None, Ok(()), None);
        assert!(poll(first.as_mut()).is_pending());
        assert!(poll(second.as_mut()).is_pending());
        a.deliver(|owner| owner.observe(2));
        assert!(poll(first.as_mut()).is_pending());
        assert!(receipt_a.get().is_none());
        assert!(receipt_b.get().is_none());

        a.deliver(|owner| owner.observe(1));
        a.deliver(|owner| owner.observe(1));
        let result = end(first.as_mut());
        assert!(matches!(result.driver, Ok(HostRunOutcome::LocalStop)));
        assert_eq!(result.unregister, Ok(()));
        assert_eq!(receipt_a.get(), Some(&Ok(())));

        a.deliver(|_| panic!("a retired route forwarded a late event"));
        assert!(poll(second.as_mut()).is_pending());
        assert!(receipt_b.get().is_none());
        b.deliver(Owner::owner_lost);
        assert!(matches!(
            end(second.as_mut()).driver,
            Ok(HostRunOutcome::LocalStop)
        ));
        drop((first, second));
        let events: Vec<_> = trace
            .borrow()
            .iter()
            .copied()
            .filter(|(what, _)| {
                matches!(
                    *what,
                    "signal" | "drop drive" | "retire session" | "unregister"
                )
            })
            .collect();
        assert_eq!(
            events,
            [
                ("signal", 1),
                ("drop drive", 41),
                ("retire session", 41),
                ("unregister", 1),
                ("signal", 2),
                ("drop drive", 42),
                ("retire session", 42),
                ("unregister", 2),
            ]
        );
    }

    #[test]
    fn control_end_and_unregister_failure_remain_independent() {
        let trace = Trace::default();
        let (_, mut drive, receipt) = make_session(
            &trace,
            1,
            41,
            Some(Ok(HostRunOutcome::ControlEnded)),
            Err(Failure::Unregister),
            None,
        );
        let result = end(drive.as_mut());
        assert!(matches!(result.driver, Ok(HostRunOutcome::ControlEnded)));
        assert_eq!(result.unregister, Err(Failure::Unregister));
        assert_eq!(receipt.get(), Some(&Err(Failure::Unregister)));
        drop(drive);
        assert!(trace.borrow().ends_with(&[
            ("drop drive", 41),
            ("retire session", 41),
            ("signal", 1),
            ("unregister", 1)
        ]));
    }

    #[test]
    fn driver_error_and_unregister_failure_remain_independent() {
        let trace = Trace::default();
        let (_, mut drive, receipt) = make_session(
            &trace,
            1,
            41,
            Some(Err(SessionFailure::Timeout)),
            Err(Failure::Unregister),
            None,
        );
        let result = end(drive.as_mut());
        assert!(matches!(result.driver, Err(SessionFailure::Timeout)));
        assert_eq!(result.unregister, Err(Failure::Unregister));
        assert_eq!(receipt.get(), Some(&Err(Failure::Unregister)));
        drop(drive);
        assert!(trace.borrow().ends_with(&[
            ("drop drive", 41),
            ("retire session", 41),
            ("signal", 1),
            ("unregister", 1)
        ]));
    }

    #[test]
    fn cancellation_of_pending_drive_retires_before_unregister() {
        let trace = Trace::default();
        let (events, mut drive, receipt) =
            make_session(&trace, 1, 41, None, Err(Failure::Unregister), None);
        assert!(poll(drive.as_mut()).is_pending());
        assert!(receipt.get().is_none());
        drop(drive);
        assert_eq!(receipt.get(), Some(&Err(Failure::Unregister)));
        events.deliver(|_| panic!("cancelled route forwarded an event"));
        assert_eq!(
            *trace.borrow(),
            [
                ("attach", 1),
                ("make drive", 41),
                ("poll", 41),
                ("drop drive", 41),
                ("retire session", 41),
                ("signal", 1),
                ("unregister", 1),
            ]
        );
    }

    #[test]
    fn cancellation_before_first_poll_retires_before_unregister() {
        let trace = Trace::default();
        let (events, drive, receipt) = make_session(&trace, 1, 41, None, Ok(()), None);
        assert!(receipt.get().is_none());
        drop(drive);
        assert_eq!(receipt.get(), Some(&Ok(())));
        events.deliver(|_| panic!("unpolled cancelled route forwarded an event"));
        assert_eq!(
            *trace.borrow(),
            [
                ("attach", 1),
                ("make drive", 41),
                ("drop drive", 41),
                ("retire session", 41),
                ("signal", 1),
                ("unregister", 1),
            ]
        );
    }

    #[test]
    fn failed_attach_retires_without_creating_a_drive_or_unregistering() {
        let trace = Trace::default();
        let result = bind(
            Session {
                id: 41,
                trace: Rc::clone(&trace),
            },
            || {
                trace.borrow_mut().push(("attach", 1));
                Err::<(Owner, (), ()), _>(Failure::Attach)
            },
            |_, ()| -> std::future::Pending<Result<HostRunOutcome, SessionFailure>> {
                panic!("attachment failed before the drive could be created");
            },
        );
        assert!(matches!(result, Err(Failure::Attach)));
        assert_eq!(*trace.borrow(), [("attach", 1), ("retire session", 41)]);
    }

    #[test]
    fn unregister_detaches_before_reentry_and_never_targets_a_reused_window() {
        let trace = Trace::default();
        let route = Rc::new(OnceCell::<Events<Owner>>::new());
        let reenter = {
            let route = Rc::clone(&route);
            move || {
                route
                    .get()
                    .unwrap()
                    .deliver(|_| panic!("unregister reentered an attached route"));
            }
        };
        let (events, drive, receipt) =
            make_session(&trace, 1, 41, None, Ok(()), Some(Box::new(reenter)));
        assert!(route.set(events).is_ok());
        drop(drive);
        assert_eq!(receipt.get(), Some(&Ok(())));
        let (replacement, mut next, _) = make_session(&trace, 1, 42, None, Ok(()), None);
        route.get().unwrap().deliver(|owner| owner.observe(1));
        assert!(poll(next.as_mut()).is_pending());
        replacement.deliver(|owner| owner.observe(1));
        assert!(matches!(
            end(next.as_mut()).driver,
            Ok(HostRunOutcome::LocalStop)
        ));
        drop(next);
        assert_eq!(
            trace
                .borrow()
                .iter()
                .filter(|(what, _)| *what == "unregister")
                .count(),
            2
        );
    }

    #[test]
    fn lock_evidence_requires_the_exact_original_sender() {
        use NotificationStop::{Lock, Other};

        let attachment = || {
            let trace = Trace::default();
            let (events, drive, _) = make_session(&trace, 1, 1, None, Ok(()), None);
            (events, drive)
        };
        let (events, drive) = attachment();
        let witness = ObservedStop::default();
        events.deliver_observed(|owner| owner.observe(2), &witness, Lock);
        assert_eq!(witness.get(), None);
        events.deliver_observed(|owner| owner.observe(1), &witness, Other);
        events.deliver_observed(|owner| owner.observe(1), &witness, Lock);
        assert_eq!(witness.get(), Some(Other));
        drop(drive);
        events.deliver_observed(|owner| owner.observe(1), &witness, Lock);
        assert_eq!(witness.get(), Some(Other));

        let (events, drive) = attachment();
        let witness = ObservedStop::default();
        events.deliver_observed(|owner| owner.observe(1), &witness, Lock);
        drop(drive);
        assert_eq!(witness.get(), Some(Lock));

        let (events, drive) = attachment();
        let witness = ObservedStop::default();
        drop(drive);
        events.deliver_observed(|owner| owner.observe(1), &witness, Lock);
        assert_eq!(witness.get(), None);
    }
}
