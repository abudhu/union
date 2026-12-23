use super::{Access, Delivery, Layout, Ledger, Record, ReturnProbe, answers_prompt, prompt_input};
use crate::host_lifecycle::windows_desktop::native as desktop;
use crate::report::live_boundary::{Admission, CapturedMonitor};
use elevated::Elevated;
use std::cell::RefCell;
use tokio::time::Instant;
use union_core::{geometry::PixelBounds, lease::HeldInput, session::InputEvent};
use union_host_windows::elevated::{Action, Request};
use windows::Win32::{
    Foundation::{HANDLE, POINT},
    Graphics::Gdi::{
        GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromPoint,
    },
    UI::{
        HiDpi::{
            AreDpiAwarenessContextsEqual, DPI_AWARENESS_CONTEXT,
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetThreadDpiAwarenessContext,
            SetThreadDpiAwarenessContext,
        },
        WindowsAndMessaging::{
            GetCursorPos, GetSystemMetrics, SM_CMONITORS, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
            SM_SWAPBUTTON, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
        },
    },
};

#[path = "elevated.rs"]
mod elevated;
#[path = "../injection.rs"]
mod injection;
#[path = "../ordinary.rs"]
mod ordinary;
pub(crate) use ordinary::ordinary_process;
#[path = "foreground.rs"]
mod foreground;
#[path = "start.rs"]
mod start;

// Bounds a repeated release between leases, where no lease cutoff applies.
const CONFIRM_LIMIT: std::time::Duration = std::time::Duration::from_millis(100);

struct DpiScope(DPI_AWARENESS_CONTEXT);

impl Drop for DpiScope {
    fn drop(&mut self) {
        // SAFETY: the previous context of this same control thread.
        unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Displays {
    layout: Layout,
    selected: HMONITOR,
    count: i32,
}

impl Displays {
    fn sample(bounds: PixelBounds) -> Option<Self> {
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: read physical geometry on this per-monitor aware thread.
        // The HMONITOR is borrowed. Never substitute the closest monitor.
        unsafe {
            if !AreDpiAwarenessContextsEqual(
                GetThreadDpiAwarenessContext(),
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            )
            .as_bool()
            {
                return None;
            }
            let selected = MonitorFromPoint(
                POINT {
                    x: bounds.left,
                    y: bounds.top,
                },
                MONITOR_DEFAULTTONULL,
            );
            if selected.is_invalid() || !GetMonitorInfoW(selected, &mut info).as_bool() {
                return None;
            }
            let rect = info.rcMonitor;
            let monitor = PixelBounds {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            };
            let count = GetSystemMetrics(SM_CMONITORS);
            if monitor != bounds || count <= 0 || GetSystemMetrics(SM_SWAPBUTTON) != 0 {
                return None;
            }
            let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let desktop = PixelBounds {
                left,
                top,
                right: left.checked_add(GetSystemMetrics(SM_CXVIRTUALSCREEN))?,
                bottom: top.checked_add(GetSystemMetrics(SM_CYVIRTUALSCREEN))?,
            };
            Some(Self {
                layout: Layout { monitor, desktop },
                selected,
                count,
            })
        }
    }
}

struct Guard<'a> {
    admission: &'a Admission,
    epoch: u64,
    // This lease answers a consent prompt through the helper. It never
    // inserts on the ordinary desktop, and an ordinary lease only there.
    prompt: bool,
    original: HANDLE,
    displays: Displays,
    access: Access,
    probe: ReturnProbe,
    // Only when the operator turned on control of elevated windows.
    elevated: Option<Elevated>,
    // The helper left in the middle of this lease.
    cut: bool,
    // The press it left unanswered. It may have arrived.
    lost: Option<HeldInput>,
}

impl Guard<'_> {
    // A prompt can have input only while the ordinary desktop does not.
    fn receives_input(&self) -> Option<bool> {
        desktop::input_state(self.original).map(|ordinary| ordinary != self.prompt)
    }

