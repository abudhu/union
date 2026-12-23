//! One LocalSystem process on the Winlogon desktop for one connected host.
//! That desktop also carries the lock and sign-in screens. The helper shares
//! pixels and inserts input only while a window of Windows' own consent.exe
//! is in front there, and only for the prompt whose picture the host names.
use super::service::{owned, raw};
use std::{
    ffi::c_void,
    fs::File,
    io::{Read, Write},
    os::windows::io::OwnedHandle,
};
use union_core::{
    geometry::{NormalizedPointer, PixelBounds, normalize_host_pointer},
    lease::Key,
};
use union_host_windows::consent::{Area, Handles, Input, PIXELS, Refusal, Reply};
use windows::{
    Win32::{
        Foundation::{
            DUPLICATE_HANDLE_OPTIONS, DUPLICATE_SAME_ACCESS, DuplicateHandle, E_ACCESSDENIED,
            E_INVALIDARG, HANDLE, INVALID_HANDLE_VALUE, RECT, WAIT_OBJECT_0,
        },
        Graphics::Gdi::{
            BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC, CreateDIBSection,
            DIB_RGB_COLORS, GdiFlush, GetDC, HBITMAP, HDC, ReleaseDC, SRCCOPY, SelectObject,
        },
        System::{
            Memory::{
                CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MapViewOfFile, PAGE_READWRITE,
            },
            Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
            Pipes::GetNamedPipeClientProcessId,
            StationsAndDesktops::{GetThreadDesktop, GetUserObjectInformationW, UOI_IO, UOI_NAME},
            SystemInformation::GetSystemDirectoryW,
            Threading::{
                CreateEventW, EVENT_MODIFY_STATE, GetCurrentProcess, GetCurrentThreadId, INFINITE,
                OpenProcess, PROCESS_DUP_HANDLE, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW,
                SYNCHRONIZATION_SYNCHRONIZE, SetEvent, WaitForSingleObject,
            },
        },
        UI::{
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
            Input::KeyboardAndMouse::{
                INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
                KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
                MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT,
                SendInput,
            },
            WindowsAndMessaging::{
                GetForegroundWindow, GetSystemMetrics, GetWindowRect, GetWindowThreadProcessId,
                IsWindowVisible, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
                SM_YVIRTUALSCREEN,
            },
        },
    },
    core::{BOOL, Error, PCWSTR, PWSTR, Result},
};

pub(super) const DESKTOP: &str = "winlogon";

/// Full path of a process image; also used to identify the pipe's caller.
pub(super) fn image(pid: u32) -> Result<String> {
    let mut name = [0u16; 1024];
    let mut length = name.len() as u32;
    // SAFETY: an owned query handle and a buffer of the stated length.
    unsafe {
        let process = owned(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?);
        QueryFullProcessImageNameW(
            raw(&process),
            PROCESS_NAME_WIN32,
            PWSTR(name.as_mut_ptr()),
            &mut length,
        )?;
    }
    Ok(String::from_utf16_lossy(&name[..length as usize]))
}

/// The desktop this process was started on, never one opened by name.
#[derive(Clone, Copy)]
pub(super) struct Desktop(HANDLE);

// SAFETY: a borrowed process-lived desktop handle, only queried.
unsafe impl Send for Desktop {}

impl Desktop {
    pub(super) fn current(expected: &str) -> Result<Self> {
        // SAFETY: borrowed handle of this thread; it is never closed.
        let desktop = HANDLE(unsafe { GetThreadDesktop(GetCurrentThreadId())? }.0);
        let mut name = [0u16; 16];
        // SAFETY: writable buffer with its exact size.
        unsafe {
            GetUserObjectInformationW(
                desktop,
                UOI_NAME,
                Some(name.as_mut_ptr().cast()),
                size_of_val(&name) as u32,
                None,
            )?;
        }
        let name = String::from_utf16_lossy(&name);
        if !name.trim_end_matches('\0').eq_ignore_ascii_case(expected) {
            return Err(Error::from_hresult(E_ACCESSDENIED));
        }
        Ok(Self(desktop))
    }

