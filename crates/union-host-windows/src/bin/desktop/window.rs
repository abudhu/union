use super::{
    ordinary, panel,
    session::{self, LIMIT, Profile, Session, State},
};
use std::{fs, os::windows::ffi::OsStringExt, path::PathBuf, process::ExitCode};
use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::{
                Dialogs::*, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx,
            },
            Input::KeyboardAndMouse::EnableWindow,
            Shell::*,
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, PCWSTR, PWSTR, w},
};

const CLASS: PCWSTR = w!("Union.Desktop");
const OPEN: usize = 101;
const START: usize = 102;
const STOP: usize = 103;
const ACTION: u32 = WM_APP + 1;
const TRAY: u32 = WM_APP + 2;
const OFF: &str = "Sharing is off";

// No Rust state is borrowed or accessed from this reentrant callback. Queue
// commands for the owner loop, including the close request during shutdown.
unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: Windows provided this window and the message arguments.
    unsafe {
        match msg {
            WM_COMMAND if matches!(wp.0, OPEN | START | STOP) => {
                let _ = PostMessageW(Some(hwnd), ACTION, wp, lp);
            }
            WM_DISPLAYCHANGE => {
                let _ = PostMessageW(Some(hwnd), ACTION, WPARAM(STOP), LPARAM(0));
            }
            WM_CLOSE => {
                let _ = PostMessageW(Some(hwnd), ACTION, WPARAM(0), LPARAM(0));
            }
            WM_DESTROY => PostQuitMessage(0),
            TRAY if lp.0 == WM_LBUTTONUP as isize => {
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(hwnd);
            }
            _ => return DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
    LRESULT(0)
}

fn text(hwnd: HWND, value: &str) {
    // SAFETY: owned control, synchronous copy of a terminated string.
    unsafe {
        let _ = SetWindowTextW(hwnd, &HSTRING::from(value));
    }
}

fn confirm(hwnd: HWND, question: &str) -> bool {
    // SAFETY: the parent lives for this modal call. No is the default.
    unsafe {
        MessageBoxW(
            Some(hwnd),
            &HSTRING::from(question),
            w!("Union"),
            MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING,
        ) == IDYES
    }
}

fn choose(hwnd: HWND) -> Option<PathBuf> {
    let mut name = [0u16; 1024];
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFilter: w!("Union desktop profile\0*.json\0"),
        lpstrTitle: w!("Choose Union Desktop.json"),
        lpstrFile: PWSTR(name.as_mut_ptr()),
        nMaxFile: name.len() as u32,
        Flags: OFN_FILEMUSTEXIST
            | OFN_PATHMUSTEXIST
            | OFN_NOCHANGEDIR
            | OFN_DONTADDTORECENT
            | OFN_HIDEREADONLY,
        ..Default::default()
    };
    // SAFETY: synchronous dialog with a caller-owned UTF-16 buffer.
    if !unsafe { GetOpenFileNameW(&mut dialog) }.as_bool() {
        return None;
    }
    Some(std::ffi::OsString::from_wide(&name[..name.iter().position(|&c| c == 0)?]).into())
}

struct ClipboardPermission {
    checkbox: HWND,
    hint: HWND,
}

impl ClipboardPermission {
    fn selected(&self) -> bool {
        // SAFETY: the auto-checkbox lives on this UI thread.
        unsafe { SendMessageW(self.checkbox, BM_GETCHECK, None, None).0 == 1 }
    }

    // Show the same permission passed to the worker, not a claim that the
    // Mac paired its clipboard. None is a new, unapproved group.
    fn show(&self, approved: Option<bool>) {
        let hint = match approved {
            None => "Both devices must opt in. The Mac chooses again on reconnect.",
            Some(true) => "Allowed on Windows. The Mac must also opt in.",
            Some(false) => "Off for this group. Stop sharing to change this setting.",
        };
        // SAFETY: both controls belong to this window and live through dispatch.
        unsafe {
            SendMessageW(
                self.checkbox,
                BM_SETCHECK,
                Some(WPARAM(usize::from(approved == Some(true)))),
                None,
            );
            let _ = EnableWindow(self.checkbox, approved.is_none());
        }
        text(self.hint, hint);
    }
}

struct App {
    hwnd: HWND,
    status: HWND,
    detail: HWND,
    clipboard: ClipboardPermission,
    start: HWND,
    open: HWND,
    stop: HWND,
    tray: NOTIFYICONDATAW,
    local: PathBuf,
    shared: Option<PathBuf>,
    peer: PathBuf,
    profile: Option<Profile>,
    session: Option<Session>,
    attempt: u8,
    share_text: bool,
    closing: bool,
    unconfirmed: bool,
}