    fn current(&mut self, cleanup: bool) -> Delivery {
        let input = if self.access != Access::Lost
            && desktop::session_active()
            && desktop::ordinary_desktop() == Some(self.original)
        {
            self.receives_input()
        } else {
            None
        };
        self.access.check(input, cleanup, || {
            Displays::sample(self.displays.layout.monitor) == Some(self.displays)
        })
    }

    /// None without a helper, or once it leaves. That ends the lease: the
    /// record may be lost, and the Mac must not build on a drained ledger.
    fn ask(&mut self, request: Request) -> Option<bool> {
        let helper = self.elevated.as_mut().filter(|h| h.connected())?;
        let answer = helper.ask(request);
        self.cut |= answer.is_none();
        answer
    }

    fn available(&mut self, input: HeldInput) -> bool {
        self.ask(Request::Available(input))
            .unwrap_or_else(|| injection::available(input))
    }

    /// Whether input and key state currently mean anything.
    fn reachable(&self) -> bool {
        self.elevated.as_ref().is_some_and(Elevated::connected) || foreground::accepts_input()
    }

    /// A desktop switch can be the reason, and the helper can see it first.
    /// That only pauses this lease.
    fn refused(&mut self, cleanup: bool) -> Delivery {
        match self.current(cleanup) {
            Delivery::Accepted if self.cut => Delivery::Suspended,
            Delivery::Accepted => Delivery::Failed,
            lost => lost,
        }
    }

    /// While the helper is connected it inserts everything, so that focus
    /// moving to or from an elevated window needs no decision here.
    fn deliver(&mut self, action: Action, cleanup: bool) -> Delivery {
        match self.ask(Request::Insert(action)) {
            Some(true) => Delivery::Accepted,
            Some(false) => self.refused(cleanup),
            // It may have arrived, and only an up is safe to repeat.
            None if self.cut && !cleanup => {
                self.lost = match action {
                    Action::Key { key, down: true } => Some(HeldInput::Key(key)),
                    Action::Button {
                        button, down: true, ..
                    } => Some(HeldInput::Button(button)),
                    _ => None,
                };
                Delivery::Suspended
            }
            None if injection::send(action) => Delivery::Accepted,
            None => Delivery::Failed,
        }
    }

    fn insert(&mut self, record: Record, permit: Option<(Instant, &dyn Fn() -> bool)>) -> Delivery {
        let cleanup = permit.is_none();
        let initial = self.current(cleanup);
        if initial != Delivery::Accepted {
            return initial;
        }
        if let Record::Physical {
            input,
            down: true,
            repeat: false,
            ..
        } = record
            && !self.prompt
            && !self.available(input)
        {
            return self.refused(cleanup);
        }
        // Layout was just checked. Sample input again after native inspection
        // and before the media callback so it cannot mask a desktop failure.
        let receives_input = self.receives_input();
        let edge = self.access.check(receives_input, cleanup, || true);
        if edge != Delivery::Accepted {
            return edge;
        }
        // WTS and display inspection can take time. Check local suspension
        // and lease expiry after them, for every edge of a compound event.
        if let Some((cutoff, current)) = permit {
            if self.cut || !current() {
                return Delivery::Suspended;
            }
            if Instant::now() >= cutoff {
                return Delivery::Failed;
            }
        } else if !self
            .access
            .cleanup_current(self.admission.desktop_blocked(Some(self.epoch)))
        {
            return Delivery::Failed;
        }
        if self.prompt {
            let Some(input) = prompt_input(record, self.displays.layout) else {
                return Delivery::Failed;
            };
            if self.admission.prompt.insert(self.epoch, input) {
                return Delivery::Accepted;
            }
            // Answered, expired or replaced. The capture owner decides what
            // is showing now; this lease is over either way.
            self.access = Access::Paused;
            return Delivery::Suspended;
        }
        // These guards are observations, not an OS fence.
        let outcome = match record.action() {
            Some(action) => self.deliver(action, cleanup),
            None if start::open() => Delivery::Accepted,
            None => Delivery::Failed,
        };
        if outcome == Delivery::Accepted && !cleanup {
            self.probe.inserted(record);
        }
        outcome
    }
}

