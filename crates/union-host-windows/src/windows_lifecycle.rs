//! Dormant, stop-only notification adapter. A future host window must attach
//! before enabling input, forward only notifications dispatched to that window
//! on its owner thread, stop on service/owner loss, and retire on close before
//! destroying the HWND. The adapter installs no window procedure or power hook.
//! Attachment is not evidence of an active interactive desktop, message delivery
//! or held-input release. Messages are not authenticated and can only stop.

#![cfg_attr(
    windows,
    allow(dead_code, reason = "dormant B5 binary module; no runtime caller")
)]

use std::{
    cell::{Cell, OnceCell},
    future::Future,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll},
};

use tokio::sync::oneshot;

#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{
    PBT_APMSUSPEND, WM_POWERBROADCAST, WM_WTSSESSION_CHANGE, WTS_CONSOLE_DISCONNECT,
    WTS_REMOTE_DISCONNECT, WTS_SESSION_LOCK, WTS_SESSION_LOGOFF,
};

// Test-only equivalents of the generated constants (xwin SDK WinUser.h).
#[cfg(not(windows))]
const WM_POWERBROADCAST: u32 = 0x0218;
#[cfg(not(windows))]
const WM_WTSSESSION_CHANGE: u32 = 0x02B1;
#[cfg(not(windows))]
const PBT_APMSUSPEND: u32 = 0x0004;
#[cfg(not(windows))]
const WTS_CONSOLE_DISCONNECT: u32 = 0x2;
#[cfg(not(windows))]
const WTS_REMOTE_DISCONNECT: u32 = 0x4;
#[cfg(not(windows))]
const WTS_SESSION_LOGOFF: u32 = 0x6;
#[cfg(not(windows))]
const WTS_SESSION_LOCK: u32 = 0x7;

fn requests_stop(session: u32, message: u32, wparam: usize, lparam: isize) -> bool {
    // WPARAM is UINT_PTR and LPARAM is LONG_PTR. Reject out-of-range values
    // rather than matching only low bits. The WTS *window-message* contract
    // carries a session ID, not a pointer to a service notification struct.
    // https://learn.microsoft.com/windows/win32/termserv/wm-wtssession-change
    let Ok(event) = u32::try_from(wparam) else {
        return false;
    };
    match message {
        WM_WTSSESSION_CHANGE => {
            u32::try_from(lparam) == Ok(session)
                && matches!(
                    event,
                    WTS_CONSOLE_DISCONNECT
                        | WTS_REMOTE_DISCONNECT
                        | WTS_SESSION_LOGOFF
                        | WTS_SESSION_LOCK
                )
        }
        // PBT_APMSUSPEND defines LPARAM as reserved and zero.
        WM_POWERBROADCAST => event == PBT_APMSUSPEND && lparam == 0,
        _ => false,
    }
}

// Module-internal, consumed by send_stop after any routing borrow ends.
pub(super) type StopSignal = oneshot::Sender<()>;

pub(super) fn send_stop(signal: Option<StopSignal>) {
    if let Some(signal) = signal {
        let _ = signal.send(()); // A retired driver may already have dropped its receiver.
    }
}

pub(super) struct Stop(oneshot::Receiver<()>);

impl Future for Stop {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        // A signal and loss of the only sender both request retirement.
        Pin::new(&mut self.0).poll(cx).map(|_| ())
    }
}

/// One exact owner's sticky loss observation, not an HWND validity query.
#[derive(Clone, Default)]
pub(super) struct WindowLiveness(Rc<Cell<bool>>);

impl WindowLiveness {
    pub(super) fn lost(&self) -> bool {
        self.0.get()
    }

