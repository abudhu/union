use crate::{
    control_stop, file_drop,
    fixture::windows_path::{TreeOpen, tree_child, tree_remove, tree_root},
    host_lifecycle::windows_desktop::native as desktop,
    report::live_boundary::Admission,
};
use std::{
    fs::File,
    io,
    os::windows::io::AsRawHandle,
    path::{Component, Path, PathBuf, Prefix},
    sync::Arc,
    thread::{self, Scope},
    time::{Duration, Instant},
};
use union_net::files::{
    FileLane, Kind,
    operator::{self, Command},
    tree::{NativeTree, Open, Stat},
};
use windows::{
    Win32::{
        Foundation::*,
        Storage::FileSystem::*,
        System::{DataExchange::*, LibraryLoader::GetModuleHandleW, Memory::*, Ole::CF_HDROP},
        UI::{Input::KeyboardAndMouse::EnableWindow, WindowsAndMessaging::*},
    },
    core::{Owned, PCWSTR, w},
};

#[derive(Clone, Copy)]
struct Windows;
fn invalid() -> io::Error {
    io::Error::other("not a plain local transfer path")
}

impl NativeTree for Windows {
    fn absolute(self, path: &Path) -> io::Result<File> {
        let mut parts = path.components();
        let (Some(Component::Prefix(prefix)), Some(Component::RootDir)) =
            (parts.next(), parts.next())
        else {
            return Err(invalid());
        };
        let Prefix::Disk(letter) = prefix.kind() else {
            return Err(invalid());
        };
        let mut file = tree_root(letter)?;
        for part in parts {
            let Component::Normal(name) = part else {
                return Err(invalid());
            };
            file = tree_child(&file, name.to_str().ok_or_else(invalid)?, TreeOpen::Read)?;
        }
        Ok(file)
    }

    fn inbox(self) -> io::Result<(PathBuf, File)> {
        let mut path = PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or_else(invalid)?);
        let mut dir = self.absolute(&path)?;
        for name in ["Union", "Received Files"] {
            dir = match self.child(&dir, name, Open::NewDirectory) {
                Ok(child) => child,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    self.child(&dir, name, Open::Read)?
                }
                Err(e) => return Err(e),
            };
            if self.stat(&dir)?.kind != Kind::Directory {
                return Err(invalid());
            }
            path.push(name);
        }
        Ok((path, dir))
    }

    fn child(self, dir: &File, name: &str, mode: Open) -> io::Result<File> {
        tree_child(
            dir,
            name,
            match mode {
                Open::Read => TreeOpen::Read,
                Open::NewDirectory => TreeOpen::Directory,
                Open::NewFile => TreeOpen::File,
            },
        )
    }

    fn stat(self, file: &File) -> io::Result<Stat> {
        let mut basic = FILE_BASIC_INFO::default();
        let mut id = FILE_ID_INFO::default();
        let handle = HANDLE(file.as_raw_handle());
        // SAFETY: the two output structs match their information classes; the file owns the handle.
        unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                (&raw mut basic).cast(),
                size_of_val(&basic) as u32,
            )
            .and_then(|()| {
                GetFileInformationByHandleEx(
                    handle,
                    FileIdInfo,
                    (&raw mut id).cast(),
                    size_of_val(&id) as u32,
                )
            })
        }
        .map_err(io::Error::other)?;
        if basic.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(invalid());
        }
        let kind = if basic.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
            Kind::Directory
        } else {
            Kind::File
        };
        Ok(Stat {
            kind,
            volume: id.VolumeSerialNumber,
            identity: u128::from_le_bytes(id.FileId.Identifier),
            bytes: if kind == Kind::File {
                file.metadata()?.len()
            } else {
                0
            },
            modified: basic.LastWriteTime.into(),
            changed: basic.ChangeTime.into(),
        })
    }

    fn names(self, dir: &File, limit: usize) -> io::Result<Vec<String>> {
        const HEAD: usize = std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
        const LENGTH: usize = std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileNameLength);
        let mut storage = [0u64; 1024];
        let mut mode = FileIdBothDirectoryRestartInfo;
        let mut names = Vec::new();
        loop {
            storage.fill(0);
            // SAFETY: buffer is u64 aligned and large enough for one maximum native entry.
            let result = unsafe {
                GetFileInformationByHandleEx(
                    HANDLE(dir.as_raw_handle()),
                    mode,
                    storage.as_mut_ptr().cast(),
                    size_of_val(&storage) as u32,
                )
            };
            if let Err(error) = result {
                if error.code() == ERROR_NO_MORE_FILES.to_hresult() {
                    return Ok(names);
                }
                return Err(io::Error::other(error));
            }
            mode = FileIdBothDirectoryInfo;
            // SAFETY: read-only byte view of initialized stack storage, no padding or aliasing.
            let mut remaining = unsafe {
                std::slice::from_raw_parts(storage.as_ptr().cast::<u8>(), size_of_val(&storage))
            };
            loop {
                let head = remaining.get(..HEAD).ok_or_else(invalid)?;
                let next = u32::from_ne_bytes(head[..4].try_into().unwrap()) as usize;
                let count =
                    u32::from_ne_bytes(head[LENGTH..LENGTH + 4].try_into().unwrap()) as usize;
                if count == 0 || !count.is_multiple_of(2) || (next != 0 && next < HEAD + count) {
                    return Err(invalid());
                }
                let data = remaining.get(HEAD..HEAD + count).ok_or_else(invalid)?;
                let name: String = char::decode_utf16(
                    data.chunks_exact(2)
                        .map(|u| u16::from_ne_bytes([u[0], u[1]])),
                )
                .collect::<Result<_, _>>()
                .map_err(|_| invalid())?;
                if !matches!(name.as_str(), "." | "..") {
                    if names.len() == limit {
                        return Err(io::Error::other("file offer exceeds entry limit"));
                    }
                    names.push(name);
                }
                if next == 0 {
                    break;
                }
                remaining = remaining.get(next..).ok_or_else(invalid)?;
            }
        }
    }

    fn remove(self, dir: &File, name: &str, kind: Kind) -> io::Result<()> {
        tree_remove(dir, name, kind == Kind::Directory)
    }
}