    pub(super) fn receives_input(self) -> bool {
        let mut io = BOOL(0);
        // SAFETY: exact BOOL output for this documented query.
        unsafe {
            GetUserObjectInformationW(
                self.0,
                UOI_IO,
                Some((&raw mut io).cast()),
                size_of::<BOOL>() as u32,
                None,
            )
        }
        .is_ok()
            && io.as_bool()
    }

    /// The process whose consent window is in front here now, or zero. Keys
    /// go to that window, so a lock screen or another dialog over the prompt
    /// ends it. Windows starts a new consent.exe for every prompt, so this
    /// also identifies the prompt.
    fn prompt(self, consent: &str) -> u32 {
        if !self.receives_input() {
            return 0;
        }
        let mut area = RECT::default();
        let mut pid = 0;
        // SAFETY: queries tolerate no window or one that has just closed.
        let shown = unsafe {
            let window = GetForegroundWindow();
            GetWindowThreadProcessId(window, Some(&mut pid));
            IsWindowVisible(window).as_bool() && GetWindowRect(window, &mut area).is_ok()
        };
        if shown
            && area.right > area.left
            && area.bottom > area.top
            && image(pid).is_ok_and(|path| path.eq_ignore_ascii_case(consent))
        {
            pid
        } else {
            0
        }
    }
}

fn consent_path() -> String {
    let mut path = [0u16; 260];
    // SAFETY: writable buffer; returns the length without the terminator.
    let length = unsafe { GetSystemDirectoryW(Some(&mut path)) } as usize;
    String::from_utf16_lossy(path.get(..length).unwrap_or_default()) + r"\consent.exe"
}

/// GDI screen copy straight into the section shared with the host.
struct Picture {
    area: Area,
    memory: HDC,
    pixels: *mut u32,
    header: *mut u8,
    frequency: i64,
}

impl Picture {
    fn new(area: Area, section: HANDLE) -> Result<Self> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: area.width,
                biHeight: -area.height, // top row first
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels: *mut c_void = std::ptr::null_mut();
        let mut frequency = 0;
        // SAFETY: the section covers the header and this exact bitmap. All
        // three objects live until process exit on their only thread.
        unsafe {
            QueryPerformanceFrequency(&mut frequency)?;
            let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, PIXELS);
            if view.Value.is_null() {
                return Err(Error::from_win32());
            }
            let memory = CreateCompatibleDC(None);
            let bitmap: HBITMAP = CreateDIBSection(
                None,
                &info,
                DIB_RGB_COLORS,
                &mut pixels,
                Some(section),
                PIXELS as u32,
            )?;
            if memory.is_invalid()
                || pixels.is_null()
                || SelectObject(memory, bitmap.into()).is_invalid()
            {
                return Err(Error::from_win32());
            }
            Ok(Self {
                area,
                memory,
                pixels: pixels.cast(),
                header: view.Value.cast(),
                frequency,
            })
        }
    }

    /// The picture's own time on the QPC clock, in 100 ns units.
    fn copy(&mut self) -> Result<i64> {
        let mut counter = 0;
        let Area {
            left,
            top,
            width,
            height,
        } = self.area;
        // SAFETY: a fresh screen DC per copy, released once. The host reads
        // only after `done`, and asks again only once it has finished reading.
        unsafe {
            QueryPerformanceCounter(&mut counter)?;
            let screen = GetDC(None);
            let copied = BitBlt(
                self.memory,
                0,
                0,
                width,
                height,
                Some(screen),
                left,
                top,
                SRCCOPY | CAPTUREBLT,
            );
            ReleaseDC(None, screen);
            copied?;
            let _ = GdiFlush();
            // GDI leaves alpha at zero, which a video processor may blend.
            for pixel in
                std::slice::from_raw_parts_mut(self.pixels, width as usize * height as usize)
            {
                *pixel |= 0xff00_0000;
            }
        }
        i64::try_from(i128::from(counter) * 10_000_000 / i128::from(self.frequency))
            .map_err(|_| Error::from_hresult(E_INVALIDARG))
    }

    fn publish(&mut self, prompt: u32, stamp: i64) {
        // SAFETY: the mapped header, aligned and written by this thread only.
        unsafe {
            self.header.cast::<u32>().write_volatile(prompt);
            self.header.add(8).cast::<i64>().write_volatile(stamp);
        }
    }
}

