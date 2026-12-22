//! Developer-only Windows ARM64 witness. Run only under an approved supervisor
//! in a dedicated clean standard-user session. SendInput is not HWND-scoped;
//! the guards and marker are observations, not containment. A pass records
//! down insertion before local retirement, up insertion after exact release
//! debt, and subsequent ordered receipts at the owned window. It does not
//! show physical key state, transport interruption, or a pre-retirement
//! WndProc receipt. Deadlines are cooperative, not Win32 cancellation.

use std::process::ExitCode;

#[cfg(any(test, all(windows, target_arch = "aarch64")))]
use {
    serde::Serialize,
    std::{
        ffi::OsString,
        io::Write,
        panic::{AssertUnwindSafe, catch_unwind},
        time::{Duration, Instant},
    },
    union_core::{
        PROTOCOL_VERSION,
        lease::{HeldInput, Key},
        session::{
            HostAction, HostSession, INITIAL_GENERATION, InputEvent, OPEN_GENERATION, SessionError,
            SessionToken,
        },
        wire::{CAP_INPUT, Control, Header, Kind, MAX_CONTROL_BODY, SessionId, encode_control},
    },
};

#[cfg(not(any(test, all(windows, target_arch = "aarch64"))))]
fn main() -> ExitCode {
    ExitCode::from(2)
}

#[cfg(any(test, all(windows, target_arch = "aarch64")))]
fn opted_in(args: impl IntoIterator<Item = OsString>) -> bool {
    let mut args = args.into_iter();
    args.next()
        .is_some_and(|arg| arg == "--expect-owned-key-release")
        && args.next().is_none()
}

#[cfg(any(test, all(windows, target_arch = "aarch64")))]
mod witness {
    use super::*;
    use std::cell::Cell;

    #[cfg(not(test))]
    use windows::Win32::UI::{
        Input::KeyboardAndMouse::VK_F8,
        WindowsAndMessaging::{WM_KEYDOWN, WM_KEYUP},
    };
    #[cfg(not(test))]
    const F8_VK: usize = VK_F8.0 as usize;
    #[cfg(test)]
    const F8_VK: usize = 0x77;
    #[cfg(test)]
    const WM_KEYDOWN: u32 = 0x0100;
    #[cfg(test)]
    const WM_KEYUP: u32 = 0x0101;

