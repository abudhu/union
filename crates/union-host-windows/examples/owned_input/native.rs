//! One private, fixed-position, blank recipient. SendInput cannot reserve an
//! HWND: run only on an otherwise idle disposable guest. Abort rather than
//! change focus, bypass a desktop restriction, or retry an ambiguous effect.
use super::{
    trial::{self, Fault, LEFT, LETTER, RIGHT, SHIFT, Target},
    windows_desktop,
};
use std::{
    cell::Cell,
    panic::catch_unwind,
    process::ExitCode,
    thread,
    time::{Duration, Instant},
};
use union_core::{
    geometry::{PixelBounds, normalize_host_pointer},
    lease::{HeldInput, LEASE_TIMEOUT_MS},
    session::InputEvent,
};
use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{COLOR_WINDOW, ClientToScreen, GetSysColorBrush},
        System::{
            LibraryLoader::GetModuleHandleW,
            Performance::QueryPerformanceCounter,
            RemoteDesktop::{
                NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification,
                WTSUnRegisterSessionNotification,
            },
            Threading::{GetCurrentProcessId, GetCurrentThreadId},
        },
        UI::{
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
            Input::{
                GetCurrentInputMessageSource, IMDT_KEYBOARD, IMDT_MOUSE, IMO_HARDWARE,
                IMO_INJECTED, INPUT_MESSAGE_SOURCE, KeyboardAndMouse::*,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

const CLASS: PCWSTR = w!("Union.OwnedInput");
const TITLE: PCWSTR = w!("Union - isolated input check - tap F8 once, then hands off");
const ARM: Duration = Duration::from_secs(50);
const RECEIPT: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, PartialEq)]
struct Fields(HWND, u32, WPARAM, LPARAM);

// Only the exact dequeued input may claim the delivery ticket. No window
// pointer or Rust borrow is stored in Win32 or held across default dispatch.
thread_local! {
    static STOP: Cell<Option<Fault>> = const { Cell::new(None) };
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static OWNER: Cell<Option<HWND>> = const { Cell::new(None) };
    static TICKET: Cell<Option<Fields>> = const { Cell::new(None) };
    static PROOF: Cell<Option<(INPUT_MESSAGE_SOURCE, usize)>> = const { Cell::new(None) };
}

fn veto(reason: Fault) {
    STOP.set(STOP.get().or(Some(reason)));
}
fn check() -> Result<(), Fault> {
    STOP.get().map_or(Ok(()), Err)
}
fn input_message(id: u32) -> bool {
    matches!(id, WM_KEYFIRST..=WM_KEYLAST | WM_MOUSEFIRST..=WM_MOUSELAST | WM_NCMOUSEMOVE..=WM_NCXBUTTONDBLCLK)
}

unsafe extern "system" fn procedure(hwnd: HWND, id: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let result = catch_unwind(|| {
        if OWNER.get() == Some(hwnd) {
            match id {
                WM_CLOSE => {
                    veto(Fault::Ownership);
                    return LRESULT(0);
                }
                WM_NCDESTROY => {
                    OWNER.set(None);
                    veto(Fault::Ownership);
                }
                WM_WTSSESSION_CHANGE | WM_POWERBROADCAST | WM_DISPLAYCHANGE | WM_DPICHANGED
                | WM_INPUTLANGCHANGE => veto(Fault::Desktop),
                WM_KILLFOCUS | WM_CANCELMODE | WM_MOVE | WM_SIZE | WM_ENTERSIZEMOVE
                | WM_CAPTURECHANGED
                    if ARMED.get() =>
                {
                    veto(Fault::Ownership)
                }
                WM_ACTIVATEAPP if ARMED.get() && wp.0 == 0 => veto(Fault::Ownership),
                WM_ACTIVATE if ARMED.get() && wp.0 as u16 == WA_INACTIVE as u16 => {
                    veto(Fault::Ownership)
                }
                _ if input_message(id) => {
                    if TICKET.take() == Some(Fields(hwnd, id, wp, lp)) {
                        let mut source = INPUT_MESSAGE_SOURCE::default();
                        // SAFETY: queried only for the exact dispatch on this thread.
                        unsafe {
                            if InSendMessageEx(None) == ISMEX_NOSEND
                                && GetCurrentInputMessageSource(&mut source).is_ok()
                            {
                                PROOF.set(Some((source, GetMessageExtraInfo().0 as usize)));
                            }
                        }
                        return LRESULT(0);
                    }
                    if ARMED.get() {
                        veto(Fault::Takeover);
                        return LRESULT(0);
                    }
                }
                _ => (),
            }
        }
        // SAFETY: untouched arguments of this callback, no live TLS borrow.
        unsafe { DefWindowProcW(hwnd, id, wp, lp) }
    });
    match result {
        Ok(value) => value,
        Err(payload) => {
            std::mem::forget(payload);
            let _ = STOP.try_with(|s| s.set(Some(Fault::Ownership)));
            LRESULT(0)
        }
    }
}