fn encode(input: Input) -> INPUT {
    match input {
        Input::Move(at) => mouse(at, Default::default()),
        Input::Left { at, down } => mouse(
            at,
            if down {
                MOUSEEVENTF_LEFTDOWN
            } else {
                MOUSEEVENTF_LEFTUP
            },
        ),
        Input::Key { key, down } => {
            let mut flags = KEYEVENTF_SCANCODE;
            if key.extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !down {
                flags |= KEYEVENTF_KEYUP;
            }
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wScan: key.scan,
                        dwFlags: flags,
                        ..Default::default()
                    },
                },
            }
        }
    }
}

fn mouse(
    at: NormalizedPointer,
    button: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS,
) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: at.x.into(),
                dy: at.y.into(),
                dwFlags: button | MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                ..Default::default()
            },
        },
    }
}

fn send(input: Input) -> bool {
    // SAFETY: one initialized record with its exact ABI size.
    unsafe { SendInput(&[encode(input)], size_of::<INPUT>() as i32) == 1 }
}

/// What this host holds down, in case it disappears without releasing it.
#[derive(Default)]
struct Held {
    prompt: u32,
    left: bool,
    keys: Vec<Key>,
}

impl Held {
    fn note(&mut self, prompt: u32, input: Input) {
        if self.prompt != prompt {
            *self = Self {
                prompt,
                ..Self::default()
            };
        }
        match input {
            Input::Move(_) => {}
            Input::Left { down, .. } => self.left = down,
            Input::Key { key, down } => {
                self.keys.retain(|&held| held != key);
                if down {
                    self.keys.push(key);
                }
            }
        }
    }

    /// Let go away from every button: a disconnect must not finish a click.
    fn release(self, area: Area) {
        if self.left
            && let Some(at) = corner(area)
        {
            send(Input::Left { at, down: false });
        }
        for key in self.keys {
            send(Input::Key { key, down: false });
        }
    }
}

fn corner(area: Area) -> Option<NormalizedPointer> {
    // SAFETY: metrics without arguments or ownership.
    let desktop = unsafe {
        let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
        PixelBounds {
            left,
            top,
            right: left.checked_add(GetSystemMetrics(SM_CXVIRTUALSCREEN))?,
            bottom: top.checked_add(GetSystemMetrics(SM_CYVIRTUALSCREEN))?,
        }
    };
    let monitor = PixelBounds {
        left: area.left,
        top: area.top,
        right: area.left + area.width,
        bottom: area.top + area.height,
    };
    normalize_host_pointer(monitor, desktop, (area.left, area.top))
}

/// End with the service. It owns the only other reference to this pipe.
fn follow(service: OwnedHandle) {
    std::thread::spawn(move || {
        // SAFETY: the owned process handle lives in this closure.
        unsafe { WaitForSingleObject(raw(&service), INFINITE) };
        std::process::exit(0);
    });
}

/// The host's pipe, from the service that started this process.
pub(super) fn adopt(service: u32, pipe: usize) -> Result<File> {
    // SAFETY: called before any window or DC. The parent is a LocalSystem
    // process that keeps its pipe open until this process ends.
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)?;
        let parent = owned(OpenProcess(
            PROCESS_DUP_HANDLE | PROCESS_SYNCHRONIZE,
            false,
            service,
        )?);
        let mut own = HANDLE::default();
        DuplicateHandle(
            raw(&parent),
            HANDLE(std::ptr::without_provenance_mut(pipe)),
            GetCurrentProcess(),
            &mut own,
            0,
            false,
            DUPLICATE_SAME_ACCESS,
        )?;
        follow(parent);
        Ok(File::from(owned(own)))
    }
}