impl App {
    fn status(&mut self, title: &str, detail: &str) {
        text(self.status, title);
        text(self.detail, detail);
        self.tray.szTip.fill(0);
        for (slot, c) in self.tray.szTip[..127]
            .iter_mut()
            .zip("Union | ".encode_utf16().chain(title.encode_utf16()))
        {
            *slot = c;
        }
        // SAFETY: all handles belong to this thread and outlive the call.
        unsafe {
            let idle = self.session.is_none() && !self.unconfirmed;
            let _ = EnableWindow(self.start, idle && self.profile.is_some());
            let _ = EnableWindow(self.open, idle);
            self.clipboard.show((!idle).then_some(self.share_text));
            let _ = EnableWindow(
                self.stop,
                self.session.as_ref().is_some_and(|s| s.owner.is_some()),
            );
            let _ = Shell_NotifyIconW(NIM_MODIFY, &self.tray);
        }
    }

    fn idle(&mut self) {
        let detail = match &self.profile {
            Some(p) => format!("This PC: {}     Paired Mac: {}\r\nReview the fingerprint before sharing.",p.bind,p.mac),
            None => "Choose Union Desktop.json from your setup folder.\r\nUse the Windows account you paired with your Mac.".into(),
        };
        self.status(OFF, &detail);
    }

    fn import(&mut self) -> Result<(), &'static str> {
        let Some(path) = choose(self.hwnd) else {
            return Ok(());
        };
        let p = Profile::load(&path)?;
        p.verify(&self.peer)?;
        if !confirm(
            self.hwnd,
            &format!(
                "Save this Mac for your Windows account?\n\nThis PC: {}\nMac: {}\n\nCheck the entire Mac fingerprint independently:\n{}\n{}\n\nThis does not start sharing.",
                p.bind,
                p.mac,
                &p.pin[..32],
                &p.pin[32..]
            ),
        ) {
            return Ok(());
        }
        let bytes = serde_json::to_vec(&p).map_err(|_| "Cannot encode profile.")?;
        session::save(&self.local, "Desktop.json", &bytes)
            .map_err(|_| "Cannot save the profile.")?;
        // Only a user-selected folder can receive a copy, never a location
        // supplied in JSON. Do not persist share access across launches.
        self.shared = path.parent().map(PathBuf::from);
        self.profile = Some(p);
        self.idle();
        Ok(())
    }

    fn begin(&mut self) -> Result<(), &'static str> {
        let p = self.profile.as_ref().ok_or("Choose a profile first.")?;
        let share_text = self.clipboard.selected();
        let sharing = if share_text {
            "New plain text copied in ANY app, including passwords, can replace either clipboard. The Mac must also opt in."
        } else {
            "Clipboard sharing is off."
        };
        let logs = match &self.shared {
            Some(dir) => format!(
                "Save diagnostics locally and replace Windows Trial.txt in:\n{}",
                dir.display()
            ),
            None => "Save diagnostics locally in %LOCALAPPDATA%\\Union.".into(),
        };
        if !confirm(
            self.hwnd,
            &format!(
                "Allow this Mac to view and control your entire built-in display?\n\nMac: {}\n{}\n{}\n\n{}\n\nStay present. Up to 8 sessions, with 2 minutes to connect each time. Stop or close Union to end access.\n\n{}",
                p.mac,
                &p.pin[..32],
                &p.pin[32..],
                sharing,
                logs
            ),
        ) {
            self.idle();
            return Ok(());
        }
        self.share_text = share_text;
        self.attempt = 0;
        self.next()
    }

    fn next(&mut self) -> Result<(), &'static str> {
        if !ordinary::ordinary_process() || !panel::single_internal() {
            return Err("Use a non-administrator session with only the built-in panel active.");
        }
        let p = self.profile.as_ref().ok_or("No Mac profile.")?;
        self.session = Some(Session::start(
            p,
            &self.peer,
            self.share_text,
            self.local.clone(),
            self.shared.clone(),
        )?);
        self.attempt += 1;
        self.status(
            "Starting host",
            "Wait for Ready before connecting on your Mac.",
        );
        Ok(())
    }

    fn tick(&mut self) -> Result<(), &'static str> {
        let Some(s) = &self.session else {
            return Ok(());
        };
        if s.done.is_finished() {
            let session = self.session.take().unwrap();
            let stopped = session.owner.is_none();
            match session.done.join() {
                Ok(Ok(())) if !stopped && self.attempt < LIMIT => return self.next(),
                Ok(Ok(())) => self.idle(),
                Ok(Err(session::Failure::Ended(reason))) => return Err(reason),
                Err(_) | Ok(Err(session::Failure::Unconfirmed)) => {
                    self.unconfirmed = true;
                    self.closing = false;
                    self.status(
                        "Host exit not confirmed",
                        "Check Windows Task Manager for union-host.exe before reopening Union.",
                    );
                }
            }
        } else if s.owner.is_some()
            && let Some(state) = s.updates.try_iter().last()
        {
            let (title, label) = match state {
                State::Ready => ("Ready for your Mac", "Connect within two minutes"),
                State::Connected => ("Mac connected", "Desktop control authorized"),
                State::Saving => {
                    self.status(
                        "Host exited",
                        "Saving diagnostics. Stop prevents a new session.",
                    );
                    return Ok(());
                }
            };
            self.status(
                title,
                &format!("{label}  ·  Session {} of {LIMIT}\r\nStop ends this group and prevents reconnects.", self.attempt),
            );
        }
        Ok(())
    }

    fn action(&mut self, id: usize) -> Result<(), &'static str> {
        match id {
            0 | STOP => {
                self.closing |= id == 0;
                if let Some(s) = &mut self.session {
                    s.owner.take();
                    self.status(
                        "Stopping",
                        "Waiting for the host to exit and save diagnostics.",
                    );
                }
            }
            OPEN if self.session.is_none() && !self.unconfirmed => self.import()?,
            START if self.session.is_none() && !self.unconfirmed => self.begin()?,
            _ => (),
        }
        Ok(())
    }

    fn pump(&mut self) {
        self.idle();
        let mut msg = MSG::default();
        // SAFETY: all dispatch remains on the creating thread. No pointers
        // to App cross the callback or a nested modal message loop.
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNORMAL);
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let result = match (msg.hwnd == self.hwnd, msg.message) {
                    (true, ACTION) => self.action(msg.wParam.0),
                    (true, WM_TIMER) if msg.wParam.0 == 1 => self.tick(),
                    _ => {
                        if !IsDialogMessageW(self.hwnd, &msg).as_bool() {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        continue;
                    }
                };
                if let Err(reason) = result {
                    self.status(OFF, reason);
                    if self.closing {
                        MessageBoxW(
                            Some(self.hwnd),
                            &HSTRING::from(reason),
                            w!("Union stopped"),
                            MB_OK | MB_ICONWARNING,
                        );
                    }
                }
                if self.closing && self.session.is_none() {
                    break;
                }
            }
        }
    }
}