    const LEFT: Key = Key {
        scan: 0x2a,
        extended: false,
    };
    const LEFT_SHIFT: HeldInput = HeldInput::Key(LEFT);
    const LOGICAL_HOST: [u8; 16] = [1; 16];
    const LOGICAL_VIEWER: [u8; 16] = [2; 16];
    const SESSION: SessionId = [3; 16]; // fixed local fixture; no transport or peer
    const REQUEST: u64 = 1;
    const DOWN_ADMISSION: Duration = Duration::from_millis(25);
    const RECEIPT_BUDGET: Duration = Duration::from_millis(25);
    const HOLD: Duration = Duration::from_millis(100);

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Edge {
        Down,
        Up,
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    struct WitnessId {
        owner: usize,
        marker: usize,
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Device {
        Keyboard,
        Mouse,
        Other,
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Origin {
        Injected,
        Hardware,
        Other,
    }

    #[derive(Clone, Copy, Debug)]
    struct Provenance {
        device: Device,
        origin: Origin,
        sent: bool,
    }

    impl Provenance {
        fn keyboard_from(self, origin: Origin) -> bool {
            !self.sent && self.device == Device::Keyboard && self.origin == origin
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    struct MessageFields {
        owner: usize,
        message: u32,
        wparam: usize,
        lparam: isize,
    }

    impl MessageFields {
        fn is_fresh_f8_down(self) -> bool {
            // WM_KEYDOWN only: repeat count 1; Alt context, previous down,
            // and up transition all clear. No assumption about OEM scan codes.
            self.message == WM_KEYDOWN
                && self.wparam == F8_VK
                && (self.lparam as u32 & 0xe000_ffff) == 1
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum DispatchPurpose {
        ConfirmF8,
        ShiftReceipt,
    }

    impl DispatchPurpose {
        fn admits(self, at: MessageFields, source: Provenance) -> bool {
            match self {
                // IMO_HARDWARE also includes UIAccess; this provenance is not
                // sender authentication, and is only one part of the proof.
                Self::ConfirmF8 => at.is_fresh_f8_down() && source.keyboard_from(Origin::Hardware),
                Self::ShiftReceipt => {
                    matches!(at.message, WM_KEYDOWN | WM_KEYUP)
                        && source.keyboard_from(Origin::Injected)
                }
            }
        }
    }

    #[derive(Default)]
    struct F8Arm(Cell<bool>); // consumed; no key data retained

    impl F8Arm {
        fn admit(
            &self,
            confirmed: bool,
            guard: impl FnOnce() -> Result<(), Fault>,
        ) -> Result<bool, Fault> {
            if !confirmed || self.0.replace(true) {
                return Ok(false);
            }
            guard()?; // consume even if the scope has been revoked
            Ok(true)
        }
    }

    // The ticket names our scoped dispatch call, NOT a kernel event ID. The
    // Win32 adapter only creates Open from its input-selective queue removal.
    #[derive(Clone, Copy)]
    enum DispatchRoute {
        Open {
            ticket: usize,
            queued: MessageFields,
            purpose: DispatchPurpose,
        },
        Claimed(usize, DispatchPurpose),
        Rejected,
    }

    impl DispatchRoute {
        fn claim(
            &mut self,
            received: MessageFields,
            source: Provenance,
        ) -> Option<DispatchPurpose> {
            *self = match *self {
                Self::Open {
                    ticket,
                    queued,
                    purpose,
                } if queued == received && purpose.admits(received, source) => {
                    Self::Claimed(ticket, purpose)
                }
                _ => Self::Rejected,
            };
            match *self {
                Self::Claimed(_, purpose) => Some(purpose),
                _ => None,
            }
        }

        fn proves(self, ticket: usize, purpose: DispatchPurpose) -> bool {
            matches!(self, Self::Claimed(claimed, proved) if claimed == ticket && proved == purpose)
        }
    }

    #[derive(Clone, Copy, Debug)]
    struct KeyMessage {
        id: WitnessId,
        edge: Edge,
        vk: usize,
        bits: u32,
        source: Provenance,
    }

    impl KeyMessage {
        fn matches(self, id: WitnessId, edge: Edge) -> bool {
            // Win32 WM_KEYDOWN/UP: count 1, Scan 1, no E0/Alt context,
            // previous-state and transition bits match the direction.
            let direction = match edge {
                Edge::Down => 0,
                Edge::Up => 0xc000_0000,
            };
            let relevant_bits = 0xe1ff_ffff; // omit reserved bits 25–28
            self.source.keyboard_from(Origin::Injected) && self.id == id && self.edge == edge && self.vk == 0x10 // VK_SHIFT
                && self.bits & relevant_bits == (direction | (u32::from(LEFT.scan) << 16) | 1)
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
    #[serde(rename_all = "snake_case")]
    enum Fault {
        #[cfg(all(not(test), windows, target_arch = "aarch64"))]
        Setup,
        #[cfg(all(not(test), windows, target_arch = "aarch64"))]
        Teardown,
        Deadline,
        Closed,
        ScopeLost,
        PreheldShift,
        Authority,
        InsertCount,
        ReceiptMissing,
        WrongReceipt,
        Ledger,
        Panicked,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
    #[serde(rename_all = "snake_case")]
    enum Custody {
        #[default]
        Clear,
        Owed,
        Uncertain,
    }

    #[derive(Default, Serialize)]
    struct Facts {
        f8_armed: bool,
        lease_granted: bool,
        down_inserted: Option<u32>,
        down_recorded: bool,
        down_received: bool,
        session_retired: bool,
        exact_release_debt: bool,
        cleanup_attempted: bool,
        emergency_up: bool,
        up_inserted: Option<u32>,
        up_received: bool,
        teardown: bool,
        failure: Option<Fault>,
        cleanup_failure: Option<Fault>,
    }

    // Private to this one example; even the double has no arbitrary key input.
    trait Owner {
        fn now(&self) -> Instant;
        fn arm(&mut self, until: Instant) -> Result<(), Fault>;
        fn id(&self) -> WitnessId;
        // Fresh, direct same-owner/desktop/deadline observation only. No UI
        // dispatch, session service, or separately minted cleanup authority.
        fn fence_effect(&mut self, id: WitnessId, edge: Edge, until: Instant) -> Result<(), Fault>;
        fn insert(&mut self, edge: Edge) -> u32;
        fn receive(&mut self, edge: Edge, until: Instant) -> Result<KeyMessage, Fault>;
    }

    fn contained<T>(work: impl FnOnce() -> T) -> Result<T, Fault> {
        catch_unwind(AssertUnwindSafe(work)).map_err(|panic| {
            // Do not run even a panic payload destructor across FFI/cleanup.
            std::mem::forget(panic);
            Fault::Panicked
        })
    }

    #[derive(Default)]
    struct Trial {
        report: Facts,
        session: Option<(HostSession, SessionToken)>,
        debt: Vec<HeldInput>,
        // Independent of the ledger. A known insertion remains owed even if
        // recording, receiving, or transferring the core debt fails.
        custody: Custody,
    }

    impl Trial {
        fn fail(&mut self, fault: Fault) {
            self.report.failure.get_or_insert(fault);
        }

        fn open(&mut self) -> Result<(), Fault> {
            let mut session = HostSession::new(LOGICAL_HOST, LOGICAL_VIEWER, CAP_INPUT)
                .map_err(|_| Fault::Authority)?;
            let open = Control::Open {
                version: PROTOCOL_VERSION,
                instance: LOGICAL_VIEWER,
                capabilities: CAP_INPUT,
            };
            let admission = session
                .admit(&header(open, OPEN_GENERATION, 0)?, open, SESSION)
                .map_err(|_| Fault::Authority)?;
            self.session = Some((session, admission.token));
            if admission.welcome
                != (Control::Welcome {
                    version: PROTOCOL_VERSION,
                    instance: LOGICAL_HOST,
                    session: SESSION,
                    capabilities: CAP_INPUT,
                })
            {
                return Err(Fault::Authority);
            }
            Ok(())
        }

        fn run(&mut self, owner: &mut impl Owner, start: Instant, until: Instant) {
            let mut effect_until = until;
            let mut scope = None;
            let down = contained(|| {
                owner.arm(until)?;
                self.report.f8_armed = true;
                self.open()?;
                let now = owner.now();
                effect_until = now.checked_add(HOLD).ok_or(Fault::Deadline)?;
                if effect_until >= until {
                    return Err(Fault::Deadline);
                }
                let id = owner.id();
                scope = Some(id);
                let now_ms = now.saturating_duration_since(start).as_millis() as u64;
                let down_until = now.checked_add(DOWN_ADMISSION).ok_or(Fault::Deadline)?;
                self.down(owner, id, now_ms, down_until)
            })
            .and_then(|result| result);
            if let Err(fault) = down {
                self.fail(fault);
            }
            // No window-message dispatch or service query from down insertion
            // through this synchronous retirement and the single up attempt.
            self.finish(owner, scope, effect_until.min(until));
            if let Some(id) = scope
                && self.report.up_inserted == Some(1)
            {
                let receipt = contained(|| {
                    let now = owner.now();
                    if now >= effect_until {
                        return Err(Fault::Deadline);
                    }
                    let receipts_until = now
                        .checked_add(RECEIPT_BUDGET)
                        .ok_or(Fault::Deadline)?
                        .min(until);
                    self.observe(owner, id, receipts_until)
                })
                .and_then(|result| result);
                if let Err(fault) = receipt {
                    self.fail(fault);
                }
            }
        }

        fn down(
            &mut self,
            owner: &mut impl Owner,
            id: WitnessId,
            now_ms: u64,
            until: Instant,
        ) -> Result<(), Fault> {
            let Some((core, token)) = self.session.as_mut() else {
                return Err(Fault::Authority);
            };
            let acquire = Control::Acquire {
                session: SESSION,
                request_id: REQUEST,
            };
            let HostAction::Acquire(pending) = core
                .receive(
                    *token,
                    &header(acquire, INITIAL_GENERATION, 1)?,
                    acquire,
                    now_ms,
                )
                .map_err(|_| Fault::Authority)?
            else {
                return Err(Fault::Authority);
            };
            let Control::AcquireAck {
                session: SESSION,
                request_id: REQUEST,
                lease_id,
            } = core.grant(pending, now_ms).map_err(|_| Fault::Authority)?
            else {
                return Err(Fault::Authority);
            };
            self.report.lease_granted = true;
            let key = Control::Key {
                session: SESSION,
                lease_id,
                key: LEFT,
                pressed: true,
            };
            let HostAction::Input(permit) = core
                .receive(*token, &header(key, INITIAL_GENERATION, 2)?, key, now_ms)
                .map_err(|_| Fault::Authority)?
            else {
                return Err(Fault::Authority);
            };
            if permit.event() != InputEvent::Down(LEFT_SHIFT) {
                return Err(Fault::Authority);
            }

            owner.fence_effect(id, Edge::Down, until)?;
            self.custody = Custody::Uncertain; // result unknown only once we enter insertion
            let count = owner.insert(Edge::Down);
            self.custody = match count {
                0 => Custody::Clear,
                1 => Custody::Owed,
                _ => Custody::Uncertain,
            };
            self.report.down_inserted = Some(count);
            if count != 1 {
                return Err(Fault::InsertCount);
            }
            // Preserve known custody before consuming the real permit. The
            // ledger may allocate; it is not the physical custody witness.
            permit.record_injected().map_err(|_| Fault::Ledger)?;
            self.report.down_recorded = true;
            Ok(())
        }

        fn retire(&mut self) -> Result<(), Fault> {
            if let Some((mut core, token)) = self.session.take() {
                self.debt = core.disconnect(token).map_err(|_| Fault::Ledger)?;
                if !matches!(core.info(token), Err(SessionError::InvalidToken)) {
                    return Err(Fault::Ledger);
                }
                self.report.session_retired = true;
                self.report.exact_release_debt = self.debt.as_slice() == [LEFT_SHIFT];
                if if self.custody == Custody::Owed {
                    !self.report.exact_release_debt
                } else {
                    !self.debt.is_empty()
                } {
                    return Err(Fault::Ledger);
                }
            }
            Ok(())
        }

        fn finish(&mut self, owner: &mut impl Owner, scope: Option<WitnessId>, until: Instant) {
            // Take/fence the real owner even when recording failed. No native
            // up borrows a new permit, and nothing can issue a second attempt.
            if self.session.is_some()
                && let Err(fault) = contained(|| self.retire()).and_then(|result| result)
            {
                self.fail(fault);
            }
            if self.custody == Custody::Owed && !self.report.cleanup_attempted {
                self.report.cleanup_attempted = true;
                self.report.emergency_up = self.report.failure.is_some()
                    || !self.report.exact_release_debt
                    || !self.report.session_retired;
                let cleanup =
                    contained(|| self.release(owner, scope.ok_or(Fault::ScopeLost)?, until))
                        .and_then(|result| result);
                if let Err(fault) = cleanup {
                    self.report.cleanup_failure = Some(fault);
                }
            }
        }

        fn release(
            &mut self,
            owner: &mut impl Owner,
            id: WitnessId,
            until: Instant,
        ) -> Result<(), Fault> {
            owner.fence_effect(id, Edge::Up, until)?;
            self.custody = Custody::Uncertain;
            let count = owner.insert(Edge::Up);
            self.report.up_inserted = Some(count);
            if count == 0 {
                self.custody = Custody::Owed;
            }
            if count != 1 {
                return Err(Fault::InsertCount);
            }
            Ok(())
        }

        fn observe(
            &mut self,
            owner: &mut impl Owner,
            id: WitnessId,
            until: Instant,
        ) -> Result<(), Fault> {
            if self.report.up_inserted != Some(1) {
                return Err(Fault::InsertCount);
            }
            receive_exact(owner, id, Edge::Down, until)?;
            self.report.down_received = true;
            receive_exact(owner, id, Edge::Up, until)?;
            self.report.up_received = true;
            // Neither insertion alone nor a single receipt clears delivery debt.
            if let Some(index) = self.debt.iter().position(|&held| held == LEFT_SHIFT) {
                self.debt.remove(index);
            }
            self.custody = Custody::Clear;
            Ok(())
        }

        fn clear(&self) -> bool {
            self.session.is_none() && self.custody == Custody::Clear && self.debt.is_empty()
        }

        fn complete(&self) -> ExitCode {
            let f = &self.report;
            if f.failure.is_none()
                && f.cleanup_failure.is_none()
                && f.f8_armed
                && f.lease_granted
                && f.down_inserted == Some(1)
                && f.down_recorded
                && f.down_received
                && f.session_retired
                && f.exact_release_debt
                && f.cleanup_attempted
                && !f.emergency_up
                && f.up_inserted == Some(1)
                && f.up_received
                && self.clear()
                && f.teardown
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
    }

    fn receive_exact(
        owner: &mut impl Owner,
        id: WitnessId,
        edge: Edge,
        until: Instant,
    ) -> Result<(), Fault> {
        if owner.now() >= until {
            return Err(Fault::Deadline);
        }
        let msg = owner.receive(edge, until)?;
        if owner.now() >= until {
            return Err(Fault::Deadline);
        }
        if owner.id() != id || !msg.matches(id, edge) {
            return Err(Fault::WrongReceipt);
        }
        Ok(())
    }

    fn header(control: Control, generation: u64, sequence: u64) -> Result<Header, Fault> {
        let mut bytes = [0; MAX_CONTROL_BODY];
        let payload = encode_control(&control, &mut bytes).map_err(|_| Fault::Authority)?;
        Header::new(Kind::Control, generation, sequence, payload.len() as u32)
            .map_err(|_| Fault::Authority)
    }

    fn write_report(out: &mut impl Write, trial: &Trial) -> std::io::Result<()> {
        #[derive(Serialize)]
        struct Record<'a> {
            probe: &'static str,
            #[serde(flatten)]
            facts: &'a Facts,
            no_owed_key: bool,
            emergency_custody: Custody,
            core_releases_owed: usize,
        }
        // Only fixed-schema scalars; no path, device, timing, marker or key log.
        let bytes = serde_json::to_vec(&Record {
            probe: "owned_key_release",
            facts: &trial.report,
            no_owed_key: trial.clear(),
            emergency_custody: trial.custody,
            core_releases_owed: trial.debt.len(),
        })?;
        out.write_all(&bytes)?;
        out.write_all(b"\n")?;
        out.flush()
    }

    #[cfg(all(not(test), windows, target_arch = "aarch64"))]
    pub(super) mod native {
        use super::*;
        use crate::windows_desktop::{
            native::{interactive, ordinary_desktop, receives_input},
            with_current_owner,
        };
        use std::{io, thread};
        use windows::{
            Win32::{
                Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
                Graphics::Gdi::{COLOR_WINDOW, HBRUSH},
                Storage::FileSystem::{FILE_TYPE_DISK, GetFileType},
                System::{
                    Console::{GetStdHandle, STD_OUTPUT_HANDLE},
                    LibraryLoader::GetModuleHandleW,
                    Performance::QueryPerformanceCounter,
                    Threading::{GetCurrentProcessId, GetCurrentThreadId},
                },
                UI::{
                    Input::{
                        GetCurrentInputMessageSource, IMDT_KEYBOARD, IMDT_MOUSE, IMO_HARDWARE,
                        IMO_INJECTED, INPUT_MESSAGE_SOURCE,
                        KeyboardAndMouse::{
                            GetActiveWindow, GetAsyncKeyState, GetFocus, INPUT, INPUT_0,
                            INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
                            KEYEVENTF_SCANCODE, SendInput, VIRTUAL_KEY, VK_LSHIFT,
                        },
                    },
                    WindowsAndMessaging::{
                        CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow,
                        DispatchMessageW, GetForegroundWindow, GetMessageExtraInfo,
                        GetWindowThreadProcessId, HTCLOSE, IDC_ARROW, ISMEX_NOSEND,
                        InSendMessageEx, LoadCursorW, MSG, PEEK_MESSAGE_REMOVE_TYPE, PM_QS_INPUT,
                        PM_QS_PAINT, PM_QS_POSTMESSAGE, PM_QS_SENDMESSAGE, PM_REMOVE, PeekMessageW,
                        RegisterClassW, SC_CLOSE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER,
                        SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetWindowPos, UnregisterClassW,
                        WA_INACTIVE, WINDOW_EX_STYLE, WM_ACTIVATE, WM_ACTIVATEAPP, WM_CLOSE,
                        WM_CONTEXTMENU, WM_DESTROY, WM_KILLFOCUS, WM_MOUSEMOVE, WM_NCCREATE,
                        WM_NCDESTROY, WM_NCLBUTTONDBLCLK, WM_NCLBUTTONDOWN, WM_NCLBUTTONUP,
                        WM_NCMOUSEMOVE, WM_NCRBUTTONDOWN, WM_NCRBUTTONUP, WM_QUIT, WM_SYSCOMMAND,
                        WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSW, WS_CAPTION, WS_SYSMENU,
                    },
                },
            },
            core::{PCWSTR, w},
        };

        const CLASS: PCWSTR = w!("Union.B5.OwnedKeyRelease");
        const TITLE: PCWSTR = w!("Union Shift release witness - focus here, then press F8 once");
        const OPERATOR_BUDGET: Duration = Duration::from_secs(20);
        const RECEIPT_POLLS: usize = 16_384;

        enum InputEvidence {
            F8,
            Shift(KeyMessage),
        }

        struct Latches {
            hwnd: Cell<Option<HWND>>,
            creating: Cell<bool>,
            tearing_down: Cell<bool>,
            destroyed: Cell<bool>,
            abort: Cell<Option<Fault>>,
            route: Cell<Option<DispatchRoute>>,
            checking_source: Cell<bool>,
            key: Cell<Option<KeyMessage>>,
        }

        impl Latches {
            const fn new() -> Self {
                Self {
                    hwnd: Cell::new(None),
                    creating: Cell::new(false),
                    tearing_down: Cell::new(false),
                    destroyed: Cell::new(false),
                    abort: Cell::new(None),
                    route: Cell::new(None),
                    checking_source: Cell::new(false),
                    key: Cell::new(None),
                }
            }
            fn abort(&self, fault: Fault) {
                if self.abort.get().is_none() {
                    self.abort.set(Some(fault));
                }
            }
        }

        thread_local! { static OBS: Latches = const { Latches::new() }; }

        struct DispatchScope<'a>(&'a Latches);

        impl Drop for DispatchScope<'_> {
            fn drop(&mut self) {
                self.0.route.set(None);
                self.0.checking_source.set(false);
                self.0.key.set(None);
            }
        }

        fn fields(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> MessageFields {
            MessageFields {
                owner: hwnd.0 as usize,
                message,
                wparam: wp.0,
                lparam: lp.0,
            }
        }

        fn input_entry(s: &Latches, at: MessageFields) -> Option<(DispatchPurpose, Provenance)> {
            let mut route = s.route.get()?; // never a receipt while peeking or in control dispatch
            if s.checking_source.get()
                || !matches!(route, DispatchRoute::Open { queued, .. } if queued == at)
            {
                s.route.set(Some(DispatchRoute::Rejected));
                return None; // invalidate on the first unexpected or nested entry
            }
            // SAFETY: these are observations of the current WndProc context.
            // InSendMessageEx only covers other-thread sends. The independent
            // positive device check rejects SendMessage (including same-thread:
            // Microsoft documents IMDT_UNAVAILABLE until it returns).
            s.checking_source.set(true); // reserve entry; do not claim a route yet
            let mut native = INPUT_MESSAGE_SOURCE::default();
            let sent = unsafe { InSendMessageEx(None) } != ISMEX_NOSEND;
            let sourced = !sent && unsafe { GetCurrentInputMessageSource(&mut native) }.is_ok();
            s.checking_source.set(false);
            if !sourced || !matches!(s.route.get(), Some(DispatchRoute::Open { .. })) {
                s.route.set(Some(DispatchRoute::Rejected));
                return None;
            }
            let source = Provenance {
                device: match native.deviceType {
                    IMDT_KEYBOARD => Device::Keyboard,
                    IMDT_MOUSE => Device::Mouse,
                    _ => Device::Other,
                },
                origin: match native.originId {
                    IMO_INJECTED => Origin::Injected,
                    IMO_HARDWARE => Origin::Hardware,
                    _ => Origin::Other,
                },
                sent,
            };
            let claimed = route.claim(at, source);
            s.route.set(Some(route));
            claimed.map(|purpose| (purpose, source))
        }

        unsafe extern "system" fn wndproc(
            hwnd: HWND,
            message: u32,
            wp: WPARAM,
            lp: LPARAM,
        ) -> LRESULT {
            match contained(|| OBS.with(|s| observe(s, hwnd, message, wp, lp))) {
                Ok(result) => result,
                Err(fault) => {
                    let _ = OBS.try_with(|s| s.abort(fault));
                    LRESULT(0)
                }
            }
        }

        fn observe(s: &Latches, hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
            // Inspect the first entry before normal window handling or any
            // callback-capable work. An invalid/nested entry spoils this slot.
            let provenance = input_entry(s, fields(hwnd, message, wp, lp));
            if message == WM_NCCREATE {
                if !s.creating.replace(false) || s.hwnd.get().is_some() {
                    return LRESULT(0);
                }
                s.hwnd.set(Some(hwnd));
            }
            if s.hwnd.get() == Some(hwnd) {
                match message {
                    WM_CLOSE => {
                        s.abort(Fault::Closed);
                        return LRESULT(0);
                    }
                    WM_DESTROY | WM_NCDESTROY => {
                        if !s.tearing_down.get() {
                            s.abort(Fault::ScopeLost);
                        }
                        if message == WM_NCDESTROY {
                            s.hwnd.set(None);
                            s.destroyed.set(true);
                        }
                    }
                    WM_KILLFOCUS | WM_ACTIVATE | WM_ACTIVATEAPP => {
                        let lost = message == WM_KILLFOCUS
                            || (message == WM_ACTIVATE && wp.0 as u16 == WA_INACTIVE as u16)
                            || (message == WM_ACTIVATEAPP && wp.0 == 0);
                        if lost && !s.tearing_down.get() {
                            s.abort(Fault::ScopeLost);
                        }
                    }
                    WM_SYSCOMMAND => {
                        if wp.0 & 0xfff0 == SC_CLOSE as usize {
                            s.abort(Fault::Closed);
                        }
                        return LRESULT(0); // no system menu, move, or resize modal loop
                    }
                    WM_NCLBUTTONDOWN => {
                        if wp.0 == HTCLOSE as usize {
                            s.abort(Fault::Closed);
                        }
                        return LRESULT(0);
                    }
                    WM_NCLBUTTONDBLCLK | WM_NCLBUTTONUP | WM_NCRBUTTONDOWN | WM_NCRBUTTONUP
                    | WM_CONTEXTMENU => return LRESULT(0),
                    WM_KEYDOWN | WM_KEYUP => {
                        // F8 confirmation is the route claim itself. Never
                        // stash a key tuple or query extra info for that route.
                        if let Some((DispatchPurpose::ShiftReceipt, source)) = provenance {
                            // SAFETY: read thread extra info only for a positively
                            // sourced input in the active dispatch. Correlation,
                            // not a unique kernel event ID or sender credential.
                            let marker = unsafe { GetMessageExtraInfo() }.0 as usize;
                            s.key.set(Some(KeyMessage {
                                id: WitnessId {
                                    owner: hwnd.0 as usize,
                                    marker,
                                },
                                edge: if message == WM_KEYDOWN {
                                    Edge::Down
                                } else {
                                    Edge::Up
                                },
                                vk: wp.0,
                                bits: lp.0 as u32,
                                source,
                            }));
                        }
                        return LRESULT(0);
                    }
                    WM_SYSKEYDOWN | WM_SYSKEYUP => return LRESULT(0),
                    _ => {}
                }
            }
            // SAFETY: original Win32 callback arguments. Normal non-effect
            // window handling (including ordinary activation on a real click).
            unsafe { DefWindowProcW(hwnd, message, wp, lp) }
        }

        struct Window {
            instance: Option<HINSTANCE>, // registered class, not owned module
            hwnd: Option<HWND>,
            thread: u32,
            process: u32,
            marker: usize,
            confirmation: F8Arm,
        }

        impl Window {
            fn new() -> Self {
                // SAFETY: identity of this owner thread and process only.
                let (thread, process) = unsafe { (GetCurrentThreadId(), GetCurrentProcessId()) };
                Self {
                    instance: None,
                    hwnd: None,
                    thread,
                    process,
                    marker: 0,
                    confirmation: F8Arm::default(),
                }
            }

            fn create(&mut self, until: Instant) -> Result<(), Fault> {
                Self::before(until)?;
                let mut counter = 0;
                // SAFETY: valid local out pointer; borrow this module; cursor
                // and system color are ordinary shared, not owned resources.
                let (instance, cursor) = unsafe {
                    QueryPerformanceCounter(&mut counter).map_err(|_| Fault::Setup)?;
                    (
                        HINSTANCE(
                            GetModuleHandleW(PCWSTR::null())
                                .map_err(|_| Fault::Setup)?
                                .0,
                        ),
                        LoadCursorW(None, IDC_ARROW).map_err(|_| Fault::Setup)?,
                    )
                };
                // Run-specific, opaque diagnostic correlation, not authority.
                self.marker = ((counter as usize).rotate_left(17) ^ self.process as usize) | 1;
                let class = WNDCLASSW {
                    lpfnWndProc: Some(wndproc),
                    hInstance: instance,
                    hCursor: cursor,
                    hbrBackground: HBRUSH((COLOR_WINDOW.0 as usize + 1) as *mut _),
                    lpszClassName: CLASS,
                    ..Default::default()
                };
                // SAFETY: initialized class with a static name and contained callback.
                if unsafe { RegisterClassW(&class) } == 0 {
                    return Err(Fault::Setup);
                }
                self.instance = Some(instance);
                OBS.with(|s| s.creating.set(true));
                // SAFETY: registered class, no parent, no userdata or active
                // Rust borrow across synchronous callbacks.
                let created = unsafe {
                    CreateWindowExW(
                        WINDOW_EX_STYLE(0),
                        CLASS,
                        TITLE,
                        WS_CAPTION | WS_SYSMENU,
                        CW_USEDEFAULT,
                        CW_USEDEFAULT,
                        460,
                        160,
                        None,
                        None,
                        Some(instance),
                        None,
                    )
                };
                OBS.with(|s| s.creating.set(false));
                self.hwnd = Some(created.map_err(|_| Fault::Setup)?);
                let hwnd = self.owned_hwnd().ok_or(Fault::Setup)?;
                Self::before(until)?;
                // SAFETY: exact private HWND. Show only, with no activation,
                // move, resize, or z-order request. The operator chooses focus.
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
                .map_err(|_| Fault::Setup)?;
                Self::before(until)
            }

            fn owned_hwnd(&self) -> Option<HWND> {
                let hwnd = self.hwnd?;
                if !OBS.with(|s| s.hwnd.get() == Some(hwnd)) {
                    return None;
                }
                let mut pid = 0;
                // SAFETY: observe only this returned/live HWND, using a local
                // out pointer. No thread input attachment or focus mutation.
                let matches = unsafe {
                    GetCurrentThreadId() == self.thread
                        && GetWindowThreadProcessId(hwnd, Some(&mut pid)) == self.thread
                        && pid == self.process
                };
                (matches && OBS.with(|s| s.hwnd.get() == Some(hwnd))).then_some(hwnd)
            }

            fn sticky() -> Result<(), Fault> {
                OBS.with(|s| s.abort.get().map_or(Ok(()), Err))
            }

            fn before(until: Instant) -> Result<(), Fault> {
                Self::sticky()?;
                if Instant::now() >= until {
                    return Err(Fault::Deadline);
                }
                Ok(())
            }

            fn current(&self) -> bool {
                if Self::sticky().is_err() {
                    return false;
                }
                let matched = self.owned_hwnd().is_some_and(|hwnd| {
                    // SAFETY: non-mutating samples; foreground equality does
                    // not reserve the focus target through SendInput.
                    unsafe {
                        GetActiveWindow() == hwnd
                            && GetFocus() == hwnd
                            && GetForegroundWindow() == hwnd
                    }
                });
                if !matched {
                    OBS.with(|s| s.abort(Fault::ScopeLost));
                }
                matched && Self::sticky().is_ok()
            }

            fn guard(&self, until: Instant) -> Result<(), Fault> {
                Self::before(until)?;
                if !with_current_owner(|| self.current(), interactive) {
                    OBS.with(|s| s.abort(Fault::ScopeLost));
                    return Self::sticky();
                }
                Self::before(until)
            }

            #[inline(never)] // distinguish the service-free boundary in the linked image
            fn direct_guard(&self, until: Instant) -> Result<(), Fault> {
                Self::before(until)?;
                if !with_current_owner(
                    || self.current(),
                    || ordinary_desktop().is_some_and(receives_input),
                ) {
                    OBS.with(|s| s.abort(Fault::ScopeLost));
                    return Self::sticky();
                }
                Self::before(until)
            }

            fn peek(
                hwnd: HWND,
                msg: &mut MSG,
                classes: PEEK_MESSAGE_REMOVE_TYPE,
                until: Instant,
            ) -> Result<bool, Fault> {
                Self::before(until)?;
                // SAFETY: valid output and our private HWND. Even a filtered
                // Peek can dispatch sent/nonqueued callbacks; no route is open.
                let pending =
                    unsafe { PeekMessageW(msg, Some(hwnd), 0, 0, PM_REMOVE | classes) }.as_bool();
                Self::before(until)?;
                if !pending {
                    return Ok(false);
                }
                if msg.message == WM_QUIT {
                    OBS.with(|s| s.abort(Fault::Closed));
                    return Err(Fault::Closed);
                }
                if msg.hwnd != hwnd {
                    OBS.with(|s| s.abort(Fault::ScopeLost));
                    return Err(Fault::ScopeLost);
                }
                Ok(true)
            }

            fn pump(
                &self,
                purpose: DispatchPurpose,
                until: Instant,
            ) -> Result<(bool, Option<InputEvidence>), Fault> {
                Self::before(until)?;
                let Some(hwnd) = self.owned_hwnd() else {
                    OBS.with(|s| s.abort(Fault::ScopeLost));
                    return Err(Fault::ScopeLost);
                };
                let receiving = purpose == DispatchPurpose::ShiftReceipt;
                let mut controls = PM_QS_POSTMESSAGE | PM_QS_SENDMESSAGE;
                if !receiving {
                    controls |= PM_QS_PAINT;
                }
                let mut msg = MSG::default();
                let control = Self::peek(hwnd, &mut msg, controls, until)?;
                if control {
                    if receiving
                        && !matches!(
                            msg.message,
                            WM_CLOSE
                                | WM_KILLFOCUS
                                | WM_ACTIVATE
                                | WM_ACTIVATEAPP
                                | WM_SYSCOMMAND
                                | WM_NCLBUTTONDOWN
                        )
                    {
                        return Err(Fault::WrongReceipt);
                    }
                    // SAFETY: unchanged owned MSG, no receipt route and no translation.
                    unsafe { DispatchMessageW(&msg) };
                    Self::before(until)?;
                }
                // The queue witness is PM_REMOVE with PM_QS_INPUT only, not a
                // key-shaped tuple returned by the all/posted-message read.
                if !Self::peek(hwnd, &mut msg, PM_QS_INPUT, until)? {
                    return Ok((control, None));
                }
                match (purpose, msg.message) {
                    (DispatchPurpose::ShiftReceipt, WM_KEYDOWN | WM_KEYUP) => {
                        let key = Self::dispatch_input(&msg, purpose);
                        Self::before(until)?;
                        return Ok((true, Some(key.ok_or(Fault::WrongReceipt)?)));
                    }
                    (DispatchPurpose::ShiftReceipt, WM_MOUSEMOVE | WM_NCMOUSEMOVE) => {}
                    (DispatchPurpose::ShiftReceipt, _) => return Err(Fault::WrongReceipt),
                    (DispatchPurpose::ConfirmF8, WM_KEYDOWN)
                        if fields(msg.hwnd, msg.message, msg.wParam, msg.lParam)
                            .is_fresh_f8_down() =>
                    {
                        let confirmation = Self::dispatch_input(&msg, purpose);
                        Self::before(until)?;
                        return Ok((true, confirmation));
                    }
                    (DispatchPurpose::ConfirmF8, _) => {
                        // SAFETY: unchanged owned MSG, no receipt route or translation.
                        unsafe { DispatchMessageW(&msg) };
                        Self::before(until)?;
                    }
                }
                Ok((true, None))
            }

            fn dispatch_input(msg: &MSG, purpose: DispatchPurpose) -> Option<InputEvidence> {
                OBS.with(|s| {
                    if s.route.get().is_some() {
                        s.route.set(Some(DispatchRoute::Rejected));
                        return None;
                    }
                    // Bind the one-shot slot to this exact immutable MSG borrow
                    // from the input-selective removal. No pumping, translating,
                    // reposting, or other dispatch while the slot is open.
                    let ticket = std::ptr::from_ref(msg).addr();
                    let _scope = DispatchScope(s);
                    s.route.set(Some(DispatchRoute::Open {
                        ticket,
                        queued: fields(msg.hwnd, msg.message, msg.wParam, msg.lParam),
                        purpose,
                    }));
                    // SAFETY: dispatch this exact input-only MSG to our WndProc.
                    // The slot can only be claimed by the first entry with the
                    // matching fields and the purpose-specific positive source.
                    unsafe { DispatchMessageW(msg) };
                    if !s
                        .route
                        .get()
                        .is_some_and(|route| route.proves(ticket, purpose))
                    {
                        return None;
                    }
                    match purpose {
                        DispatchPurpose::ConfirmF8 => Some(InputEvidence::F8),
                        DispatchPurpose::ShiftReceipt => s.key.get().map(InputEvidence::Shift),
                    }
                })
            }

            fn destroy(&mut self) -> Result<(), Fault> {
                OBS.with(|s| s.tearing_down.set(true));
                let window_clean = if self.hwnd.is_some() {
                    self.owned_hwnd().is_some_and(|hwnd| {
                        // SAFETY: exact still-live private HWND and owner thread,
                        // no effect custody handled in WndProc.
                        unsafe { DestroyWindow(hwnd) }.is_ok()
                            && OBS.with(|s| s.destroyed.get() && s.hwnd.get().is_none())
                    })
                } else {
                    OBS.with(|s| s.hwnd.get().is_none())
                };
                self.hwnd = None;
                let class_clean = self.instance.take().is_none_or(|instance| {
                    // SAFETY: own registration for this class/module only.
                    unsafe { UnregisterClassW(CLASS, Some(instance)) }.is_ok()
                });
                if window_clean && class_clean {
                    Ok(())
                } else {
                    Err(Fault::Teardown)
                }
            }
        }

        impl Owner for Window {
            fn now(&self) -> Instant {
                Instant::now()
            }

            fn arm(&mut self, until: Instant) -> Result<(), Fault> {
                loop {
                    Self::before(until)?;
                    let (activity, evidence) = self.pump(DispatchPurpose::ConfirmF8, until)?;
                    if self.confirmation.admit(
                        matches!(evidence, Some(InputEvidence::F8)),
                        || {
                            self.guard(until)?;
                            // SAFETY: one pre-held-state check, only left Shift and
                            // only at admission. Ignore the historical low bit.
                            if unsafe { GetAsyncKeyState(i32::from(VK_LSHIFT.0)) } < 0 {
                                return Err(Fault::PreheldShift);
                            }
                            Self::before(until)
                        },
                    )? {
                        return Ok(());
                    }
                    if !activity {
                        // Pre-arm only; never sleep during custody or receipts.
                        thread::sleep(Duration::from_millis(1));
                    }
                }
            }

            fn id(&self) -> WitnessId {
                WitnessId {
                    owner: self.hwnd.map_or(0, |hwnd| hwnd.0 as usize),
                    marker: self.marker,
                }
            }

            fn fence_effect(
                &mut self,
                id: WitnessId,
                _edge: Edge,
                until: Instant,
            ) -> Result<(), Fault> {
                if id != self.id() {
                    OBS.with(|s| s.abort(Fault::ScopeLost));
                }
                self.direct_guard(until)
            }

            #[inline(never)] // keep one auditable native insertion site
            fn insert(&mut self, edge: Edge) -> u32 {
                let up = if edge == Edge::Up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                };
                let fixed = INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: LEFT.scan,
                            dwFlags: KEYEVENTF_SCANCODE | up,
                            time: 0,
                            dwExtraInfo: self.marker,
                        },
                    },
                };
                // SAFETY: one initialized Scan 1 nonextended left-Shift
                // record immediately following the direct owner/desktop fence.
                // SendInput has no HWND parameter; the guard is observational.
                unsafe { SendInput(&[fixed], size_of::<INPUT>() as i32) }
            }

            fn receive(&mut self, _edge: Edge, until: Instant) -> Result<KeyMessage, Fault> {
                // Called only after accepted up insertion. This is observation,
                // never a retry or an input effect.
                self.direct_guard(until)?;
                for _ in 0..RECEIPT_POLLS {
                    Self::before(until)?;
                    if !self.current() {
                        return Err(Self::sticky().err().unwrap_or(Fault::ScopeLost));
                    }
                    if let Some(evidence) = self.pump(DispatchPurpose::ShiftReceipt, until)?.1 {
                        let InputEvidence::Shift(key) = evidence else {
                            return Err(Fault::WrongReceipt);
                        };
                        self.direct_guard(until)?;
                        return Ok(key);
                    }
                }
                Err(Fault::ReceiptMissing)
            }
        }

        pub(in crate::witness) fn run() -> ExitCode {
            if !opted_in(std::env::args_os().skip(1)) {
                return ExitCode::from(2);
            }
            // Only the supervisor can establish a synchronous local regular
            // file and independently read back the final record. Reject invalid or
            // non-disk endpoints before any UI. Never write to stderr.
            // SAFETY: borrow the inherited stdout handle; do not close/replace it.
            if !unsafe {
                GetStdHandle(STD_OUTPUT_HANDLE)
                    .is_ok_and(|handle| GetFileType(handle) == FILE_TYPE_DISK)
            } {
                return ExitCode::from(2);
            }
            std::panic::set_hook(Box::new(|_| {})); // no logging during a caught unwind
            let start = Instant::now();
            let until = start + OPERATOR_BUDGET;
            let mut trial = Trial::default();
            let mut window = Window::new();
            match contained(|| window.create(until)).and_then(|result| result) {
                Ok(()) => trial.run(&mut window, start, until),
                Err(fault) => trial.fail(fault),
            }
            // DestroyWindow invokes WndProc. If insertion state is still owed
            // or unknown without an accepted up, do not enter more window code.
            // The final failure reports retained custody and no verified teardown.
            if trial.custody == Custody::Clear || trial.report.up_inserted == Some(1) {
                match contained(|| window.destroy()).and_then(|result| result) {
                    Ok(()) => trial.report.teardown = true,
                    Err(fault) => trial.fail(fault),
                }
            }
            if let Err(fault) = Window::before(until) {
                trial.fail(fault);
            }
            let mut out = io::stdout().lock();
            // Writing and flushing a record is not a supervisor readback.
            if write_report(&mut out, &trial).is_ok() {
                trial.complete()
            } else {
                ExitCode::FAILURE
            }
        }
    }

    #[cfg(all(not(test), windows, target_arch = "aarch64"))]
    pub(super) fn native_main() -> ExitCode {
        native::run()
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::{ffi::OsString, io, time::Duration};

        const WITNESS: WitnessId = WitnessId {
            owner: 11,
            marker: 19,
        };
        const INJECTED: Provenance = Provenance {
            device: Device::Keyboard,
            origin: Origin::Injected,
            sent: false,
        };
        const MOUSE: Provenance = Provenance {
            device: Device::Mouse,
            origin: Origin::Hardware,
            sent: false,
        };
        const DOWN: KeyMessage = KeyMessage {
            id: WITNESS,
            edge: Edge::Down,
            vk: 0x10,
            bits: 0x002a_0001,
            source: INJECTED,
        };
        const UP: KeyMessage = KeyMessage {
            edge: Edge::Up,
            bits: 0xc02a_0001,
            ..DOWN
        };

        #[derive(Default)]
        struct ArmDouble(F8Arm);
        impl ArmDouble {
            fn admit(&mut self, o: Observation) -> Result<bool, Fault> {
                if o.removed.owner != WITNESS.owner {
                    return Err(Fault::ScopeLost);
                }
                self.0
                    .admit(proved_route(o, DispatchPurpose::ConfirmF8), || o.scope)
            }
        }
        fn proved_route(o: Observation, purpose: DispatchPurpose) -> bool {
            let Some(source) = o.source.filter(|_| o.input_only) else {
                return false;
            };
            let mut route = DispatchRoute::Open {
                ticket: 1,
                queued: o.removed,
                purpose,
            };
            route.claim(o.received, source);
            if o.nested {
                route.claim(o.received, source);
            }
            route.proves(1, purpose)
        }
        fn shift_route(o: Observation) -> bool {
            o.removed.owner == WITNESS.owner && proved_route(o, DispatchPurpose::ShiftReceipt)
        }

        // Beginning of byte-identical R1-model / candidate assertions.
        const HARDWARE_KEY: Provenance = Provenance {
            origin: Origin::Hardware,
            ..INJECTED
        };
        const PRESS: MessageFields = MessageFields {
            owner: WITNESS.owner,
            message: 0x0100, // WM_KEYDOWN
            wparam: 0x77,    // VK_F8
            lparam: 1,
        };
        const SHIFT_DOWN: MessageFields = MessageFields {
            wparam: 0x10,
            lparam: 0x002a_0001,
            ..PRESS
        };
        const CLIENT_DOWN: MessageFields = MessageFields {
            message: 0x0201, // WM_LBUTTONDOWN
            wparam: 0,
            lparam: 0,
            ..PRESS
        };
        const CLIENT_UP: MessageFields = MessageFields {
            message: 0x0202, // WM_LBUTTONUP
            ..CLIENT_DOWN
        };
        const NONCLIENT_BUTTON: MessageFields = MessageFields {
            message: 0x00a1, // WM_NCLBUTTONDOWN (not a close target)
            ..CLIENT_DOWN
        };

        // Pure descriptions of observations. No OS message is constructed or sent.
        #[derive(Clone, Copy)]
        struct Observation {
            input_only: bool,
            removed: MessageFields,
            received: MessageFields,
            source: Option<Provenance>,
            nested: bool,
            scope: Result<(), Fault>,
        }
        impl Observation {
            const fn input(message: MessageFields, source: Provenance) -> Self {
                Self {
                    input_only: true,
                    removed: message,
                    received: message,
                    source: Some(source),
                    nested: false,
                    scope: Ok(()),
                }
            }
        }
        const FRESH: Observation = Observation::input(PRESS, HARDWARE_KEY);

        #[test]
        fn f8_confirmation_exact_fresh_press_is_one_shot() {
            let mut arm = ArmDouble::default();
            assert_eq!([arm.admit(FRESH), arm.admit(FRESH)], [Ok(true), Ok(false)]);
        }

        #[test]
        fn f8_confirmation_never_arms_on_mouse_gestures() {
            let down = Observation::input(CLIENT_DOWN, MOUSE);
            let up = Observation::input(CLIENT_UP, MOUSE);
            let nonclient = Observation::input(NONCLIENT_BUTTON, MOUSE);
            let observed: Vec<Vec<_>> = [&[down][..], &[up], &[down, up], &[down, nonclient, up]]
                .into_iter()
                .map(|steps| {
                    let mut arm = ArmDouble::default();
                    steps.iter().map(|&v| arm.admit(v)).collect()
                })
                .collect();
            assert_eq!(
                observed,
                [
                    vec![Ok(false)],    // down only
                    vec![Ok(false)],    // up only
                    vec![Ok(false); 2], // ordinary click
                    vec![Ok(false); 3], // split edges
                ]
            );
        }

        #[test]
        fn f8_confirmation_rejects_other_keys_and_noninitial_down_shapes() {
            let mut arm = ArmDouble::default();
            for value in [
                MessageFields {
                    message: 0x0101,
                    ..PRESS
                }, // WM_KEYUP
                MessageFields {
                    message: 0x0104,
                    ..PRESS
                }, // WM_SYSKEYDOWN
                MessageFields {
                    wparam: 0x78,
                    ..PRESS
                }, // F9
                MessageFields { lparam: 0, ..PRESS }, // zero repeat count
                MessageFields { lparam: 2, ..PRESS }, // coalesced repeat count
                MessageFields {
                    lparam: 0x2000_0001,
                    ..PRESS
                }, // ALT context
                MessageFields {
                    lparam: 0x4000_0001,
                    ..PRESS
                }, // previous down
                MessageFields {
                    lparam: 0x8000_0001,
                    ..PRESS
                }, // up transition
            ] {
                assert_eq!(
                    arm.admit(Observation::input(value, HARDWARE_KEY)),
                    Ok(false)
                );
            }
            assert_eq!(
                arm.admit(Observation::input(
                    MessageFields { owner: 12, ..PRESS },
                    HARDWARE_KEY
                )),
                Err(Fault::ScopeLost)
            );
        }

        #[test]
        fn f8_confirmation_rejects_unbound_sent_nested_and_wrong_provenance() {
            let mut arm = ArmDouble::default();
            for observation in [
                Observation {
                    input_only: false,
                    ..FRESH
                },
                Observation {
                    source: None,
                    ..FRESH
                },
                Observation {
                    source: Some(INJECTED),
                    ..FRESH
                },
                Observation {
                    source: Some(MOUSE),
                    ..FRESH
                },
                Observation {
                    source: Some(Provenance {
                        origin: Origin::Other,
                        ..HARDWARE_KEY
                    }),
                    ..FRESH
                },
                Observation {
                    source: Some(Provenance {
                        device: Device::Other,
                        ..HARDWARE_KEY
                    }),
                    ..FRESH
                },
                Observation {
                    source: Some(Provenance {
                        sent: true,
                        ..HARDWARE_KEY
                    }),
                    ..FRESH
                },
                Observation {
                    received: MessageFields { owner: 12, ..PRESS },
                    ..FRESH
                },
                Observation {
                    received: MessageFields {
                        wparam: 0x78,
                        ..PRESS
                    },
                    ..FRESH
                },
                Observation {
                    received: MessageFields { lparam: 2, ..PRESS },
                    ..FRESH
                },
                Observation {
                    nested: true,
                    ..FRESH
                },
            ] {
                assert_eq!(arm.admit(observation), Ok(false));
            }
        }

        #[test]
        fn f8_confirmation_requires_fresh_scope_and_does_not_retry_revoked_admission() {
            for fault in [
                Fault::ScopeLost,
                Fault::Closed,
                Fault::Deadline,
                Fault::PreheldShift,
            ] {
                let mut arm = ArmDouble::default();
                assert_eq!(
                    [
                        arm.admit(Observation {
                            scope: Err(fault),
                            ..FRESH
                        }),
                        arm.admit(FRESH),
                    ],
                    [Err(fault), Ok(false)]
                );
            }
        }

        #[test]
        fn f8_confirmation_and_injected_shift_receipt_are_distinct() {
            assert!(!shift_route(FRESH));
            assert!(!shift_route(Observation::input(SHIFT_DOWN, HARDWARE_KEY)));
            assert!(
                !KeyMessage {
                    source: HARDWARE_KEY,
                    ..DOWN
                }
                .matches(WITNESS, Edge::Down)
            );
            assert!(shift_route(Observation::input(SHIFT_DOWN, INJECTED)));
            assert!(shift_route(Observation::input(
                MessageFields {
                    message: 0x0101,
                    lparam: 0xc02a_0001,
                    ..SHIFT_DOWN
                },
                INJECTED
            )));
            assert!(!shift_route(Observation {
                input_only: false,
                ..Observation::input(SHIFT_DOWN, INJECTED)
            }));
            assert!(!shift_route(Observation {
                nested: true,
                ..Observation::input(SHIFT_DOWN, INJECTED)
            }));
            assert_eq!(
                ArmDouble::default().admit(Observation::input(PRESS, INJECTED)),
                Ok(false)
            );
        }
        // End of byte-identical R1-model / candidate assertions.

        #[derive(Clone, Debug, PartialEq, Eq)]
        enum Call {
            Arm,
            SessionService,
            Preheld,
            DirectGuard(Edge),
            Insert(Edge),
            Receive(Edge),
        }
        const PREPARED: [Call; 3] = [Call::Arm, Call::SessionService, Call::Preheld];
        const EFFECTS: [Call; 4] = [
            Call::DirectGuard(Edge::Down),
            Call::Insert(Edge::Down),
            Call::DirectGuard(Edge::Up),
            Call::Insert(Edge::Up),
        ];
        const OBSERVATIONS: [Call; 2] = [Call::Receive(Edge::Down), Call::Receive(Edge::Up)];

        struct Fake {
            start: Instant,
            elapsed: Duration,
            during_down_receipt: Duration,
            after_down_insert: Duration,
            calls: Vec<Call>,
            arm: Result<(), Fault>,
            down_count: u32,
            up_count: u32,
            down: Result<KeyMessage, Fault>,
            up: Result<KeyMessage, Fault>,
            after_down_loss: Option<Fault>,
            loss: Option<Fault>,
            stale_after_arm: bool,
            panic_on_up: bool,
            panic_on_receipt: bool,
        }
        impl Fake {
            fn new() -> Self {
                Self {
                    start: Instant::now(),
                    elapsed: Duration::ZERO,
                    during_down_receipt: Duration::ZERO,
                    after_down_insert: Duration::ZERO,
                    calls: vec![],
                    arm: Ok(()),
                    down_count: 1,
                    up_count: 1,
                    down: Ok(DOWN),
                    up: Ok(UP),
                    after_down_loss: None,
                    loss: None,
                    stale_after_arm: false,
                    panic_on_up: false,
                    panic_on_receipt: false,
                }
            }
            fn run(&mut self) -> Trial {
                let mut t = Trial::default();
                t.run(self, self.start, self.start + Duration::from_secs(1));
                t
            }
        }
        impl Owner for Fake {
            fn now(&self) -> Instant {
                self.start + self.elapsed
            }
            fn arm(&mut self, _: Instant) -> Result<(), Fault> {
                self.calls.push(Call::Arm);
                self.arm?;
                self.calls.extend([Call::SessionService, Call::Preheld]);
                if self.stale_after_arm {
                    self.loss = Some(Fault::ScopeLost);
                }
                Ok(())
            }
            fn id(&self) -> WitnessId {
                WITNESS
            }
            fn fence_effect(
                &mut self,
                id: WitnessId,
                edge: Edge,
                until: Instant,
            ) -> Result<(), Fault> {
                self.calls.push(Call::DirectGuard(edge));
                if let Some(fault) = self.loss {
                    return Err(fault);
                }
                if self.now() >= until {
                    return Err(Fault::Deadline);
                }
                if id != self.id() {
                    return Err(Fault::ScopeLost);
                }
                Ok(())
            }
            fn insert(&mut self, edge: Edge) -> u32 {
                self.calls.push(Call::Insert(edge));
                match edge {
                    Edge::Down => {
                        self.elapsed += self.after_down_insert;
                        self.loss = self.after_down_loss;
                        self.down_count
                    }
                    Edge::Up => {
                        assert!(!self.panic_on_up, "modeled unknown result of the only up");
                        self.up_count
                    }
                }
            }
            fn receive(&mut self, edge: Edge, _: Instant) -> Result<KeyMessage, Fault> {
                self.calls.push(Call::Receive(edge));
                assert!(
                    !self.panic_on_receipt,
                    "modeled post-effect observation unwind"
                );
                match edge {
                    Edge::Down => {
                        self.elapsed += self.during_down_receipt;
                        self.down
                    }
                    Edge::Up => self.up,
                }
            }
        }

        #[test]
        fn owned_key_requires_the_exact_sole_opt_in() {
            let check = |args: &[&str]| opted_in(args.iter().map(OsString::from));
            assert!(check(&["--expect-owned-key-release"]));
            for args in [
                &[][..],
                &["--expect-owned-key-release", ""],
                &["--other", "--expect-owned-key-release"],
                &["--EXPECT-owned-key-release"],
                &[" --expect-owned-key-release"],
                &["--expect-owned-key-release\n"],
                &["--expect-owned-key-release\0"],
                &["--expect-owned-key-release", "--expect-owned-key-release"],
            ] {
                assert!(!check(args), "accepted {args:?}");
            }
        }

        #[test]
        fn owned_key_never_inserts_before_arm_or_after_invalidation() {
            for arm in [
                Fault::Deadline,
                Fault::ScopeLost,
                Fault::PreheldShift,
                Fault::Closed,
            ] {
                let mut f = Fake {
                    arm: Err(arm),
                    ..Fake::new()
                };
                let t = f.run();
                assert_eq!(f.calls, [Call::Arm]);
                assert_eq!(t.report.failure, Some(arm));
                assert!(!t.report.lease_granted);
            }
            let mut f = Fake {
                stale_after_arm: true,
                ..Fake::new()
            };
            let t = f.run();
            assert_eq!(
                f.calls,
                [PREPARED.as_slice(), &[Call::DirectGuard(Edge::Down)]].concat()
            );
            assert!(t.report.session_retired);
            assert_eq!(t.report.failure, Some(Fault::ScopeLost));
            assert_eq!(t.custody, Custody::Clear);
        }

        #[test]
        fn owned_key_effects_precede_both_observations_without_service_or_message_work_between_edges()
         {
            let mut f = Fake::new();
            let mut t = f.run();
            assert_eq!(
                f.calls,
                [PREPARED.as_slice(), &EFFECTS, &OBSERVATIONS].concat()
            );
            assert!(t.report.lease_granted && t.report.down_recorded && t.report.session_retired);
            assert!(t.report.exact_release_debt);
            assert_eq!(t.report.down_inserted, Some(1));
            assert_eq!(t.report.up_inserted, Some(1));
            assert!(t.report.down_received && t.report.up_received);
            assert!(!t.report.emergency_up);
            assert!(t.debt.is_empty());
            assert_ne!(
                t.complete(),
                ExitCode::SUCCESS,
                "teardown must independently succeed"
            );
            t.report.teardown = true;
            assert_eq!(t.complete(), ExitCode::SUCCESS);
        }

        #[test]
        fn owned_key_real_retirement_transfers_debt_before_the_up_boundary() {
            let mut f = Fake::new();
            let mut t = Trial::default();
            let until = f.start + HOLD;
            t.open().unwrap();
            t.down(&mut f, WITNESS, 0, until).unwrap();
            assert_eq!(f.calls, EFFECTS[..2]);
            assert_eq!(t.custody, Custody::Owed);
            assert!(t.report.down_recorded && t.session.is_some() && t.debt.is_empty());
            t.retire().unwrap();
            assert_eq!(f.calls, EFFECTS[..2]);
            assert!(t.session.is_none() && t.report.session_retired && t.report.exact_release_debt);
            assert_eq!(t.debt, [LEFT_SHIFT]);
            t.release(&mut f, WITNESS, until).unwrap();
            assert_eq!(f.calls, EFFECTS);
            assert_eq!(t.custody, Custody::Uncertain);
            assert_eq!(t.debt, [LEFT_SHIFT]);
        }

        #[test]
        fn owned_key_rejected_or_unknown_down_never_invents_an_up() {
            for (count, custody) in [(0, Custody::Clear), (2, Custody::Uncertain)] {
                let mut f = Fake {
                    down_count: count,
                    ..Fake::new()
                };
                let t = f.run();
                assert_eq!(f.calls, [PREPARED.as_slice(), &EFFECTS[..2]].concat());
                assert!(
                    !t.report.down_recorded
                        && !t.report.down_received
                        && !t.report.exact_release_debt
                );
                assert!(t.report.session_retired && t.debt.is_empty());
                assert_eq!(t.report.failure, Some(Fault::InsertCount));
                assert_eq!(t.custody, custody);
            }
        }

        #[test]
        fn owned_key_receipts_require_the_same_owner_marker_key_and_order() {
            for wrong in [
                UP,
                KeyMessage {
                    id: WitnessId {
                        owner: 12,
                        ..WITNESS
                    },
                    ..DOWN
                },
                KeyMessage {
                    id: WitnessId {
                        marker: 20,
                        ..WITNESS
                    },
                    ..DOWN
                },
                KeyMessage { vk: 0x41, ..DOWN },
                KeyMessage {
                    bits: 0x0036_0001,
                    ..DOWN
                },
                KeyMessage {
                    bits: 0x412a_0001,
                    ..DOWN
                },
                KeyMessage {
                    bits: 0x002a_0002,
                    ..DOWN
                },
                KeyMessage {
                    bits: 0x802a_0001,
                    ..DOWN
                },
            ] {
                let mut f = Fake {
                    down: Ok(wrong),
                    ..Fake::new()
                };
                let mut t = f.run();
                assert_eq!(t.report.failure, Some(Fault::WrongReceipt));
                assert!(!t.report.down_received && !t.report.up_received && !t.report.emergency_up);
                assert_eq!(t.custody, Custody::Uncertain);
                assert_eq!(t.debt, [LEFT_SHIFT]);
                t.report.teardown = true;
                assert_ne!(t.complete(), ExitCode::SUCCESS);
            }
            let t = Fake {
                up: Ok(DOWN),
                ..Fake::new()
            }
            .run();
            assert_eq!(t.report.failure, Some(Fault::WrongReceipt));
            assert!(t.report.down_received && !t.report.up_received);
            assert_eq!(t.custody, Custody::Uncertain);
            assert_eq!(t.debt, [LEFT_SHIFT]);
        }

        #[test]
        fn owned_key_receipt_gate_rejects_mismatched_native_device_origin_or_sent_context() {
            for source in [
                Provenance {
                    device: Device::Mouse,
                    ..INJECTED
                },
                Provenance {
                    device: Device::Other,
                    ..INJECTED
                },
                Provenance {
                    origin: Origin::Hardware,
                    ..INJECTED
                },
                Provenance {
                    origin: Origin::Other,
                    ..INJECTED
                },
                Provenance {
                    sent: true,
                    ..INJECTED
                },
            ] {
                let mut f = Fake {
                    up: Ok(KeyMessage { source, ..UP }),
                    ..Fake::new()
                };
                let mut t = f.run();
                assert_eq!(t.report.failure, Some(Fault::WrongReceipt));
                assert_eq!(t.report.up_inserted, Some(1));
                assert!(t.report.down_received && !t.report.up_received);
                assert_eq!(t.custody, Custody::Uncertain);
                assert_eq!(t.debt, [LEFT_SHIFT]);
                t.report.teardown = true;
                assert_ne!(t.complete(), ExitCode::SUCCESS);
            }
        }

        #[test]
        fn owned_key_dispatch_admission_is_exact_first_entry_one_shot_and_purpose_bound() {
            for (m, source, purpose, other) in [
                (
                    SHIFT_DOWN,
                    INJECTED,
                    DispatchPurpose::ShiftReceipt,
                    DispatchPurpose::ConfirmF8,
                ),
                (
                    PRESS,
                    HARDWARE_KEY,
                    DispatchPurpose::ConfirmF8,
                    DispatchPurpose::ShiftReceipt,
                ),
            ] {
                let open = || DispatchRoute::Open {
                    ticket: 1,
                    queued: m,
                    purpose,
                };
                assert!(!DispatchRoute::Rejected.proves(1, purpose));
                for received in [
                    MessageFields { owner: 12, ..m },
                    MessageFields {
                        message: 0x0101,
                        ..m
                    },
                    MessageFields { wparam: 1, ..m },
                    MessageFields { lparam: 2, ..m },
                ] {
                    let mut route = open();
                    assert!(route.claim(received, source).is_none());
                    assert!(route.claim(m, source).is_none()); // first entry cannot be substituted
                    assert!(!route.proves(1, purpose));
                }
                let mut route = open();
                assert!(route.claim(m, source) == Some(purpose));
                assert!(route.proves(1, purpose));
                assert!(!route.proves(2, purpose));
                assert!(!route.proves(1, other));
                assert!(route.claim(m, source).is_none());
                assert!(!route.proves(1, purpose)); // nested/repeated entry spoils the slot
            }
        }

        #[test]
        fn owned_key_missing_or_late_receipt_keeps_uncertainty_without_replaying() {
            for (down, up, late, fault, last) in [
                (
                    Err(Fault::ReceiptMissing),
                    Ok(UP),
                    Duration::ZERO,
                    Fault::ReceiptMissing,
                    Edge::Down,
                ),
                (
                    Ok(DOWN),
                    Err(Fault::ReceiptMissing),
                    Duration::ZERO,
                    Fault::ReceiptMissing,
                    Edge::Up,
                ),
                (
                    Ok(DOWN),
                    Ok(UP),
                    RECEIPT_BUDGET,
                    Fault::Deadline,
                    Edge::Down,
                ),
            ] {
                let mut f = Fake {
                    down,
                    up,
                    during_down_receipt: late,
                    ..Fake::new()
                };
                let mut t = f.run();
                assert_eq!(t.report.failure, Some(fault));
                assert_eq!(t.report.up_inserted, Some(1));
                assert_eq!(
                    f.calls,
                    [
                        PREPARED.as_slice(),
                        &EFFECTS,
                        &OBSERVATIONS[..if last == Edge::Down { 1 } else { 2 }]
                    ]
                    .concat()
                );
                assert!(!t.report.up_received && !t.report.emergency_up);
                assert_eq!(t.custody, Custody::Uncertain);
                assert_eq!(t.debt, [LEFT_SHIFT]);
                let count = f.calls.len();
                let until = f.start + HOLD;
                t.finish(&mut f, Some(WITNESS), until);
                assert_eq!(f.calls.len(), count);
                t.report.teardown = true;
                assert_ne!(t.complete(), ExitCode::SUCCESS);
            }
        }

        #[test]
        fn owned_key_refused_failed_or_unknown_cleanup_does_not_observe_or_retry() {
            for (loss, count, elapsed, panic, fault, custody, inserted) in [
                (
                    Some(Fault::ScopeLost),
                    1,
                    Duration::ZERO,
                    false,
                    Fault::ScopeLost,
                    Custody::Owed,
                    None,
                ),
                (
                    Some(Fault::Closed),
                    1,
                    Duration::ZERO,
                    false,
                    Fault::Closed,
                    Custody::Owed,
                    None,
                ),
                (None, 1, HOLD, false, Fault::Deadline, Custody::Owed, None),
                (
                    None,
                    0,
                    Duration::ZERO,
                    false,
                    Fault::InsertCount,
                    Custody::Owed,
                    Some(0),
                ),
                (
                    None,
                    2,
                    Duration::ZERO,
                    false,
                    Fault::InsertCount,
                    Custody::Uncertain,
                    Some(2),
                ),
                (
                    None,
                    1,
                    Duration::ZERO,
                    true,
                    Fault::Panicked,
                    Custody::Uncertain,
                    None,
                ),
            ] {
                let mut f = Fake {
                    after_down_loss: loss,
                    up_count: count,
                    after_down_insert: elapsed,
                    panic_on_up: panic,
                    ..Fake::new()
                };
                let mut t = f.run();
                assert_eq!(t.report.cleanup_failure, Some(fault));
                assert_eq!(t.report.up_inserted, inserted);
                assert_eq!(t.custody, custody);
                assert_eq!(t.debt, [LEFT_SHIFT]);
                assert_eq!(
                    f.calls,
                    [
                        PREPARED.as_slice(),
                        &EFFECTS[..if loss.is_some() || !elapsed.is_zero() {
                            3
                        } else {
                            4
                        }]
                    ]
                    .concat()
                );
                let prior_count = f.calls.len();
                f.loss = None;
                let until = f.start + HOLD + HOLD;
                t.finish(&mut f, Some(WITNESS), until);
                assert_eq!(f.calls.len(), prior_count);
                t.report.teardown = true;
                assert_ne!(t.complete(), ExitCode::SUCCESS);
            }
        }

        #[test]
        fn owned_key_ledger_error_or_unwind_keeps_known_down_for_only_one_emergency_up() {
            for failure in [None, Some(Fault::Panicked)] {
                let mut f = Fake::new();
                let mut t = Trial {
                    custody: Custody::Owed,
                    ..Trial::default()
                };
                t.open().unwrap(); // Real but empty ledger; model failure after known insertion before permit record.
                t.report.down_inserted = Some(1);
                t.report.failure = failure;
                let until = f.start + HOLD;
                t.finish(&mut f, Some(WITNESS), until);
                assert!(t.report.session_retired && !t.report.exact_release_debt);
                assert_eq!(t.report.failure, failure.or(Some(Fault::Ledger)));
                assert_eq!(f.calls, EFFECTS[2..]);
                assert!(t.report.emergency_up && !t.report.up_received);
                assert_eq!(t.custody, Custody::Uncertain);
                t.observe(&mut f, WITNESS, until).unwrap();
                assert!(t.report.down_received && t.report.up_received);
                let prior_count = f.calls.len();
                t.finish(&mut f, Some(WITNESS), until);
                assert_eq!(f.calls.len(), prior_count);
                t.report.teardown = true;
                assert_ne!(t.complete(), ExitCode::SUCCESS);
            }
        }

        #[test]
        fn owned_key_exclusive_cutoff_and_post_effect_unwind_fail_closed() {
            let mut f = Fake::new();
            let mut t = Trial::default();
            let start = f.start;
            t.run(&mut f, start, start + HOLD);
            assert_eq!(f.calls, PREPARED);
            assert_eq!(t.report.failure, Some(Fault::Deadline));

            let mut f = Fake {
                panic_on_receipt: true,
                ..Fake::new()
            };
            let t = f.run();
            assert_eq!(t.report.failure, Some(Fault::Panicked));
            assert_eq!(
                f.calls,
                [PREPARED.as_slice(), &EFFECTS, &OBSERVATIONS[..1]].concat()
            );
            assert!(!t.report.emergency_up);
            assert_eq!(t.custody, Custody::Uncertain);
            assert_eq!(t.debt, [LEFT_SHIFT]);
        }

        #[test]
        fn owned_key_final_record_checks_write_and_flush() {
            #[derive(Default)]
            struct Sink {
                bytes: Vec<u8>,
                write_fails: bool,
                flush_fails: bool,
                flushed: bool,
            }
            impl io::Write for Sink {
                fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                    if self.write_fails {
                        return Err(io::Error::other("write failed"));
                    }
                    self.bytes.extend_from_slice(bytes);
                    Ok(bytes.len())
                }
                fn flush(&mut self) -> io::Result<()> {
                    self.flushed = true;
                    if self.flush_fails {
                        Err(io::Error::other("flush failed"))
                    } else {
                        Ok(())
                    }
                }
            }
            let mut ok = Sink::default();
            let mut t = Fake::new().run();
            t.report.teardown = true;
            assert!(write_report(&mut ok, &t).is_ok() && ok.flushed);
            assert_eq!(ok.bytes.iter().filter(|&&b| b == b'\n').count(), 1);
            let json: serde_json::Value = serde_json::from_slice(&ok.bytes).unwrap();
            assert_eq!(json["f8_armed"], true);
            assert!(json.get("click_armed").is_none());
            assert_eq!(json["session_retired"], true);
            assert_eq!(json["exact_release_debt"], true);
            assert_eq!(json["down_inserted"], 1);
            assert_eq!(json["up_received"], true);
            assert_eq!(json["no_owed_key"], true);
            for mut sink in [
                Sink {
                    write_fails: true,
                    ..Sink::default()
                },
                Sink {
                    flush_fails: true,
                    ..Sink::default()
                },
            ] {
                assert!(write_report(&mut sink, &t).is_err());
            }
        }
    }
}

#[cfg(all(not(test), windows, target_arch = "aarch64"))]
#[path = "../src/host_lifecycle/windows_desktop.rs"]
mod windows_desktop;

#[cfg(all(not(test), windows, target_arch = "aarch64"))]
fn main() -> ExitCode {
    witness::native_main()
}
