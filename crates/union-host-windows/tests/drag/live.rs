//! Operator-only local Explorer feasibility gates. Not linked into Union.
use std::{
    cell::{Cell, RefCell},
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::{
    drag,
    gesture::{self, CancelReason, Continue, Edge, Press},
};
use windows::Win32::{
    Foundation::*,
    Graphics::Gdi::{COLOR_WINDOW, HBRUSH},
    Storage::FileSystem::GetDriveTypeW,
    System::{
        LibraryLoader::GetModuleHandleW,
        Ole::*,
        SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS},
        WindowsProgramming::DRIVE_FIXED,
    },
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE, VK_LBUTTON,
        },
        WindowsAndMessaging::*,
    },
};
use windows_core::{BOOL, HRESULT, PCWSTR, implement, w};

const FILE: &str = "Union-Drag-File.txt";
const FOLDER: &str = "Union-Drag-Folder";
const NESTED: &str = "inside.txt";
const FILE_BYTES: &[u8] = b"Union local drag gate: file\n";
const FOLDER_BYTES: &[u8] = b"Union local drag gate: directory\n";
const BUDGET: Duration = Duration::from_secs(120);
const CLASS: PCWSTR = w!("UnionIsolatedDragGate");
const CLIENT_MOUSE_LEAVE: u32 = 0x02A3; // winuser.h WM_MOUSELEAVE

struct Fixture {
    source: PathBuf,
    destination: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let resolved = std::env::temp_dir().canonicalize().expect("existing TEMP");
        let text = resolved.to_str().expect("Unicode local TEMP");
        let text = text.strip_prefix(r"\\?\").unwrap_or(text);
        let parent = Path::new(text);
        let prefix: Vec<_> = text.encode_utf16().take(3).chain([0]).collect();
        assert!(
            text.as_bytes().get(1..3) == Some(b":\\"),
            "use a local drive-letter TEMP"
        );
        // SAFETY: NUL-terminated drive root, no shell or file contents sampled.
        assert_eq!(
            unsafe { GetDriveTypeW(PCWSTR(prefix.as_ptr())) },
            DRIVE_FIXED
        );
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = parent.join(format!("UnionDragGate-{}-{now}", std::process::id()));
        fs::create_dir(&root).expect("new disposable directory");
        let source = root.join("Source");
        let destination = root.join("Destination");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&destination).unwrap();
        fs::create_dir(source.join(FOLDER)).unwrap();
        fs::write(source.join(FILE), FILE_BYTES).unwrap();
        fs::write(source.join(FOLDER).join(NESTED), FOLDER_BYTES).unwrap();
        println!(
            "DISPOSABLE_SOURCE={}\nDISPOSABLE_DESTINATION={}",
            source.display(),
            destination.display()
        );
        Self {
            source,
            destination,
        }
    }

    fn paths(&self) -> [PathBuf; 2] {
        [self.source.join(FILE), self.source.join(FOLDER)]
    }
}

fn matches_files(root: &Path) -> bool {
    fs::read(root.join(FILE)).is_ok_and(|bytes| bytes == FILE_BYTES)
        && fs::read(root.join(FOLDER).join(NESTED)).is_ok_and(|bytes| bytes == FOLDER_BYTES)
}

struct ProbeWindow {
    handle: HWND,
    module: HINSTANCE,
}
impl ProbeWindow {
    fn show(portal: bool) -> Self {
        // SAFETY: static class, procedure, strings and per-thread window. The
        // portal never activates or dispatches keyboard input to another app.
        unsafe {
            let module = HINSTANCE(GetModuleHandleW(None).unwrap().0);
            let class = WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: module,
                lpszClassName: CLASS,
                hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as isize as _),
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&class), 0);
            let (style, title) = if portal {
                (
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                    w!("Union Portal — drag the two Explorer items here, then Escape"),
                )
            } else {
                (
                    WINDOW_EX_STYLE::default(),
                    w!("Union Source — press and drag from this window into Destination"),
                )
            };
            let handle = CreateWindowExW(
                style,
                CLASS,
                title,
                WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                560,
                145,
                None,
                None,
                Some(module),
                None,
            )
            .unwrap();
            let _ = ShowWindow(
                handle,
                if portal {
                    SW_SHOWNOACTIVATE
                } else {
                    SW_SHOWNORMAL
                },
            );
            Self { handle, module }
        }
    }

    fn closing(&self) -> bool {
        closing(self.handle)
    }
}