pub(crate) struct Desktop<'a> {
    guard: Guard<'a>,
    ledger: Ledger,
    cleanup_failed: bool,
    _dpi: DpiScope,
}

impl<'a> Desktop<'a> {
    pub(crate) fn new(
        monitor: CapturedMonitor,
        admission: &'a Admission,
        epoch: u64,
        elevated: bool,
    ) -> Result<Self, String> {
        if !ordinary_process() {
            return Err("control requires a non-elevated interactive user without UIAccess".into());
        }
        // SAFETY: scoped to the dedicated control thread; NULL means failure.
        // The valid previous context DPI_AWARENESS_CONTEXT_UNAWARE is -1.
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        if previous.0.is_null() {
            return Err("cannot establish physical control coordinates".into());
        }
        let dpi = DpiScope(previous);
        let original = desktop::ordinary_desktop().ok_or("control requires WinSta0/Default")?;
        let displays = Displays::sample(monitor.bounds)
            .filter(|d| d.selected.0.addr() == monitor.handle && d.layout.point(0, 0).is_some())
            .ok_or("unsupported control layout, swapped buttons or changed monitor")?;
        let mut desktop = Self {
            guard: Guard {
                admission,
                epoch,
                prompt: admission.is_prompt(epoch),
                original,
                displays,
                access: Access::Ready,
                probe: ReturnProbe::default(),
                elevated: elevated.then(Elevated::new),
                cut: false,
                lost: None,
            },
            ledger: Ledger::default(),
            cleanup_failed: false,
            _dpi: dpi,
        };
        if !desktop.eligible(epoch) {
            return Err("control desktop is inactive, locked or changed".into());
        }
        Ok(desktop)
    }

    pub(crate) fn counts(&self) -> (u64, u64, usize) {
        self.ledger.counts()
    }

    pub(crate) fn start_requests(&self) -> u64 {
        self.ledger.starts
    }

    pub(crate) fn releases(&self) -> (u64, usize) {
        self.ledger.releases()
    }

    pub(crate) fn elevated_report(&self) -> Option<crate::report::ElevatedReport> {
        self.guard.elevated.as_ref().map(Elevated::report)
    }

    // Windows drops an up inserted while an elevated window has focus, and
    // the key then stays down for ordinary windows. Repeat it when it lands.
    // Cleanup, so like any other up it may follow the end of a lease.
    fn confirm_releases(&mut self) {
        let Self { guard, ledger, .. } = self;
        let (admission, epoch) = (guard.admission, guard.epoch);
        let cutoff = Instant::now() + CONFIRM_LIMIT;
        let current = || !admission.desktop_blocked(Some(epoch));
        // The ledger calls these one at a time.
        let guard = RefCell::new(guard);
        ledger.confirm(
            || guard.borrow().reachable(),
            |input| !guard.borrow_mut().available(input),
            |record| {
                guard.borrow_mut().insert(record, Some((cutoff, &current))) == Delivery::Accepted
            },
        );
    }

    pub(crate) fn pointer_unconfirmed(&self) -> bool {
        self.guard.probe.unconfirmed()
    }

    pub(crate) fn return_effects(&self, epoch: u64) -> Option<crate::report::ReturnEffects> {
        (epoch != 0 && epoch & 1 == 0 && epoch == self.guard.probe.epoch)
            .then_some(self.guard.probe.effects)
    }