fn dispatch(msg: &MSG) -> Result<(INPUT_MESSAGE_SOURCE, usize), Fault> {
    PROOF.set(None);
    TICKET.set(Some(Fields(msg.hwnd, msg.message, msg.wParam, msg.lParam)));
    // SAFETY: caller removed this exact message from this thread's queue.
    unsafe { DispatchMessageW(msg) };
    TICKET.set(None);
    check()?;
    PROOF.take().ok_or(Fault::Receipt)
}

fn pump(until: Instant) -> Result<MSG, Fault> {
    loop {
        check()?;
        if Instant::now() >= until {
            return Err(Fault::Deadline);
        }
        let mut msg = MSG::default();
        // SAFETY: owned initialized MSG; inspect all queues, including lifecycle.
        if !unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            thread::sleep(Duration::from_millis(1));
            continue;
        }
        check()?;
        if msg.message == WM_QUIT {
            return Err(Fault::Ownership);
        }
        if input_message(msg.message) {
            return Ok(msg);
        }
        // We own no timers. Windows can enqueue callback timers even before
        // F8; discard them without invoking a TIMERPROC or inferring input.
        if msg.message == WM_TIMER {
            continue;
        }
        // SAFETY: ordinary non-input, non-timer work for this thread.
        unsafe { DispatchMessageW(&msg) };
    }
}

fn owns(hwnd: HWND) -> bool {
    let mut pid = 0;
    // SAFETY: thread-local window identity, read-only APIs and valid pid output.
    unsafe {
        OWNER.get() == Some(hwnd)
            && GetWindowThreadProcessId(hwnd, Some(&mut pid)) == GetCurrentThreadId()
            && pid == GetCurrentProcessId()
            && IsWindowVisible(hwnd).as_bool()
            && IsWindowEnabled(hwnd).as_bool()
            && GetActiveWindow() == hwnd
            && GetFocus() == hwnd
            && GetForegroundWindow() == hwnd
            && GetCapture().is_invalid()
            && check().is_ok()
    }
}

fn verify(hwnd: HWND) -> Result<(), Fault> {
    if !windows_desktop::with_current_owner(|| owns(hwnd), windows_desktop::native::interactive) {
        return Err(Fault::Desktop);
    }
    check()
}

fn arm(hwnd: HWND) -> Result<(), Fault> {
    let until = Instant::now() + ARM;
    let mut pressed = false;
    loop {
        let msg = pump(until)?;
        if msg.hwnd == hwnd
            && msg.wParam.0 == usize::from(VK_F8.0)
            && matches!(msg.message, WM_KEYDOWN | WM_KEYUP)
        {
            ARMED.set(true);
            verify(hwnd)?;
            let (source, _) = dispatch(&msg)?;
            let down = msg.message == WM_KEYDOWN;
            if source.deviceType != IMDT_KEYBOARD
                || source.originId != IMO_HARDWARE
                || pressed == down
                || (msg.lParam.0 as u32 & 0xe000_ffff) != if down { 1 } else { 0xc000_0001 }
            {
                return Err(Fault::Takeover);
            }
            if !down {
                verify(hwnd)?;
                return if Instant::now() < until {
                    Ok(())
                } else {
                    Err(Fault::Deadline)
                };
            }
            pressed = true;
        } else if pressed {
            return Err(Fault::Takeover);
        } else {
            // SAFETY: pre-arm ordinary selection and keyboard dispatch only.
            unsafe { DispatchMessageW(&msg) };
        }
    }
}