fn closing(window: HWND) -> bool {
    // SAFETY: this STA owns the window and its close flag.
    unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) != 0 }
}

unsafe extern "system" fn procedure(window: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: Win32 passes the live HWND and message values. Delay destruction
    // until OLE revocation, including during a reentrant modal dispatch.
    unsafe {
        if message == WM_CLOSE || (message == WM_KEYDOWN && wp.0 == VK_ESCAPE.0 as usize) {
            SetWindowLongPtrW(window, GWLP_USERDATA, 1);
            LRESULT(0)
        } else {
            DefWindowProcW(window, message, wp, lp)
        }
    }
}

impl Drop for ProbeWindow {
    fn drop(&mut self) {
        // SAFETY: same owner thread; OLE portal registration has already dropped.
        unsafe {
            let _ = DestroyWindow(self.handle);
            let _ = UnregisterClassW(CLASS, Some(self.module));
        }
    }
}

fn window_at_cursor() -> Option<HWND> {
    let mut point = POINT::default();
    // SAFETY: sample only current native cursor position and its HWND. No
    // window title/path is inferred and nothing is sent to the target.
    unsafe {
        GetCursorPos(&mut point).ok()?;
        let window = WindowFromPoint(point);
        (!window.is_invalid()).then_some(window)
    }
}

#[derive(Default)]
struct Diagnostics {
    queries: Cell<u32>,
    feedbacks: Cell<u32>,
    last_feedback: Cell<Option<u32>>,
    any_copy: Cell<bool>,
    drop_requested: Cell<bool>,
    cancel: Cell<Option<CancelReason>>,
}

#[implement(IDropSource)]
struct LocalProbeSource {
    window: HWND,
    deadline: Instant,
    data: drag::Intent,
    copy_target: Cell<Option<HWND>>,
    diagnostics: Rc<Diagnostics>,
}

fn copy_feedback(effect: u32) -> bool {
    gesture::copy_feedback(effect, DROPEFFECT_COPY.0, DROPEFFECT_SCROLL.0)
}

impl LocalProbeSource {
    fn release_target(&self) -> Result<(), CancelReason> {
        let got = self.diagnostics.last_feedback.get();
        if !got.is_some_and(copy_feedback) {
            return Err(if self.diagnostics.any_copy.get() {
                CancelReason::CopyFeedbackLost
            } else {
                CancelReason::NoCopyFeedback
            });
        }
        let before = self
            .copy_target
            .get()
            .ok_or(CancelReason::TargetUnavailable)?;
        let now = window_at_cursor().ok_or(CancelReason::TargetUnavailable)?;
        if before == now {
            Ok(())
        } else {
            Err(CancelReason::TargetChanged)
        }
    }
}