pub(super) fn run(service: u32, pipe: usize) -> Result<()> {
    let mut pipe = adopt(service, pipe)?;
    let mut area = [0; Area::LEN];
    pipe.read_exact(&mut area)?;
    let prepared = Desktop::current(DESKTOP).and_then(|desktop| {
        let area = Area::decode(area).ok_or_else(|| Error::from_hresult(E_INVALIDARG))?;
        Ok((desktop, area, share(&pipe, desktop, area)?))
    });
    let (desktop, area, handles) = match prepared {
        Ok(ready) => ready,
        Err(error) => {
            let code = error.code().0 as u32;
            pipe.write_all(&Reply::Refused(Refusal::Setup as u32, code).encode())?;
            return Err(error);
        }
    };
    pipe.write_all(&Reply::Ready(handles).encode())?;

    let consent = consent_path();
    let mut held = Held::default();
    let mut message = [0; Input::LEN];
    while pipe.read_exact(&mut message).is_ok() {
        // Checked for every record, right before insertion. The prompt can
        // still close in between; a new one has another process.
        let inserted = Input::decode(message).is_some_and(|(prompt, input)| {
            let sent = desktop.prompt(&consent) == prompt && send(input);
            if sent {
                held.note(prompt, input);
            }
            sent
        });
        if pipe.write_all(&[inserted.into()]).is_err() {
            break;
        }
    }
    // Even if something else is in front by now: a release in the corner
    // answers nothing, and a held button would outlive the session.
    if desktop.receives_input() {
        held.release(area);
    }
    Ok(())
}

/// Create the picture, start its thread and give the host a read-only copy.
fn share(pipe: &File, desktop: Desktop, area: Area) -> Result<Handles> {
    let mut pid = 0;
    let bytes = area.shared_len() as u64;
    // SAFETY: unnamed objects owned here; the caller was admitted by the
    // service and is still connected.
    let (host, section, want, done) = unsafe {
        GetNamedPipeClientProcessId(raw(pipe), &mut pid)?;
        (
            owned(OpenProcess(PROCESS_DUP_HANDLE, false, pid)?),
            owned(CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                (bytes >> 32) as u32,
                bytes as u32,
                PCWSTR::null(),
            )?),
            owned(CreateEventW(None, false, false, PCWSTR::null())?),
            owned(CreateEventW(None, false, false, PCWSTR::null())?),
        )
    };
    let give = |handle: &OwnedHandle, access: u32| -> Result<u64> {
        let mut copy = HANDLE::default();
        // SAFETY: both processes and the source stay open for the call.
        unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                raw(handle),
                raw(&host),
                &mut copy,
                access,
                false,
                DUPLICATE_HANDLE_OPTIONS(0),
            )?;
        }
        Ok(copy.0.addr() as u64)
    };
    let (ready, prepared) = std::sync::mpsc::channel();
    let (own_section, want_picture, picture_done) =
        (section.try_clone()?, want.try_clone()?, done.try_clone()?);
    std::thread::spawn(move || {
        let mut picture = match Picture::new(area, raw(&own_section)) {
            Ok(picture) => {
                let _ = ready.send(Ok(()));
                picture
            }
            Err(error) => return drop(ready.send(Err(error))),
        };
        let consent = consent_path();
        // SAFETY: owned events, for the life of the process.
        while unsafe { WaitForSingleObject(raw(&want_picture), INFINITE) } == WAIT_OBJECT_0 {
            let prompt = desktop.prompt(&consent);
            // Reject a picture that the prompt did not span.
            let stamp = (prompt != 0)
                .then(|| picture.copy().ok())
                .flatten()
                .filter(|_| desktop.prompt(&consent) == prompt);
            match stamp {
                Some(stamp) => picture.publish(prompt, stamp),
                None => picture.publish(0, 0),
            }
            // SAFETY: the same owned event.
            if unsafe { SetEvent(raw(&picture_done)) }.is_err() {
                break;
            }
        }
    });
    prepared
        .recv()
        .map_err(|_| Error::from_hresult(E_INVALIDARG))??;
    // Last: a refusal carries no handles, so the host could not close them.
    Ok(Handles {
        picture: give(&section, FILE_MAP_READ.0)?,
        want: give(&want, EVENT_MODIFY_STATE.0)?,
        done: give(&done, SYNCHRONIZATION_SYNCHRONIZE.0)?,
    })
}