    pub(crate) fn eligible(&mut self, epoch: u64) -> bool {
        if self.guard.access.terminal() {
            return false;
        }
        self.guard.epoch = epoch;
        self.guard.prompt = self.guard.admission.is_prompt(epoch);
        let outcome = self.guard.current(false);
        if outcome == Delivery::Accepted
            && !self.guard.prompt
            && !self.guard.admission.desktop_blocked(Some(epoch))
        {
            self.guard.probe.begin(epoch);
            self.guard
                .probe
                .sample(self.guard.displays.layout.desktop, Instant::now(), || {
                    if !desktop::receives_input(self.guard.original) {
                        return None;
                    }
                    let mut point = POINT::default();
                    // SAFETY: synchronous read on our verified ordinary desktop,
                    // per-monitor DPI context; output is not retained or logged.
                    unsafe { GetCursorPos(&mut point) }.ok()?;
                    Some((point.x, point.y))
                });
            // Never in the middle of a press: Windows may have dropped a down
            // from this process that the ledger holds, and the helper would
            // then insert the rest of a shortcut without its modifier.
            if let Some(helper) = &mut self.guard.elevated
                && self.ledger.counts().2 == 0
            {
                helper.poll();
            }
            self.confirm_releases();
        }
        self.guard.access.settle(outcome, &mut self.ledger)
    }

    pub(crate) fn paused(&self) -> bool {
        self.guard.access == Access::Paused
    }

    /// Whether the helper left since the last call. The lease must end.
    pub(crate) fn take_cut(&mut self) -> bool {
        std::mem::take(&mut self.guard.cut)
    }

    pub(crate) fn apply_if(
        &mut self,
        event: InputEvent,
        cutoff: Instant,
        current: impl Fn() -> bool,
    ) -> bool {
        if self.guard.access.terminal() {
            return false;
        }
        // Only a subsequent eligibility sample may reopen the desktop.
        if self.paused() || !current() {
            return self.release();
        }
        if self.guard.prompt && !answers_prompt(event) {
            return true;
        }
        let outcome = self
            .ledger
            .apply_guarded(event, self.guard.displays.layout, |record| {
                self.guard.insert(record, Some((cutoff, &current)))
            });
        if let Some(input) = self.guard.lost.take() {
            self.ledger.note_release(input);
        }
        self.guard.access.settle(outcome, &mut self.ledger)
            && (outcome == Delivery::Accepted || self.release())
    }

    // The capture owner can witness a switch before the control owner.
    // Don't send a stale up after a fast return with outstanding debt.
    pub(crate) fn note_switch(&mut self) {
        if !self.guard.access.terminal() {
            self.guard.access = Access::Paused;
            self.guard
                .access
                .settle(Delivery::Suspended, &mut self.ledger);
        }
    }

    /// At the end of a session, for ups that a desktop switch deferred and no
    /// later lease confirmed. Only once the ordinary desktop has input again.
    pub(crate) fn confirm_deferred(&mut self, epoch: u64) {
        if self.paused() && epoch & 1 == 0 && !self.guard.admission.is_prompt(epoch) {
            self.eligible(epoch);
        }
    }

    pub(crate) fn release(&mut self) -> bool {
        self.guard.probe.release();
        if !self.cleanup_failed {
            let mut settled = self
                .ledger
                .release(|record| self.guard.insert(record, None) == Delivery::Accepted);
            if !settled && self.paused() {
                // A switch between two ups defers the rest.
                settled = self
                    .guard
                    .access
                    .settle(Delivery::Suspended, &mut self.ledger);
            }
            self.cleanup_failed = !settled;
            if self.cleanup_failed {
                self.guard.access.settle(Delivery::Failed, &mut self.ledger);
            } else if self.guard.access == Access::Ready && !self.guard.prompt {
                self.confirm_releases();
            }
        }
        !self.cleanup_failed
    }
}

impl Drop for Desktop<'_> {
    fn drop(&mut self) {
        // Also retire a cancelled driver; never replay an unsuccessful drain.
        self.release();
    }
}