impl IDropSource_Impl for LocalProbeSource_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        let d = &self.diagnostics;
        d.queries.set(d.queries.get().saturating_add(1));
        let interruption = if escape.as_bool() {
            Some(CancelReason::Escape)
        } else if closing(self.window) {
            Some(CancelReason::SourceClosed)
        } else if Instant::now() >= self.deadline {
            Some(CancelReason::Deadline)
        } else if keys.0 & !MK_LBUTTON.0 != 0 {
            Some(CancelReason::ConflictingInput)
        } else {
            d.cancel.get()
        };
        let held = keys.0 & MK_LBUTTON.0 != 0;
        let target = if interruption.is_none() && !held {
            self.release_target()
        } else {
            Ok(())
        };
        match gesture::continuation(interruption, held, target) {
            Continue::Tracking => S_OK,
            Continue::Drop => {
                d.drop_requested.set(true);
                DRAGDROP_S_DROP
            }
            Continue::Cancel(reason) => {
                if d.cancel.get().is_none() {
                    d.cancel.set(Some(reason));
                }
                self.data.cancel();
                DRAGDROP_S_CANCEL
            }
        }
    }
    fn GiveFeedback(&self, effect: DROPEFFECT) -> HRESULT {
        let d = &self.diagnostics;
        d.feedbacks.set(d.feedbacks.get().saturating_add(1));
        d.last_feedback.set(Some(effect.0));
        let copy = copy_feedback(effect.0);
        if copy {
            d.any_copy.set(true);
        }
        self.copy_target.set(if copy {
            window_at_cursor().filter(|target| *target != self.window)
        } else {
            None
        });
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

fn deliver(window: &ProbeWindow, fixture: &Fixture, deadline: Instant) {
    println!(
        "Open only the disposable Destination in Explorer; drag from the owned source window into it, or press Escape to cancel. No modifiers."
    );
    let mut press = Press::default();
    while Instant::now() < deadline && !window.closing() {
        let mut msg = MSG::default();
        // SAFETY: this STA owns its message queue. No event is posted or injected.
        if !unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            thread::sleep(Duration::from_millis(8));
            continue;
        }
        if msg.message == WM_QUIT {
            break;
        }
        if msg.hwnd == window.handle
            && matches!(
                msg.message,
                WM_LBUTTONDOWN
                    | WM_LBUTTONUP
                    | WM_MOUSEMOVE
                    | WM_CANCELMODE
                    | WM_KILLFOCUS
                    | CLIENT_MOUSE_LEAVE
            )
        {
            let raw = msg.lParam.0 as u32;
            let xy = (i32::from(raw as i16), i32::from((raw >> 16) as i16));
            // SAFETY: read just the high bit for the local original primary button.
            let held = unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) } < 0;
            let left_only = held && msg.wParam.0 == MK_LBUTTON.0 as usize;
            if msg.message == WM_LBUTTONDOWN && left_only {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: window.handle,
                    dwHoverTime: 0,
                };
                // SAFETY: observe leave on only this window; no capture or input insertion.
                unsafe { TrackMouseEvent(&mut track) }.unwrap();
            }
            let edge = match msg.message {
                WM_LBUTTONDOWN => Edge::Press,
                WM_MOUSEMOVE => Edge::Motion,
                _ => Edge::Lost,
            };
            if press.observe(edge, xy, left_only) {
                let authority = drag::Intent::new();
                let object = drag::data(&fixture.paths(), &authority).unwrap();
                let diagnostics = Rc::new(Diagnostics::default());
                let source: IDropSource = LocalProbeSource {
                    window: window.handle,
                    deadline,
                    data: authority,
                    copy_target: Cell::new(None),
                    diagnostics: diagnostics.clone(),
                }
                .into();
                let mut effect = DROPEFFECT_NONE;
                // SAFETY: the live local left drag just crossed its threshold,
                // both interfaces are STA-local and OLE gets only COPY.
                let receipt = unsafe { DoDragDrop(&object, &source, DROPEFFECT_COPY, &mut effect) };
                println!(
                    "OLE_RECEIPT=0x{:08X} OLE_EFFECT={}",
                    receipt.0 as u32, effect.0
                );
                println!(
                    "OLE_DIAGNOSTICS QUERY_CALLBACKS={} FEEDBACK_CALLBACKS={} LAST_FEEDBACK_EFFECT={:08X?} ANY_COPY_FEEDBACK={} DROP_REQUESTED={} CANCEL_REASON={}",
                    diagnostics.queries.get(),
                    diagnostics.feedbacks.get(),
                    diagnostics.last_feedback.get(),
                    diagnostics.any_copy.get(),
                    diagnostics.drop_requested.get(),
                    diagnostics.cancel.get().map_or_else(
                        || if receipt == DRAGDROP_S_CANCEL {
                            "NativeCancelled".to_owned()
                        } else {
                            "None".to_owned()
                        },
                        |reason| format!("{reason:?}"),
                    ),
                );
                assert!(matches_files(&fixture.source), "source changed");
                if receipt == DRAGDROP_S_CANCEL {
                    assert!(fs::read_dir(&fixture.destination).unwrap().next().is_none());
                    println!("CANCELLED_NO_DESTINATION_WRITE");
                    return;
                }
                assert_eq!(receipt, DRAGDROP_S_DROP);
                assert_eq!(effect.0, DROPEFFECT_COPY.0);
                // Explorer may finish after the OLE receipt. Check only this
                // generated folder, and keep the original deadline.
                while Instant::now() < deadline && !matches_files(&fixture.destination) {
                    thread::sleep(Duration::from_millis(40));
                }
                assert!(
                    matches_files(&fixture.destination),
                    "no matching copies in the disposable Destination"
                );
                println!("DESTINATION_BYTES_MATCH SOURCE_BYTES_UNCHANGED");
                return;
            }
        }
        // SAFETY: this message was dequeued from our STA's queue.
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    panic!("no original gesture observed before close/deadline");
}