    pub(super) fn mark_lost(&self) {
        self.0.set(true);
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Unregistration<E> {
    Attempted(Result<(), E>),
    SkippedWindowLost,
}

/// Owner-thread receipt for the only retirement, including on Drop.
#[must_use = "retain on the window thread to inspect errors from implicit retirement"]
pub(super) struct Retirement<E>(Rc<OnceCell<Unregistration<E>>>);

impl<E> Retirement<E> {
    pub(super) fn result(&self) -> Option<&Result<(), E>> {
        match self.outcome()? {
            Unregistration::Attempted(result) => Some(result),
            Unregistration::SkippedWindowLost => None,
        }
    }

    pub(super) fn outcome(&self) -> Option<&Unregistration<E>> {
        self.0.get()
    }
}

pub(super) trait Notifications {
    type Window: Copy + Eq;
    type Error: Clone;

    fn register(&mut self, window: Self::Window) -> Result<u32, Self::Error>;
    fn unregister(&mut self, window: Self::Window) -> Result<(), Self::Error>;
    // A scalar observation only: no dispatch borrow, callback or FFI.
    fn window_lost(&self) -> bool {
        false
    }
}

struct Registration<N: Notifications> {
    window: N::Window,
    notifications: Option<N>,
    retirement: Rc<OnceCell<Unregistration<N::Error>>>,
}

impl<N: Notifications> Registration<N> {
    fn unregister(&mut self) -> Option<Unregistration<N::Error>> {
        let mut notifications = self.notifications.take()?;
        // Check at the final use of the HWND, after delivering stop and
        // detaching the route. No FFI or dispatch borrow intervenes.
        let result = if notifications.window_lost() {
            Unregistration::SkippedWindowLost
        } else {
            // If loss is observed during the call, keep its attempted result.
            Unregistration::Attempted(notifications.unregister(self.window))
        };
        let _ = self.retirement.set(result.clone());
        Some(result)
    }
}

impl<N: Notifications> Drop for Registration<N> {
    fn drop(&mut self) {
        let _ = self.unregister(); // Recorded in the separate receipt.
    }
}

pub(super) struct StopOwner<N: Notifications> {
    // Field drop order matters: a lost sender readies Stop before unregister.
    sender: Option<StopSignal>,
    registration: Registration<N>, // Rc receipt also makes the owner !Send + !Sync.
    session: u32,
}

type Attachment<N> = (StopOwner<N>, Stop, Retirement<<N as Notifications>::Error>);

impl<N: Notifications> StopOwner<N> {
    pub(super) fn attach(
        window: N::Window,
        mut notifications: N,
    ) -> Result<Attachment<N>, N::Error> {
        let (sender, receiver) = oneshot::channel();
        let retirement = Rc::new(OnceCell::new());
        let session = notifications.register(window)?;
        let owner = Self {
            sender: Some(sender),
            registration: Registration {
                window,
                notifications: Some(notifications),
                retirement: Rc::clone(&retirement),
            },
            session,
        };
        Ok((owner, Stop(receiver), Retirement(retirement)))
    }

    fn take_notification_stop(
        &mut self,
        window: N::Window,
        message: u32,
        wparam: usize,
        lparam: isize,
    ) -> Option<StopSignal> {
        if window == self.registration.window
            && requests_stop(self.session, message, wparam, lparam)
        {
            self.take_stop()
        } else {
            None
        }
    }

    pub(super) fn take_stop(&mut self) -> Option<StopSignal> {
        self.sender.take()
    }

    fn observe(&mut self, window: N::Window, message: u32, wparam: usize, lparam: isize) {
        send_stop(self.take_notification_stop(window, message, wparam, lparam));
    }

    fn owner_lost(&mut self) {
        send_stop(self.take_stop());
    }

    fn close(self) -> Result<(), N::Error> {
        match self.retire() {
            Unregistration::Attempted(result) => result,
            Unregistration::SkippedWindowLost => unreachable!("unguarded registration"),
        }
    }

    pub(super) fn retire(mut self) -> Unregistration<N::Error> {
        self.owner_lost();
        self.registration.unregister().expect("owned registration")
    }
}

#[cfg(windows)]
pub(super) mod native {
    use super::{
        Notifications, Retirement, Stop, StopOwner, StopSignal, Unregistration, WindowLiveness,
    };
    use windows::{
        Win32::{
            Foundation::{HWND, LPARAM, WPARAM},
            System::{
                RemoteDesktop::{
                    NOTIFY_FOR_THIS_SESSION, ProcessIdToSessionId, WTS_CURRENT_SESSION,
                    WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
                },
                Threading::GetCurrentThreadId,
            },
            UI::WindowsAndMessaging::{GA_ROOT, GetAncestor, GetWindowThreadProcessId},
        },
        core::Error,
    };

    /// One registration on one window's owner thread; not transferable.
    pub(crate) struct WindowLifecycle(StopOwner<WinNotifications>);

    type WindowAttachment = (WindowLifecycle, Stop, Retirement<Failure>);

    impl WindowLifecycle {
        /// Attach a fresh stop future for one exact driver instance. No caller
        /// may infer authorization or rearm from a window notification.
        ///
        /// # Safety
        /// `window` must identify a live, ordinary (not message-only) top-level
        /// HWND owned by Union on this thread. The caller must exclusively own
        /// its notification registration, keep it live and top-level until
        /// retirement (including during registration and unregister), and not
        /// leak this adapter or reuse the HWND after an unregister failure.
        /// Only route messages from this window's owner-thread dispatch and
        /// retire the adapter before destroying the window. Future FFI dispatch
        /// must contain unwinding; this module does not install a callback.
        pub(crate) unsafe fn attach(window: HWND) -> Result<WindowAttachment, Failure> {
            // All native calls are confined to the private backend below. This
            // unsafe constructor supplies the HWND lifetime and exclusivity.
            let (owner, stop, retirement) = StopOwner::attach(window, WinNotifications(None))?;
            Ok((Self(owner), stop, retirement))
        }

        pub(crate) fn take_notification_stop(
            &mut self,
            window: HWND,
            message: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> Option<StopSignal> {
            self.0
                .take_notification_stop(window, message, wparam.0, lparam.0)
        }

        pub(crate) fn take_stop(&mut self) -> Option<StopSignal> {
            self.0.take_stop()
        }

        pub(crate) fn observe(
            &mut self,
            window: HWND,
            message: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) {
            self.0.observe(window, message, wparam.0, lparam.0);
        }

        pub(crate) fn owner_lost(&mut self) {
            self.0.owner_lost();
        }

        /// Stop first, then attempt unregister once; never retry a failed call.
        pub(crate) fn close(self) -> Result<(), Failure> {
            self.0.close()
        }
    }

    /// Guarded adapter for the private B5 host window. The plain adapter API
    /// remains for callers that hold their HWND live through close.
    pub(crate) struct OwnedWindowLifecycle(StopOwner<WinNotifications>);

    impl OwnedWindowLifecycle {
        /// # Safety
        /// The initial HWND and route must meet WindowLifecycle's ownership,
        /// thread and exclusivity requirements. The witness belongs to this
        /// exact instance and the owner must latch observed destruction before
        /// returning from its callback; it must never be reset or reused.
        pub(crate) unsafe fn attach(
            window: HWND,
            liveness: WindowLiveness,
        ) -> Result<(Self, Stop, Retirement<Failure>), Failure> {
            let (owner, stop, retirement) =
                StopOwner::attach(window, WinNotifications(Some(liveness)))?;
            Ok((Self(owner), stop, retirement))
        }

        pub(crate) fn take_notification_stop(
            &mut self,
            window: HWND,
            message: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> Option<StopSignal> {
            self.0
                .take_notification_stop(window, message, wparam.0, lparam.0)
        }

        pub(crate) fn close(self) -> Unregistration<Failure> {
            self.0.retire()
        }
    }

    #[derive(Clone, Debug)]
    pub(crate) enum Failure {
        WindowContext,
        SessionQuery(Error),
        SessionContext,
        Register(Error),
        Unregister(Error),
    }

    struct WinNotifications(Option<WindowLiveness>);

    impl Notifications for WinNotifications {
        type Window = HWND;
        type Error = Failure;

        fn window_lost(&self) -> bool {
            self.0.as_ref().is_some_and(WindowLiveness::lost)
        }

        fn register(&mut self, window: HWND) -> Result<u32, Failure> {
            if window.is_invalid() || self.window_lost() {
                return Err(Failure::WindowContext);
            }
            let mut window_process = 0;
            let process = std::process::id();
            // WinUser.h: GetWindowThreadProcessId(HWND, LPDWORD) -> DWORD,
            // zero on failure; GetAncestor(HWND, UINT) -> HWND, null on failure.
            // processthreadsapi.h: GetCurrentThreadId(void) -> DWORD.
            // SAFETY: attach guarantees a live HWND and exclusive owner-thread
            // custody; the optional DWORD output is valid for this call.
            let window_thread =
                unsafe { GetWindowThreadProcessId(window, Some(&mut window_process)) };
            if window_thread == 0
                || window_process != process
                // SAFETY: GetCurrentThreadId has no arguments or preconditions.
                || window_thread != unsafe { GetCurrentThreadId() }
                || self.window_lost()
                // SAFETY: same living window, with owner-thread custody.
                || unsafe { GetAncestor(window, GA_ROOT) } != window
            {
                return Err(Failure::WindowContext);
            }

            // processthreadsapi.h: ProcessIdToSessionId(DWORD, DWORD*) -> BOOL;
            // windows 0.61.3 RemoteDesktop binding maps BOOL to Result<()>.
            let mut session = WTS_CURRENT_SESSION;
            // SAFETY: this is our PID and the output is a writable DWORD.
            unsafe { ProcessIdToSessionId(process, &mut session) }
                .map_err(Failure::SessionQuery)?;
            // Session 0 is not an ordinary interactive-user session. Do not
            // treat the WTS "current session" sentinel as an actual ID either.
            if matches!(session, 0 | WTS_CURRENT_SESSION) {
                return Err(Failure::SessionContext);
            }

            if self.window_lost() {
                return Err(Failure::WindowContext);
            }
            // WtsApi32.h: WTSRegisterSessionNotification(HWND, DWORD) -> BOOL;
            // NOTIFY_FOR_THIS_SESSION = 0. The binding converts FALSE to Err.
            // SAFETY: verified own process/thread/root HWND; attach guarantees
            // it is the live ordinary window and there is no other registration.
            unsafe { WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION) }
                .map_err(Failure::Register)?;
            Ok(session)
        }

        fn unregister(&mut self, window: HWND) -> Result<(), Failure> {
            // WtsApi32.h: WTSUnRegisterSessionNotification(HWND) -> BOOL;
            // the binding converts FALSE to Err, with no retry in this adapter.
            // SAFETY: Registration calls once after successful register. The
            // plain caller keeps the HWND live; the B5 path just checked its
            // exact owner-thread liveness witness, before entering this call.
            unsafe { WTSUnRegisterSessionNotification(window) }.map_err(Failure::Unregister)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::RefCell,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Wake, Waker},
    };

    const WINDOW: u8 = 1;
    const SESSION: u32 = 42;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Error {
        Register,
        Unregister,
    }

    type Calls = Rc<RefCell<Vec<(&'static str, u8, usize)>>>;

    #[derive(Default)]
    struct Double {
        calls: Calls,
        register_error: Option<Error>,
        unregister_error: Option<Error>,
        wakes: Arc<Wakes>,
    }

    impl Notifications for Double {
        type Window = u8;
        type Error = Error;

        fn register(&mut self, window: u8) -> Result<u32, Error> {
            self.calls.borrow_mut().push(("register", window, 0));
            self.register_error.map_or(Ok(SESSION), Err)
        }

        fn unregister(&mut self, window: u8) -> Result<(), Error> {
            self.calls
                .borrow_mut()
                .push(("unregister", window, self.wakes.count()));
            self.unregister_error.map_or(Ok(()), Err)
        }
    }

    #[derive(Default)]
    struct Wakes(AtomicUsize);

    impl Wakes {
        fn count(&self) -> usize {
            self.0.load(Ordering::Relaxed)
        }
    }

    impl Wake for Wakes {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn poll(stop: &mut (impl Future<Output = ()> + Unpin + Send), waker: &Waker) -> Poll<()> {
        Pin::new(stop).poll(&mut Context::from_waker(waker))
    }

    #[test]
    fn matching_lock_logoff_disconnect_and_suspend_stop() {
        for (msg, wparam, lparam) in [
            (0x02B1, 0x7, 42),
            (0x02B1, 0x6, 42),
            (0x02B1, 0x2, 42),
            (0x02B1, 0x4, 42),
            (0x0218, 0x4, 0),
        ] {
            let (mut owner, mut stop, _) = StopOwner::attach(WINDOW, Double::default()).unwrap();
            let waker = Waker::noop();
            assert_eq!(poll(&mut stop, waker), Poll::Pending);
            owner.observe(WINDOW, msg, wparam, lparam);
            assert_eq!(poll(&mut stop, waker), Poll::Ready(()), "{msg:#x}/{wparam}");
        }
    }

    #[test]
    fn foreign_window_session_and_non_stop_messages_do_not_signal() {
        let (mut owner, mut stop, _) = StopOwner::attach(WINDOW, Double::default()).unwrap();
        for (window, msg, wparam, lparam) in [
            (2, 0x02B1, 0x7, 42),       // Other window.
            (2, 0x0218, 0x4, 0),        // Other window, even for suspend.
            (WINDOW, 0x02B1, 0x7, 43),  // Other session.
            (WINDOW, 0x02B1, 0x6, -1),  // Negative session.
            (WINDOW, 0x02B1, 0x8, 42),  // Unlock.
            (WINDOW, 0x02B1, 0xF, 42),  // Desktop ready.
            (WINDOW, 0x02B1, 0x1, 42),  // Console connect.
            (WINDOW, 0x02B1, 0x3, 42),  // Remote connect.
            (WINDOW, 0x02B1, 0x5, 42),  // Logon.
            (WINDOW, 0x02B1, 0xFF, 42), // Unknown WTS reason.
            (WINDOW, 0x0218, 0x7, 0),   // Resume from suspend.
            (WINDOW, 0x0218, 0x12, 0),  // Automatic resume.
            (WINDOW, 0x0218, 0x4, 1),   // Malformed suspend parameter.
            (WINDOW, 0x0219, 0x4, 0),   // Other message, same reason bits.
        ] {
            owner.observe(window, msg, wparam, lparam);
            assert_eq!(poll(&mut stop, Waker::noop()), Poll::Pending);
        }
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn wide_parameters_cannot_alias_a_stop() {
        let (mut owner, mut stop, _) = StopOwner::attach(WINDOW, Double::default()).unwrap();
        for (msg, wparam, lparam) in [
            (0x02B1, 0x7, (1_isize << 32) + 42),
            (0x02B1, 0x7, -(1_isize << 32) + 42),
            (0x02B1, (1_usize << 32) + 0x7, 42),
            (0x0218, (1_usize << 32) + 0x4, 0),
            (0x0218, 0x4, 1_isize << 32),
        ] {
            owner.observe(WINDOW, msg, wparam, lparam);
            assert_eq!(poll(&mut stop, Waker::noop()), Poll::Pending);
        }
    }

    #[test]
    fn primary_owner_stop_wins_once_and_cannot_rearm_or_affect_successor() {
        let first = Double::default();
        let wakes = Arc::clone(&first.wakes);
        let (mut old, mut old_stop, _) = StopOwner::attach(WINDOW, first).unwrap();
        let waker = Waker::from(Arc::clone(&wakes));
        assert_eq!(poll(&mut old_stop, &waker), Poll::Pending);
        old.owner_lost();
        assert_eq!(wakes.count(), 1);
        old.observe(WINDOW, 0x02B1, 0x8, 42);
        old.observe(WINDOW, 0x0218, 0x12, 0);
        assert_eq!(poll(&mut old_stop, &waker), Poll::Ready(()));

        let (mut next, mut next_stop, _) = StopOwner::attach(2, Double::default()).unwrap();
        old.owner_lost();
        old.observe(WINDOW, 0x02B1, 0x7, 42);
        old.close().unwrap();
        drop(old_stop);
        assert_eq!(wakes.count(), 1);
        assert_eq!(poll(&mut next_stop, Waker::noop()), Poll::Pending);
        next.owner_lost();
        assert_eq!(poll(&mut next_stop, Waker::noop()), Poll::Ready(()));
    }

    #[test]
    fn failed_registration_returns_no_observer_and_does_not_unregister() {
        let double = Double {
            register_error: Some(Error::Register),
            ..Double::default()
        };
        let calls = Rc::clone(&double.calls);
        assert!(matches!(
            StopOwner::attach(WINDOW, double),
            Err(Error::Register)
        ));
        assert_eq!(*calls.borrow(), [("register", WINDOW, 0)]);
    }

    #[test]
    fn explicit_close_stops_before_unregister_and_returns_failure_without_retry() {
        let double = Double {
            unregister_error: Some(Error::Unregister),
            ..Double::default()
        };
        let calls = Rc::clone(&double.calls);
        let waker = Waker::from(Arc::clone(&double.wakes));
        let (owner, mut stop, retirement) = StopOwner::attach(WINDOW, double).unwrap();
        assert_eq!(poll(&mut stop, &waker), Poll::Pending);
        assert_eq!(retirement.result(), None);
        assert_eq!(owner.close(), Err(Error::Unregister));
        assert_eq!(retirement.result(), Some(&Err(Error::Unregister)));
        assert_eq!(poll(&mut stop, &waker), Poll::Ready(()));
        assert_eq!(
            *calls.borrow(),
            [("register", WINDOW, 0), ("unregister", WINDOW, 1)]
        );
    }

    #[test]
    fn dropping_the_last_owner_stops_before_unregister_and_preserves_failure() {
        let double = Double {
            unregister_error: Some(Error::Unregister),
            ..Double::default()
        };
        let calls = Rc::clone(&double.calls);
        let waker = Waker::from(Arc::clone(&double.wakes));
        let (owner, mut stop, retirement) = StopOwner::attach(WINDOW, double).unwrap();
        assert_eq!(poll(&mut stop, &waker), Poll::Pending);
        drop(owner);
        assert_eq!(poll(&mut stop, &waker), Poll::Ready(()));
        assert_eq!(retirement.result(), Some(&Err(Error::Unregister)));
        assert_eq!(
            *calls.borrow(),
            [("register", WINDOW, 0), ("unregister", WINDOW, 1)]
        );
    }

    #[test]
    fn dropped_receiver_does_not_prevent_retirement() {
        let double = Double::default();
        let calls = Rc::clone(&double.calls);
        let (owner, stop, retirement) = StopOwner::attach(WINDOW, double).unwrap();
        drop(stop);
        owner.close().unwrap();
        assert_eq!(retirement.result(), Some(&Ok(())));
        assert_eq!(
            *calls.borrow(),
            [("register", WINDOW, 0), ("unregister", WINDOW, 0)]
        );
    }
}