fn launch() -> Result<(), &'static str> {
    if !ordinary::ordinary_process() {
        return Err("Open Union normally from Start, not as administrator.");
    }
    let local = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .ok_or("No local app data directory.")?
        .join("Union");
    let peer = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .ok_or("No user profile.")?
        .join("Downloads")
        .join("mac.union-peer");
    fs::create_dir_all(&local).map_err(|_| "Cannot create the local Union folder.")?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(local.join("Desktop.lock"))
        .map_err(|_| "Cannot open the local Union folder.")?;
    lock.try_lock()
        .map_err(|_| "Union is already open. Select its notification area icon.")?;
    let profile = Profile::load(&local.join("Desktop.json")).ok();
    let failed = "Cannot create the Union window.";
    // SAFETY: process-local, main-thread Win32 objects. The window owns its
    // children; fonts and icon stay live through destruction of those controls.
    unsafe {
        if !InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_STANDARD_CLASSES,
        })
        .as_bool()
        {
            return Err(failed);
        }
        let instance = HINSTANCE(GetModuleHandleW(PCWSTR::null()).map_err(|_| failed)?.0);
        let mask = [0u8; 32];
        let mut pixels = [0xff713c32u32; 256];
        for y in 3..13 {
            for x in 3..13 {
                if !(6..=9).contains(&x) || y > 9 {
                    pixels[(15 - y) * 16 + x] = 0xffffffff;
                }
            }
        }
        let icon = CreateIcon(
            Some(instance),
            16,
            16,
            1,
            32,
            mask.as_ptr(),
            pixels.as_ptr().cast(),
        )
        .map_err(|_| failed)?;
        let class = WNDCLASSW {
            hInstance: instance,
            lpszClassName: CLASS,
            lpfnWndProc: Some(procedure),
            hIcon: icon,
            hCursor: LoadCursorW(None, IDC_ARROW).map_err(|_| failed)?,
            hbrBackground: GetSysColorBrush(COLOR_BTNFACE),
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return Err(failed);
        }
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            CLASS,
            w!("Union"),
            WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            538,
            330,
            None,
            None,
            Some(instance),
            None,
        )
        .map_err(|_| failed)?;
        let font = |height, weight| {
            CreateFontW(
                height,
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                0,
                w!("Segoe UI"),
            )
        };
        let body = font(-15, 400);
        let heading = font(-24, 600);
        let control = |id: usize, label: &str, x, y, width, height, style: i32, face: HFONT| {
            let (class, options) = if id == 0 {
                (w!("STATIC"), WINDOW_STYLE(0))
            } else {
                (w!("BUTTON"), WS_TABSTOP | WINDOW_STYLE(style as u32))
            };
            let child = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class,
                &HSTRING::from(label),
                WS_CHILD | WS_VISIBLE | options,
                x,
                y,
                width,
                height,
                Some(hwnd),
                Some(HMENU(id as *mut _)),
                Some(instance),
                None,
            )
            .map_err(|_| failed)?;
            SendMessageW(child, WM_SETFONT, Some(WPARAM(face.0 as usize)), None);
            Ok::<_, &'static str>(child)
        };
        let mut app = App {
            hwnd,
            local,
            peer,
            profile,
            session: None,
            shared: None,
            closing: false,
            unconfirmed: false,
            attempt: 0,
            share_text: false,
            status: control(0, OFF, 24, 19, 474, 36, 0, heading)?,
            detail: control(0, "", 24, 61, 474, 56, 0, body)?,
            clipboard: ClipboardPermission {
                checkbox: control(
                    104,
                    "Allow two-way clipboard sharing (plain text)",
                    24,
                    124,
                    474,
                    26,
                    BS_AUTOCHECKBOX,
                    body,
                )?,
                hint: control(0, "", 44, 153, 454, 46, 0, body)?,
            },
            open: control(
                OPEN,
                "Choose profile…",
                24,
                211,
                144,
                38,
                BS_PUSHBUTTON,
                body,
            )?,
            stop: control(STOP, "Stop", 244, 211, 92, 38, BS_PUSHBUTTON, body)?,
            start: control(
                START,
                "Review && share…",
                348,
                211,
                150,
                38,
                BS_PUSHBUTTON,
                body,
            )?,
            tray: NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: 1,
                uFlags: NIF_ICON | NIF_TIP | NIF_MESSAGE,
                uCallbackMessage: TRAY,
                hIcon: icon,
                ..Default::default()
            },
        };
        if SetTimer(Some(hwnd), 1, 180, None) == 0 {
            return Err(failed);
        }
        let _ = Shell_NotifyIconW(NIM_ADD, &app.tray);
        app.pump();
        let _ = Shell_NotifyIconW(NIM_DELETE, &app.tray);
        let _ = KillTimer(Some(hwnd), 1);
        let _ = DestroyWindow(hwnd);
        let _ = UnregisterClassW(CLASS, Some(instance));
        let _ = DeleteObject(body.into());
        let _ = DeleteObject(heading.into());
        let _ = DestroyIcon(icon);
    }
    Ok(())
}