fn receive(sta: &drag::OleSta, window: &ProbeWindow, fixture: &Fixture, deadline: Instant) {
    let portal = Rc::new(RefCell::new(drag::Portal::default()));
    portal.borrow_mut().arm();
    let target = drag::target(&portal);
    // SAFETY: registration drops before window destruction and STA teardown.
    let _registration = unsafe { sta.register(window.handle, &target) }.unwrap();
    println!(
        "Open only Source in Explorer. Select the file and folder, drag them together into the nonactivating portal, HOLD until receipt, then press Escape."
    );
    let mut observed = false;
    while Instant::now() < deadline && !window.closing() {
        let mut msg = MSG::default();
        // SAFETY: pump STA callbacks and leave all other windows untouched.
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_QUIT {
                panic!("STA quit before completion");
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        // SAFETY: sample only the local physical primary button. Keep the
        // rejecting portal registered until the operator's release.
        let released = unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) } >= 0;
        if let Some(paths) = portal.borrow_mut().take() {
            assert!(
                !released && Instant::now() < deadline,
                "stale Explorer portal sample"
            );
            let expected = fixture.paths();
            assert!(
                paths.len() == 2 && expected.iter().all(|p| paths.contains(p)),
                "not the isolated Explorer fixture"
            );
            observed = true;
            println!(
                "EXPLORER_DATA_OBJECT_MATCHED WHILE_HELD; no local drop accepted; press Escape now"
            );
        }
        if observed && released && matches!(*portal.borrow(), drag::Portal::Idle) {
            assert!(matches_files(&fixture.source), "source changed");
            assert!(fs::read_dir(&fixture.destination).unwrap().next().is_none());
            println!("PORTAL_GESTURE_ENDED SOURCE_BYTES_UNCHANGED NO_LOCAL_DROP");
            return;
        }
        thread::sleep(Duration::from_millis(8));
    }
    panic!(
        "no completed portal observation before close/deadline; cancel the Explorer drag with Escape"
    );
}

#[test]
#[ignore = "opens a native test window; requires deliberate operator Explorer drag"]
fn drag_copy_live_windows() {
    let mode = std::env::var("UNION_DRAG_PROBE").expect("set UNION_DRAG_PROBE=source or portal");
    assert!(matches!(mode.as_str(), "source" | "portal"));
    let fixture = Fixture::new();
    let sta = drag::OleSta::enter().unwrap();
    let (done, watchdog) = mpsc::channel::<()>();
    let hard_stop = thread::spawn(move || {
        if watchdog.recv_timeout(BUDGET + Duration::from_secs(5))
            == Err(mpsc::RecvTimeoutError::Timeout)
        {
            eprintln!("HARD_TIMEOUT: native callback did not return; no gate result");
            std::process::exit(124);
        }
    });
    let deadline = Instant::now() + BUDGET;
    let window = ProbeWindow::show(mode == "portal");
    if mode == "source" {
        deliver(&window, &fixture, deadline);
    } else {
        receive(&sta, &window, &fixture, deadline);
    }
    drop(window);
    let _ = done.send(());
    hard_stop.join().unwrap();
}