struct Recipient {
    hwnd: HWND,
    start: Instant,
    cleanup_until: Option<Instant>,
    marker: usize,
    cursor: Option<POINT>,
    drag: bool,
    translated: bool,
    stage: &'static str,
}

fn screen(hwnd: HWND, mut point: POINT) -> Result<POINT, Fault> {
    let mut rect = RECT::default();
    // SAFETY: valid local outputs. All coordinates are physical pixels on
    // this per-monitor-aware thread. Refuse edges and any covering window.
    unsafe {
        if GetClientRect(hwnd, &mut rect).is_err()
            || point.x < 16
            || point.y < 16
            || point.x + 16 >= rect.right
            || point.y + 16 >= rect.bottom
            || !ClientToScreen(hwnd, &mut point).as_bool()
            || WindowFromPoint(point) != hwnd
        {
            return Err(Fault::Ownership);
        }
    }
    Ok(point)
}

fn position(lp: LPARAM) -> POINT {
    POINT {
        x: i32::from(lp.0 as i16),
        y: i32::from((lp.0 >> 16) as i16),
    }
}

fn supported_layout() -> bool {
    let mut keys = [0_u8; 256];
    keys[usize::from(VK_SHIFT.0)] = 0x80;
    keys[usize::from(VK_LSHIFT.0)] = 0x80;
    let mut text = [0_u16; 8];
    // ToUnicode bit 2 (Windows 10 1607+) leaves keyboard state unchanged.
    // SAFETY: exact 256-byte snapshot, bounded output and fixed physical A.
    unsafe {
        MapVirtualKeyW(0x1e, MAPVK_VSC_TO_VK_EX) == u32::from(VK_A.0)
            && MapVirtualKeyW(0x2a, MAPVK_VSC_TO_VK_EX) == u32::from(VK_LSHIFT.0)
            && ToUnicode(u32::from(VK_A.0), 0x1e, Some(&keys), &mut text, 4) == 1
            && text[0] == u16::from(b'A')
    }
}

fn pending_input() -> bool {
    // GetQueueStatus is only a hint: Windows can handle the work internally
    // without producing a message. Probe for actual input without removing it.
    // The generated PM_QS_INPUT omits the Windows 8+ pointer and touch flags.
    let input = PM_QS_INPUT | PEEK_MESSAGE_REMOVE_TYPE((QS_POINTER | QS_TOUCH) << 16);
    let mut msg = MSG::default();
    // SAFETY: thread-local queue, valid output. Caller rechecks ownership
    // after PeekMessageW, which may dispatch synchronous notifications.
    unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE | input).as_bool() }
}

fn overlap(held: &[HeldInput]) -> bool {
    // SAFETY: read only the high bits for the keys/buttons used here and
    // competing modifiers. Zero is not a substitute for the desktop fence.
    let down = |vk: VIRTUAL_KEY| unsafe { GetAsyncKeyState(i32::from(vk.0)) < 0 };
    [
        VK_RSHIFT,
        VK_CONTROL,
        VK_MENU,
        VK_LWIN,
        VK_RWIN,
        VK_MBUTTON,
        VK_XBUTTON1,
        VK_XBUTTON2,
        VK_F8,
    ]
    .into_iter()
    .any(down)
        || [
            (VK_LBUTTON, LEFT),
            (VK_RBUTTON, RIGHT),
            (VK_LSHIFT, SHIFT),
            (VK_A, LETTER),
        ]
        .into_iter()
        .any(|(vk, key)| down(vk) != held.contains(&key))
}