struct Clipboard;
impl Clipboard {
    fn open(window: HWND) -> windows::core::Result<Self> {
        // SAFETY: the live owner window belongs to this thread; Drop closes the exclusive loan.
        unsafe {
            OpenClipboard(Some(window))?;
        }
        Ok(Self)
    }
}
impl Drop for Clipboard {
    fn drop(&mut self) {
        // SAFETY: balances this thread's successful OpenClipboard.
        let _ = unsafe { CloseClipboard() };
    }
}

fn read(window: HWND) -> Option<Vec<PathBuf>> {
    let _opened = Clipboard::open(window).ok()?;
    // SAFETY: CF_HDROP transfers no ownership; clipboard remains open throughout.
    let h = HGLOBAL(unsafe { GetClipboardData(CF_HDROP.0 as u32).ok()? }.0);
    // SAFETY: borrowed CF_HDROP allocation.
    let len = unsafe { GlobalSize(h) };
    if len == 0 || len > file_drop::MAX_DROP_BYTES {
        return None;
    }
    // SAFETY: the bytes are borrowed only while movable global memory is locked.
    let ptr = unsafe { GlobalLock(h) }.cast::<u8>();
    if ptr.is_null() {
        return None;
    }
    let paths = file_drop::decode(unsafe { std::slice::from_raw_parts(ptr, len) });
    let _ = unsafe { GlobalUnlock(h) };
    Some(paths?.into_iter().map(PathBuf::from).collect())
}

fn block(bytes: &[u8]) -> windows::core::Result<Owned<HGLOBAL>> {
    // SAFETY: Owned frees the allocated movable block unless publication hands it to Windows.
    let data = unsafe { Owned::new(GlobalAlloc(GHND, bytes.len())?) };
    // SAFETY: fresh, exclusively owned allocation of exactly the requested capacity.
    let ptr = unsafe { GlobalLock(*data) }.cast::<u8>();
    if ptr.is_null() {
        return Err(windows::core::Error::from_win32());
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
    }
    let _ = unsafe { GlobalUnlock(*data) };
    Ok(data)
}

fn set(format: u32, value: Owned<HGLOBAL>) -> windows::core::Result<()> {
    // SAFETY: caller holds the open clipboard; success transfers the unlocked HGLOBAL.
    unsafe {
        SetClipboardData(format, Some(HANDLE(value.0)))?;
    }
    std::mem::forget(value);
    Ok(())
}

