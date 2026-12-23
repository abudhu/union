use super::{Access, Delivery, Layout, Ledger, Record, ReturnProbe, answers_prompt, prompt_input};
use crate::host_lifecycle::windows_desktop::native as desktop;
use crate::report::live_boundary::{Admission, CapturedMonitor};
use tokio::time::Instant;
use union_core::{
    geometry::{NormalizedPointer, PixelBounds},
    lease::{HeldInput, MouseButton},
    session::InputEvent,
};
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
        Input::KeyboardAndMouse::*,
        WindowsAndMessaging::{
            GetCursorPos, GetSystemMetrics, SM_CMONITORS, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
            SM_SWAPBUTTON, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, XBUTTON1, XBUTTON2,
        },
    },
};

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

// GetAsyncKeyState is observational, not ownership proof. Never start a new
// hold over an observed local down. Repeats already have a ledger entry.
fn available(input: HeldInput) -> bool {
    let vk = match input {
        HeldInput::Key(key) => {
            let code = u32::from(key.scan) | if key.extended { 0xe000 } else { 0 };
            // SAFETY: validated make code with an optional E0 prefix.
            unsafe { MapVirtualKeyW(code, MAPVK_VSC_TO_VK_EX) }
        }
        HeldInput::Button(button) => u32::from(
            match button {
                MouseButton::Left => VK_LBUTTON,
                MouseButton::Right => VK_RBUTTON,
                MouseButton::Middle => VK_MBUTTON,
                MouseButton::X1 => VK_XBUTTON1,
                MouseButton::X2 => VK_XBUTTON2,
            }
            .0,
        ),
    };
    // SAFETY: query the high bit of one valid virtual key on this desktop.
    (1..=255).contains(&vk) && unsafe { GetAsyncKeyState(vk as i32) } >= 0
}

fn keyboard(scan: u16, mut flags: KEYBD_EVENT_FLAGS, down: bool) -> INPUT {
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wScan: scan,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn mouse(at: Option<NormalizedPointer>, flags: MOUSE_EVENT_FLAGS, data: u32) -> INPUT {
    let mut mi = MOUSEINPUT {
        dwFlags: flags,
        mouseData: data,
        ..Default::default()
    };
    if let Some(point) = at {
        mi.dx = i32::from(point.x);
        mi.dy = i32::from(point.y);
        mi.dwFlags |= MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    }
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi },
    }
}

fn encode(record: Record) -> Option<INPUT> {
    Some(match record {
        Record::Start => return None,
        Record::Move(at) => mouse(Some(at), MOUSE_EVENT_FLAGS::default(), 0),
        Record::Wheel {
            at,
            horizontal,
            delta,
        } => mouse(
            Some(at),
            if horizontal {
                MOUSEEVENTF_HWHEEL
            } else {
                MOUSEEVENTF_WHEEL
            },
            delta as u32,
        ),
        Record::Unicode { unit, down } => keyboard(unit, KEYEVENTF_UNICODE, down),
        Record::Physical {
            input: HeldInput::Key(key),
            down,
            ..
        } => {
            let mut flags = KEYEVENTF_SCANCODE;
            if key.extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            keyboard(key.scan, flags, down)
        }
        Record::Physical {
            input: HeldInput::Button(button),
            down,
            at,
            ..
        } => {
            let (press, release, data) = match button {
                MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
                MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
                MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
                MouseButton::X1 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, XBUTTON1),
                MouseButton::X2 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, XBUTTON2),
            };
            mouse(at, if down { press } else { release }, u32::from(data))
        }
    })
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

    fn insert(&mut self, record: Record, permit: Option<(Instant, &dyn Fn() -> bool)>) -> Delivery {
        let input = encode(record);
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
            && !available(input)
        {
            return Delivery::Failed;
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
            if !current() {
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
        let accepted = match input {
            // SAFETY: one initialized INPUT with its exact ABI size. These guards
            // are observations, not an OS fence. SendInput is desktop-wide, not
            // HWND-scoped, and its return count proves insertion only.
            Some(input) => (unsafe { SendInput(&[input], size_of::<INPUT>() as i32) }) == 1,
            None => start::open(),
        };
        if accepted {
            if !cleanup {
                self.probe.inserted(record);
            }
            Delivery::Accepted
        } else {
            Delivery::Failed
        }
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

    // Windows drops an up inserted while an elevated window has focus, and
    // the key then stays down for ordinary windows. Repeat it when it lands.
    // Cleanup, so like any other up it may follow the end of a lease.
    fn confirm_releases(&mut self) {
        let Self { guard, ledger, .. } = self;
        let (admission, epoch) = (guard.admission, guard.epoch);
        let cutoff = Instant::now() + CONFIRM_LIMIT;
        let current = || !admission.desktop_blocked(Some(epoch));
        ledger.confirm(
            foreground::accepts_input,
            |input| !available(input),
            |record| guard.insert(record, Some((cutoff, &current))) == Delivery::Accepted,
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
            self.confirm_releases();
        }
        self.guard.access.settle(outcome, &mut self.ledger)
    }

    pub(crate) fn paused(&self) -> bool {
        self.guard.access == Access::Paused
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