impl Recipient {
    fn pointer(&self, client: POINT) -> Result<INPUT, Fault> {
        let p = screen(self.hwnd, client)?;
        // SAFETY: process-local reads of current virtual desktop dimensions.
        let bounds = unsafe {
            let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
            PixelBounds {
                left,
                top,
                right: left
                    .checked_add(GetSystemMetrics(SM_CXVIRTUALSCREEN))
                    .ok_or(Fault::Desktop)?,
                bottom: top
                    .checked_add(GetSystemMetrics(SM_CYVIRTUALSCREEN))
                    .ok_or(Fault::Desktop)?,
            }
        };
        let n = normalize_host_pointer(bounds, bounds, (p.x, p.y)).ok_or(Fault::Desktop)?;
        Ok(self.mouse(
            MOUSEEVENTF_ABSOLUTE
                | MOUSEEVENTF_VIRTUALDESK
                | MOUSEEVENTF_MOVE
                | MOUSEEVENTF_MOVE_NOCOALESCE,
            i32::from(n.x),
            i32::from(n.y),
            0,
        ))
    }

    fn mouse(&self, flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: u32) -> INPUT {
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: self.marker,
                },
            },
        }
    }

    fn record(&self, event: InputEvent) -> Result<INPUT, Fault> {
        use InputEvent::*;
        Ok(match event {
            Pointer { x, y } => return self.pointer(POINT { x, y }),
            Down(LEFT) => self.mouse(MOUSEEVENTF_LEFTDOWN, 0, 0, 0),
            Up(LEFT) => self.mouse(MOUSEEVENTF_LEFTUP, 0, 0, 0),
            Down(RIGHT) => self.mouse(MOUSEEVENTF_RIGHTDOWN, 0, 0, 0),
            Up(RIGHT) => self.mouse(MOUSEEVENTF_RIGHTUP, 0, 0, 0),
            Wheel { dx: 0, dy: -120 } => self.mouse(MOUSEEVENTF_WHEEL, 0, 0, (-120_i32) as u32),
            Down(key @ (SHIFT | LETTER)) | Up(key @ (SHIFT | LETTER)) => {
                let HeldInput::Key(code) = key else {
                    return Err(Fault::Authority);
                };
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wScan: code.scan,
                            dwFlags: if matches!(event, Up(_)) {
                                KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP
                            } else {
                                KEYEVENTF_SCANCODE
                            },
                            dwExtraInfo: self.marker,
                            ..Default::default()
                        },
                    },
                }
            }
            _ => return Err(Fault::Authority),
        })
    }

    fn receipt(&mut self, event: InputEvent, until: Instant) -> Result<(), Fault> {
        use InputEvent::*;
        let msg = pump(until)?;
        if msg.hwnd != self.hwnd || !owns(self.hwnd) {
            veto(Fault::Ownership);
            return Err(Fault::Ownership);
        }
        self.stage = "message";
        // Check the source before interpreting any competing record as a
        // position or key mismatch. A removed local input vetoes cleanup too.
        let keyboard = matches!(event, Down(HeldInput::Key(_)) | Up(HeldInput::Key(_)));
        let (source, marker) = dispatch(&msg).map_err(|_| Fault::Takeover)?;
        self.stage = "source";
        if source.deviceType != if keyboard { IMDT_KEYBOARD } else { IMDT_MOUSE }
            || source.originId != IMO_INJECTED
            || marker != self.marker
        {
            return Err(Fault::Takeover);
        }
        self.stage = "shape";
        let point = position(msg.lParam);
        let id = match event {
            Pointer { x, y } => {
                if point != (POINT { x, y }) || (msg.wParam.0 & 1 != 0) != self.drag {
                    return Err(Fault::Receipt);
                }
                self.cursor = Some(point);
                WM_MOUSEMOVE
            }
            Down(LEFT | RIGHT) | Up(LEFT | RIGHT) => {
                if self.cursor != Some(point) {
                    return Err(Fault::Receipt);
                }
                match event {
                    Down(LEFT) => {
                        self.drag = true;
                        WM_LBUTTONDOWN
                    }
                    Up(LEFT) => {
                        self.drag = false;
                        WM_LBUTTONUP
                    }
                    Down(RIGHT) => WM_RBUTTONDOWN,
                    _ => WM_RBUTTONUP,
                }
            }
            Wheel { dy, .. } => {
                if i32::from((msg.wParam.0 >> 16) as i16) != dy
                    || point != screen(self.hwnd, self.cursor.ok_or(Fault::Receipt)?)?
                {
                    return Err(Fault::Receipt);
                }
                WM_MOUSEWHEEL
            }
            Down(HeldInput::Key(key)) | Up(HeldInput::Key(key)) => {
                let up = matches!(event, Up(_));
                let vk = if HeldInput::Key(key) == SHIFT {
                    VK_SHIFT
                } else {
                    VK_A
                };
                let bits = (u32::from(key.scan) << 16) | 1 | if up { 0xc000_0000 } else { 0 };
                if msg.wParam.0 != usize::from(vk.0) || msg.lParam.0 as u32 & 0xe1ff_ffff != bits {
                    return Err(Fault::Receipt);
                }
                if up { WM_KEYUP } else { WM_KEYDOWN }
            }
            _ => return Err(Fault::Authority),
        };
        if msg.message != id {
            veto(Fault::Takeover);
            return Err(Fault::Takeover);
        }
        if event == Down(LETTER) {
            self.stage = "translation";
            // SAFETY: translate only this positively matched private key down;
            // require a separate character delivery, not just a key insertion.
            if !unsafe { TranslateMessage(&msg) }.as_bool() {
                return Err(Fault::Receipt);
            }
            let ch = pump(until)?;
            if ch.hwnd != self.hwnd
                || ch.message != WM_CHAR
                || ch.wParam.0 != usize::from(b'A')
                || !owns(self.hwnd)
            {
                return Err(Fault::Takeover);
            }
            dispatch(&ch).map_err(|_| Fault::Takeover)?;
            self.translated = true;
        }
        if Instant::now() >= until {
            return Err(Fault::Deadline);
        }
        verify(self.hwnd)
    }
}