fn publish(window: HWND, paths: &[PathBuf], allowed: impl Fn() -> bool) -> Option<()> {
    let strings: Vec<&str> = paths.iter().map(|p| p.to_str()).collect::<Option<_>>()?;
    let files = block(&file_drop::encode(strings.into_iter())?).ok()?;
    let copy_only = block(&1u32.to_ne_bytes()).ok()?; // DROPEFFECT_COPY (oleidl.h)
    let excluded = block(&1u32.to_ne_bytes()).ok()?;
    // SAFETY: constant NUL-terminated registered format names.
    let effect = unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) };
    let private =
        unsafe { RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing")) };
    if effect == 0 || private == 0 || !allowed() {
        return None;
    }
    let _opened = Clipboard::open(window).ok()?;
    if !allowed() {
        return None;
    }
    // SAFETY: the same owner window holds the open clipboard. Only explicit
    // local paste-preparation can reach this point.
    unsafe {
        EmptyClipboard().ok()?;
    }
    set(private, excluded).ok()?;
    set(effect, copy_only).ok()?;
    set(CF_HDROP.0 as u32, files).ok()
}

const CLASS: PCWSTR = w!("UnionFileClipboard");
const CLOSE: u32 = 6;

// Simple HWND controls never execute Rust or clipboard work in their callback.
// A fixed integer action is consumed by the owner after DispatchMessage returns.
unsafe extern "system" fn procedure(window: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_COMMAND && wp.0 >> 16 == 0 && (1..=5).contains(&(wp.0 & 0xffff)) && lp.0 != 0 {
        // SAFETY: own class, only synchronous button notifications on this thread.
        unsafe {
            SetWindowLongPtrW(window, GWLP_USERDATA, (wp.0 & 0xffff) as isize);
        }
        return LRESULT(0);
    }
    if msg == WM_CLOSE {
        // SAFETY: the window is live; the event loop closes it after receipt.
        unsafe {
            SetWindowLongPtrW(window, GWLP_USERDATA, CLOSE as isize);
        }
        return LRESULT(0);
    }
    // SAFETY: pass untouched Win32 parameters to the default procedure.
    unsafe { DefWindowProcW(window, msg, wp, lp) }
}

struct Panel {
    window: HWND,
    status: HWND,
    buttons: [HWND; 5],
    label: String,
    flags: u32,
}
impl Panel {
    fn open() -> windows::core::Result<Self> {
        // SAFETY: all class strings are static, and CreateWindowEx uses only default
        // parent/instance data for this process. This worker owns all returned HWNDs.
        unsafe {
            let instance = HINSTANCE(GetModuleHandleW(None)?.0);
            let class = WNDCLASSW {
                hInstance: instance,
                lpszClassName: CLASS,
                lpfnWndProc: Some(procedure),
                hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH(6usize as _),
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err(windows::core::Error::from_win32());
            }
            let window = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                CLASS,
                w!("Union File Clipboard"),
                WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                482,
                242,
                None,
                None,
                Some(instance),
                None,
            )?;
            let mut panel = Self {
                window,
                status: HWND::default(),
                buttons: [HWND::default(); 5],
                label: String::new(),
                flags: 0,
            };
            panel.status = CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                w!("Waiting for matching file sharing permission…"),
                WS_CHILD | WS_VISIBLE,
                12,
                12,
                444,
                68,
                Some(window),
                None,
                Some(instance),
                None,
            )?;
            for (i, title) in [
                w!("Send copied files"),
                w!("Accept incoming files"),
                w!("Cancel sending"),
                w!("Cancel receiving"),
                w!("Put received files on clipboard"),
            ]
            .into_iter()
            .enumerate()
            {
                let (x, y, width) = if i == 4 {
                    (12, 154, 444)
                } else {
                    (12 + (i % 2) as i32 * 224, 84 + (i / 2) as i32 * 35, 218)
                };
                panel.buttons[i] = CreateWindowExW(
                    Default::default(),
                    w!("BUTTON"),
                    title,
                    WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_DISABLED,
                    x,
                    y,
                    width,
                    29,
                    Some(window),
                    Some(HMENU((i + 1) as _)),
                    Some(instance),
                    None,
                )?;
            }
            let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
            Ok(panel)
        }
    }
    fn action(&self) -> u32 {
        let mut msg = MSG::default();
        // SAFETY: reads only this worker thread's messages; no borrowed pointers stored.
        unsafe {
            for _ in 0..32 {
                if !PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    break;
                }
                if msg.message == WM_QUIT {
                    return CLOSE;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            SetWindowLongPtrW(self.window, GWLP_USERDATA, 0) as u32
        }
    }
    fn update(&mut self, text: String, flags: u32) {
        if self.label != text {
            let text: Vec<_> = text.encode_utf16().chain([0]).collect();
            // SAFETY: valid window and NUL-terminated temporary buffer.
            let _ = unsafe { SetWindowTextW(self.status, PCWSTR(text.as_ptr())) };
            self.label = String::from_utf16_lossy(&text[..text.len() - 1]);
        }
        if self.flags != flags {
            for (i, button) in self.buttons.iter().enumerate() {
                // SAFETY: every control belongs to the live window on this thread.
                let _ = unsafe { EnableWindow(*button, flags & (1 << i) != 0) };
            }
            self.flags = flags;
        }
    }
}
impl Drop for Panel {
    fn drop(&mut self) {
        // SAFETY: the window and all controls belong to this dropping thread.
        let _ = unsafe { DestroyWindow(self.window) };
    }
}