#[cfg(test)]
#[test]
#[ignore = "creates private Win32 controls; run only in the disposable ARM64 guest"]
fn clipboard_permission_survives_review_and_reconnect_but_not_a_new_group() {
    use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;

    // SAFETY: hidden controls owned by this test thread. No real clipboard,
    // network, capture, app profile, foreground interaction or injected input.
    unsafe {
        let create = |class: PCWSTR, style| {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class,
                w!(""),
                WS_POPUP | WINDOW_STYLE(style),
                0,
                0,
                320,
                30,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        };
        let checkbox = create(w!("BUTTON"), BS_AUTOCHECKBOX as u32);
        let hint = create(w!("STATIC"), 0);
        let permission = ClipboardPermission { checkbox, hint };
        for checked in [true, false] {
            SendMessageW(
                checkbox,
                BM_SETCHECK,
                Some(WPARAM(usize::from(checked))),
                None,
            );
            let choice = permission.selected();
            assert_eq!(choice, checked);
            assert_eq!(
                permission.selected(),
                checked,
                "reading for review must not clear the choice"
            );
            for _ in 0..2 {
                permission.show(Some(choice));
                assert_eq!(permission.selected(), checked);
                assert!(!IsWindowEnabled(checkbox).as_bool());
                let mut label = [0u16; 128];
                let n = GetWindowTextW(hint, &mut label) as usize;
                let caption = String::from_utf16(&label[..n]).unwrap();
                assert!(caption.starts_with(if checked {
                    "Allowed on Windows"
                } else {
                    "Off for this group"
                }));
            }
            permission.show(None);
            assert!(IsWindowEnabled(checkbox).as_bool());
            assert!(!permission.selected());
        }
        DestroyWindow(hint).unwrap();
        DestroyWindow(checkbox).unwrap();
    }
}

pub fn run() -> ExitCode {
    match launch() {
        Ok(()) => ExitCode::SUCCESS,
        Err(reason) => {
            // SAFETY: no owner or user-provided dialog strings.
            unsafe {
                MessageBoxW(
                    None,
                    &HSTRING::from(reason),
                    w!("Union"),
                    MB_OK | MB_ICONWARNING,
                );
            }
            ExitCode::FAILURE
        }
    }
}