impl Target for Recipient {
    fn retire(&mut self) {
        // Separate one-shot budget only for matched debt, never a renewal.
        self.cleanup_until = Some(Instant::now() + 2 * RECEIPT);
    }
    fn elapsed_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }
    fn insert(&mut self, event: InputEvent, held: &[HeldInput]) -> Result<u32, Fault> {
        self.stage = "guard";
        if self.cleanup_until.is_some()
            && !matches!(event, InputEvent::Up(key) if held.contains(&key))
        {
            return Err(Fault::Cleanup);
        }
        verify(self.hwnd)?;
        let record = self.record(event)?;
        if matches!(event, InputEvent::Down(SHIFT | LETTER)) && !supported_layout() {
            return Err(Fault::Desktop);
        }
        self.stage = "key_state";
        // SAFETY: local read-only state; reject swapped buttons, a conflicting
        // held key, pending input, or a cursor that left the exact recipient.
        unsafe {
            if MapVirtualKeyW(0x1e, MAPVK_VSC_TO_VK_EX) != u32::from(VK_A.0)
                || MapVirtualKeyW(0x2a, MAPVK_VSC_TO_VK_EX) != u32::from(VK_LSHIFT.0)
                || GetSystemMetrics(SM_SWAPBUTTON) != 0
                || GetKeyState(i32::from(VK_CAPITAL.0)) & 1 != 0
                || overlap(held)
            {
                return Err(Fault::Takeover);
            }
            if let Some(client) = self.cursor {
                self.stage = "cursor";
                let mut actual = POINT::default();
                if GetCursorPos(&mut actual).is_err() || actual != screen(self.hwnd, client)? {
                    return Err(Fault::Takeover);
                }
            }
        }
        self.stage = "pending_input";
        if pending_input() {
            return Err(Fault::Takeover);
        }
        self.stage = "owner";
        if !windows_desktop::with_current_owner(
            || owns(self.hwnd),
            || {
                windows_desktop::native::ordinary_desktop()
                    .is_some_and(windows_desktop::native::receives_input)
            },
        ) {
            return Err(Fault::Ownership);
        }
        if self.cleanup_until.map_or_else(
            || self.elapsed_ms() >= LEASE_TIMEOUT_MS,
            |limit| Instant::now() >= limit,
        ) {
            return Err(Fault::Deadline);
        }
        self.stage = "insert";
        // SAFETY: one initialized record, exact ABI size, no wait or dispatch
        // after the last recipient check. A positive count is not a receipt.
        Ok(unsafe { SendInput(&[record], size_of::<INPUT>() as i32) })
    }
    fn witness(&mut self, event: InputEvent) -> Result<(), Fault> {
        self.stage = "receive";
        self.receipt(
            event,
            (Instant::now() + RECEIPT).min(
                self.cleanup_until
                    .unwrap_or(self.start + Duration::from_millis(LEASE_TIMEOUT_MS)),
            ),
        )
    }
}