pub(crate) fn spawn<'s>(scope: &'s Scope<'s, '_>, live: &'s Admission, lane: FileLane) {
    let _ = thread::Builder::new()
        .name("union-file-controls".into())
        .spawn_scoped(scope, move || {
            let epoch = loop {
                if !live.is_live()
                    || !lane.is_live()
                    || control_stop::requested()
                    || live.desktop_epoch() != 0
                {
                    return;
                }
                if let Some(epoch) = live.clipboard_epoch(Instant::now()) {
                    break epoch;
                }
                thread::sleep(Duration::from_millis(20));
            };
            let gate = || {
                live.clipboard_epoch(Instant::now()) == Some(epoch)
                    && !control_stop::requested()
                    && desktop::interactive()
            };
            if !gate() || !crate::interactive::ordinary_process() {
                return;
            }
            let Ok(mut panel) = Panel::open() else {
                return;
            };
            let permit = lane.permit();
            let (controls, owner) = operator::channel();
            thread::scope(|s| {
                let Ok(_worker) = thread::Builder::new()
                    .name("union-file-copy".into())
                    .spawn_scoped(s, || {
                        if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                            .enable_time()
                            .build()
                        {
                            runtime.block_on(owner.run(lane, Windows, gate));
                        }
                    })
                else {
                    return;
                };
                let mut shown = None;
                let mut roots = None;
                let mut error = false;
                let allowed = || permit.is_live() && gate();
                while gate() {
                    let action = panel.action();
                    if action == CLOSE {
                        break;
                    }
                    let view = controls.view();
                    if allowed()
                        && let Some(dirs) = view.directions
                    {
                        match action {
                            1 if dirs.send && operator::can_send(view.upload.phase) => {
                                error = read(panel.window).is_none_or(|paths| {
                                    !allowed() || !controls.command(Command::Send(paths))
                                });
                            }
                            2 if dirs.receive => {
                                if let Some(id) = shown {
                                    controls.command(Command::Accept(id));
                                }
                            }
                            3 => {
                                controls.command(Command::CancelUpload);
                            }
                            4 => {
                                controls.command(Command::CancelDownload);
                            }
                            5 if dirs.receive => {
                                if let Some(paths) = &roots
                                    && view
                                        .received
                                        .as_ref()
                                        .is_some_and(|v| Arc::ptr_eq(paths, v))
                                {
                                    error = publish(panel.window, paths, allowed).is_none();
                                    if !error {
                                        controls.command(Command::Published);
                                    }
                                }
                            }
                            _ => (),
                        }
                    }
                    shown = view.offer.map(|offer| offer.id);
                    roots = view.received.clone();
                    let (text, flags) = operator::label(
                        &view,
                        !view.unavailable && (allowed() || view.directions.is_none()),
                        error,
                    );
                    panel.update(text, flags);
                    thread::sleep(Duration::from_millis(20));
                }
                controls.stop();
            });
        });
}