fn owned(instance: HINSTANCE) -> Result<bool, Fault> {
    // SAFETY: private registered class, no pointer transferred to the callback.
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            CLASS,
            TITLE,
            WS_CAPTION | WS_SYSMENU,
            150,
            150,
            680,
            410,
            None,
            None,
            Some(instance),
            None,
        )
    }
    .map_err(|_| Fault::Ownership)?;
    OWNER.set(Some(hwnd));
    // SAFETY: this thread owns hwnd until the paired unregister and destroy.
    let registered =
        unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) }.is_ok();
    let work = (|| {
        if !registered {
            return Err(Fault::Desktop);
        }
        let mut counter = 0;
        // SAFETY: valid out parameter and live private window. Never force focus.
        unsafe {
            QueryPerformanceCounter(&mut counter).map_err(|_| Fault::Ownership)?;
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        }
        arm(hwnd)?;
        if !supported_layout() {
            return Err(Fault::Desktop);
        }
        let mut recipient = Recipient {
            hwnd,
            start: Instant::now(),
            cleanup_until: None,
            marker: ((counter as usize) & 0x3fff_ffff) | 1,
            cursor: None,
            drag: false,
            translated: false,
            stage: "start",
        };
        let report = trial::exercise(&mut recipient);
        let quiet = !pending_input();
        let ok = report.passed()
            && recipient.translated
            && quiet
            && !overlap(&[])
            && verify(hwnd).is_ok();
        Ok((ok, report, recipient.stage, recipient.translated))
    })();
    ARMED.set(false);
    // SAFETY: synchronous independent teardown in the same thread; never use
    // a stale HWND if the callback already reported its final destruction.
    let clean = unsafe {
        let unregistered = OWNER.get() == Some(hwnd)
            && registered
            && WTSUnRegisterSessionNotification(hwnd).is_ok();
        let destroyed =
            OWNER.get() == Some(hwnd) && DestroyWindow(hwnd).is_ok() && OWNER.get().is_none();
        unregistered && destroyed
    };
    let (ok, report, stage, translated) = work?;
    println!(
        "{}",
        serde_json::json!({"mode":"owned_input","trial":report,"stage":stage,"typed_A":translated,"window_cleanup":clean})
    );
    Ok(ok && clean)
}

fn setup() -> Result<bool, Fault> {
    // SAFETY: set only this standalone thread's pixel context before any HWND.
    // It terminates immediately after teardown. All class resources are borrowed.
    let instance = unsafe {
        if SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_invalid() {
            return Err(Fault::Desktop);
        }
        let module = GetModuleHandleW(PCWSTR::null()).map_err(|_| Fault::Ownership)?;
        let instance = HINSTANCE(module.0);
        let class = WNDCLASSW {
            hInstance: instance,
            lpszClassName: CLASS,
            lpfnWndProc: Some(procedure),
            hCursor: LoadCursorW(None, IDC_ARROW).map_err(|_| Fault::Ownership)?,
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return Err(Fault::Ownership);
        }
        instance
    };
    let work = owned(instance);
    // SAFETY: closes only the class registered above, even on create failure.
    unsafe { UnregisterClassW(CLASS, Some(instance)) }.map_err(|_| Fault::Cleanup)?;
    work
}

pub fn run() -> ExitCode {
    match setup() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("owned input stopped: {error:?}");
            ExitCode::FAILURE
        }
    }
}
