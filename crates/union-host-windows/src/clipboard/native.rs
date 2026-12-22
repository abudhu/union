use super::{Clipboard, Error, Port, Text, decode, dib};
use std::{
    mem,
    thread::{self, Scope, ScopedJoinHandle},
    time::{Duration, Instant},
};
use union_core::clipboard_image::{self, Pixels};
use windows::{
    Win32::{
        Foundation::{
            ERROR_ACCESS_DENIED, ERROR_SUCCESS, HANDLE, HGLOBAL, HWND, SetLastError, WAIT_OBJECT_0,
            WAIT_TIMEOUT,
        },
        System::{
            DataExchange::{
                AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
                GetClipboardOwner, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
                OpenClipboard, RegisterClipboardFormatW, RemoveClipboardFormatListener,
                SetClipboardData,
            },
            Memory::{GHND, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
            Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT},
            RemoteDesktop::ProcessIdToSessionId,
            StationsAndDesktops::{GetThreadDesktop, GetUserObjectInformationW, UOI_IO},
            Threading::{GetCurrentProcessId, GetCurrentThreadId},
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, HWND_MESSAGE, MSG, MWMO_INPUTAVAILABLE,
            MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, QS_ALLINPUT, WM_CLIPBOARDUPDATE,
            WM_QUIT, WS_CHILD,
        },
    },
    core::{BOOL, Owned, w},
};

const UNICODE: u32 = CF_UNICODETEXT.0 as u32;

impl From<windows::core::Error> for Error {
    fn from(e: windows::core::Error) -> Self {
        Self::Native(e.code().0)
    }
}

/// Only the worker starts here. Do not create a window, register a listener
/// or even sample a sequence until both peers have consented.
pub(crate) fn spawn<'s, T: Send + 's>(
    scope: &'s Scope<'s, '_>,
    run: impl FnOnce() -> T + Send + 's,
) -> std::io::Result<ScopedJoinHandle<'s, T>> {
    thread::Builder::new()
        .name("union-clipboard".into())
        .spawn_scoped(scope, run)
}

// HWND is not Send or Sync. The creating thread is the only window owner.
pub(crate) struct Windows {
    window: HWND,
    exclude: u32,
    png: Option<u32>,
}

fn require_input_desktop() -> Result<(), Error> {
    let mut input = BOOL(0);
    let mut bytes = 0;
    // SAFETY: borrow only this thread's desktop. UOI_IO writes a BOOL.
    unsafe {
        let desktop = GetThreadDesktop(GetCurrentThreadId())?;
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_IO,
            Some((&raw mut input).cast()),
            size_of::<BOOL>() as u32,
            Some(&mut bytes),
        )?;
    }
    if bytes as usize != size_of::<BOOL>() || input.0 != 1 {
        return Err(Error::Unavailable);
    }
    Ok(())
}

impl Windows {
    pub(crate) fn listen() -> Result<Self, Error> {
        let mut session = 0;
        // SAFETY: query our own process, with writable DWORD output.
        unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session)? };
        if session == 0 {
            return Err(Error::Unavailable);
        }
        require_input_desktop()?;
        // SAFETY: static nul-terminated class and registered format names.
        // STATIC supplies the system window procedure: no Rust FFI callback,
        // borrowed user pointer, visible UI, subclass or class to unregister.
        unsafe {
            let exclude =
                RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing"));
            if exclude == 0 {
                return Err(windows::core::Error::from_win32().into());
            }
            let window = CreateWindowExW(
                Default::default(),
                w!("Static"),
                None,
                WS_CHILD,
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )?;
            if let Err(error) = AddClipboardFormatListener(window) {
                let _ = DestroyWindow(window);
                return Err(error.into());
            }
            Ok(Self {
                window,
                exclude,
                png: None,
            })
        }
    }

    fn png_format(&mut self) -> Result<u32, Error> {
        if let Some(png) = self.png {
            return Ok(png);
        }
        // SAFETY: constant, NUL-terminated registered clipboard format name.
        let png = unsafe { RegisterClipboardFormatW(w!("PNG")) };
        if png == 0 {
            return Err(windows::core::Error::from_win32().into());
        }
        self.png = Some(png);
        Ok(png)
    }

    pub(crate) fn shutdown(&mut self) -> Result<(), Error> {
        let window = mem::take(&mut self.window);
        // SAFETY: the registered window is still on its creating thread.
        // Always attempt both operations. Teardown never empties the clipboard.
        unsafe {
            let removed = RemoveClipboardFormatListener(window);
            let destroyed = DestroyWindow(window);
            removed.and(destroyed)?;
        }
        Ok(())
    }
}

impl Drop for Windows {
    fn drop(&mut self) {
        if !self.window.is_invalid() {
            let _ = self.shutdown();
        }
    }
}

impl Clipboard<Windows> {
    pub fn snapshot_image(
        &mut self,
        allowed: impl Fn() -> bool,
    ) -> Result<(u64, Option<Vec<u8>>), Error> {
        self.ready()?;
        let (counter, raw) = self.opened(&allowed, |clip| {
            let counter = clip.sequence()?;
            if !allowed() {
                return Err(Error::Unavailable);
            }
            let raw = if clip.port.owns_clipboard() || clip.port.excluded()? {
                None
            } else {
                let png = clip.port.png_format()?;
                let dibv5 = u32::from(CF_DIBV5.0);
                let dib = u32::from(CF_DIB.0);
                // Prefer a native pixels format when present; PNG is also a
                // common registered interchange format on Windows.
                if available(dibv5)? {
                    read_image(dibv5, dib::MAX_BYTES)?.map(|data| (false, data))
                } else if available(dib)? {
                    read_image(dib, dib::MAX_BYTES)?.map(|data| (false, data))
                } else if available(png)? {
                    read_image(png, clipboard_image::MAX_BYTES)?.map(|data| (true, data))
                } else {
                    None
                }
            };
            if !allowed() {
                return Err(Error::Unavailable);
            }
            if clip.sequence()? != counter {
                return Err(Error::Changed);
            }
            Ok((counter, raw))
        })?;
        // No codec or conversion under OpenClipboard.
        let png = raw
            .and_then(|(png, raw)| {
                if png {
                    clipboard_image::decode_local_png(&raw)
                } else {
                    dib::decode(&raw)
                }
            })
            .and_then(|pixels| clipboard_image::encode(&pixels));
        if !allowed() {
            return Err(Error::Unavailable);
        }
        if self.sequence()? != counter {
            return Err(Error::Changed);
        }
        Ok((counter, png))
    }

    pub fn write_image(
        &mut self,
        expected: u64,
        png: &[u8],
        pixels: Pixels,
        allowed: impl Fn() -> bool,
    ) -> Result<u64, Error> {
        self.ready()?;
        if !allowed() {
            return Err(Error::Unavailable);
        }
        let format = self.port.png_format()?;
        let marker = allocate(size_of::<u32>())?;
        let png_block = prepare_image(png.len(), |out| out.copy_from_slice(png))?;
        let bitmap = prepare_image(dib::buffer_size(&pixels), |out| dib::write(&pixels, out))?;
        self.opened(&allowed, |clip| {
            if clip.sequence()? != expected {
                return Err(Error::Changed);
            }
            if !allowed() {
                return Err(Error::Unavailable);
            }
            clip.uncertain = true;
            clip.port.empty()?;
            if !allowed() {
                return Err(Error::Unavailable);
            }
            publish(clip.port.exclude, marker)?;
            if !allowed() {
                return Err(Error::Unavailable);
            }
            // A PNG receipt also requires the native bitmap for apps that
            // do not request the registered PNG format.
            publish(format, png_block)?;
            if !allowed() {
                return Err(Error::Unavailable);
            }
            publish(u32::from(CF_DIBV5.0), bitmap)
        })?;
        let written = self.opened(&allowed, |clip| {
            if !clip.port.owns_clipboard() {
                return Err(Error::Changed);
            }
            let written = clip.sequence()?;
            if written == expected || !allowed() {
                return Err(Error::Unavailable);
            }
            Ok(written)
        })?;
        self.uncertain = false;
        Ok(written)
    }

    /// Pump this private thread's queue with a finite deadline. Only the
    /// notification matters; no data, counter or Rust callbacks ride messages.
    pub fn wait_for_update(&mut self, timeout: Duration) -> Result<bool, Error> {
        self.ready()?;
        let start = Instant::now();
        let mut msg = MSG::default();
        loop {
            // SAFETY: writable MSG, current thread only. The owner has no
            // other UI or message handlers; never dispatch foreign payloads.
            let pending = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool();
            if pending {
                if msg.message == WM_QUIT {
                    return Err(Error::Unavailable);
                }
                if msg.hwnd == self.port.window && msg.message == WM_CLIPBOARDUPDATE {
                    return Ok(true);
                }
            }
            let left = timeout.saturating_sub(start.elapsed());
            if left.is_zero() {
                return Ok(false);
            }
            if !pending {
                let ms = left.as_millis().clamp(1, u128::from(u32::MAX - 1)) as u32;
                // SAFETY: no borrowed handles, finite message wait.
                match unsafe {
                    MsgWaitForMultipleObjectsEx(None, ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
                } {
                    WAIT_OBJECT_0 | WAIT_TIMEOUT => (),
                    _ => return Err(windows::core::Error::from_win32().into()),
                }
            }
        }
    }
}

// The clipboard owns read handles. Only new, untransferred allocations are
// Owned<HGLOBAL>; windows-core calls GlobalFree on those on every error path.
fn allocate(bytes: usize) -> Result<Owned<HGLOBAL>, Error> {
    // SAFETY: GHND requests movable, zero-initialized memory. Successful
    // allocations transfer exactly one owner to this wrapper.
    Ok(unsafe { Owned::new(GlobalAlloc(GHND, bytes)?) })
}

fn locked<T>(handle: HGLOBAL, f: impl FnOnce(*mut u16) -> Result<T, Error>) -> Result<T, Error> {
    struct Lock(HGLOBAL);
    impl Drop for Lock {
        fn drop(&mut self) {
            // SAFETY: balance our one successful lock during unwinding.
            let _ = unsafe { GlobalUnlock(self.0) };
        }
    }
    // SAFETY: held by Owned or borrowed while the clipboard is open.
    let ptr = unsafe { GlobalLock(handle) }.cast::<u16>();
    if ptr.is_null() {
        return Err(windows::core::Error::from_win32().into());
    }
    let guard = Lock(handle);
    let result = f(ptr);
    // SAFETY: no further pointer access. The BOOL binding maps the normal
    // final unlock (FALSE with ERROR_SUCCESS) to Err with HRESULT zero.
    let unlocked = unsafe {
        SetLastError(ERROR_SUCCESS);
        GlobalUnlock(handle)
    };
    mem::forget(guard);
    if let Err(e) = unlocked
        && e.code().is_err()
    {
        return Err(e.into());
    }
    result
}

fn read_image(format: u32, max: usize) -> Result<Option<Vec<u8>>, Error> {
    // SAFETY: these formats use HGLOBAL; the caller holds OpenClipboard.
    let handle = HGLOBAL(unsafe { GetClipboardData(format)? }.0);
    let len = unsafe { GlobalSize(handle) };
    if len == 0 || len > max {
        return Ok(None);
    }
    locked(handle, |ptr| {
        // SAFETY: GlobalSize bounds this borrowed region under the lock.
        Ok(Some(
            unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) }.to_vec(),
        ))
    })
}

fn prepare_image(len: usize, fill: impl FnOnce(&mut [u8])) -> Result<Owned<HGLOBAL>, Error> {
    let data = allocate(len)?;
    locked(*data, |ptr| {
        // SAFETY: newly allocated, zero-initialized and exclusively owned.
        fill(unsafe { std::slice::from_raw_parts_mut(ptr.cast::<u8>(), len) });
        Ok(())
    })?;
    Ok(data)
}

fn publish(format: u32, block: Owned<HGLOBAL>) -> Result<(), Error> {
    // SAFETY: clipboard open and emptied by this window; movable memory is
    // initialized and unlocked. Only a successful call transfers ownership.
    unsafe { SetClipboardData(format, Some(HANDLE(block.0)))? };
    mem::forget(block);
    Ok(())
}

fn available(format: u32) -> Result<bool, Error> {
    // SAFETY: a registered format or CF_UNICODETEXT; FALSE can mean absence.
    unsafe {
        SetLastError(ERROR_SUCCESS);
        match IsClipboardFormatAvailable(format) {
            Ok(()) => Ok(true),
            Err(e) if e.code().is_ok() => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

impl Port for Windows {
    type Prepared = (Owned<HGLOBAL>, Owned<HGLOBAL>);
    type Payload = Owned<HGLOBAL>;

    fn sequence(&self) -> u32 {
        // SAFETY: query only the current window station.
        unsafe { GetClipboardSequenceNumber() }
    }

    fn try_open(&mut self) -> Result<(), Error> {
        require_input_desktop()?;
        // SAFETY: non-null owner on this thread; paired with Open's close.
        match unsafe { OpenClipboard(Some(self.window)) } {
            Ok(()) => Ok(()),
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => Err(Error::Busy),
            Err(e) => Err(e.into()),
        }
    }

    fn retry_after(&mut self, delay: Duration) {
        thread::sleep(delay);
    }

    fn close(&mut self) -> Result<(), Error> {
        // SAFETY: exactly once on the thread which succeeded at OpenClipboard.
        unsafe { CloseClipboard() }.map_err(Error::from)
    }

    fn owns_clipboard(&self) -> bool {
        // SAFETY: compare the borrowed owner under this same exclusive open.
        unsafe { GetClipboardOwner() }.ok() == Some(self.window)
    }

    fn excluded(&self) -> Result<bool, Error> {
        // File selections can also advertise their paths as Unicode text.
        // Honor the privacy marker even after its owner window has exited.
        Ok(available(CF_HDROP.0 as u32)? || available(self.exclude)?)
    }

    fn read(&mut self) -> Result<Option<String>, Error> {
        // The shared filter already rejects file selections and Union writes.
        // A clip with image formats belongs only to DI/1, not its alternate text.
        if !available(UNICODE)?
            || available(u32::from(CF_DIBV5.0))?
            || available(u32::from(CF_DIB.0))?
            || available(self.png_format()?)?
        {
            return Ok(None);
        }
        // SAFETY: CF_UNICODETEXT uses HGLOBAL. Borrow it only while open.
        let handle = HGLOBAL(unsafe { GetClipboardData(UNICODE)? }.0);
        let bytes = unsafe { GlobalSize(handle) };
        if bytes == 0 || !bytes.is_multiple_of(size_of::<u16>()) {
            return Err(Error::InvalidText);
        }
        locked(handle, |ptr| {
            // SAFETY: GlobalLock is aligned; read only complete in-bounds
            // units through the first NUL. Do not form a slice over slack.
            let units = (0..bytes / size_of::<u16>()).map(|i| unsafe { ptr.add(i).read() });
            decode(units).map(Some)
        })
    }

    fn prepare(&self, text: Text<'_>) -> Result<Self::Prepared, Error> {
        let count = text.units().count();
        let data = allocate(count * size_of::<u16>())?;
        locked(*data, |ptr| {
            // SAFETY: exclusive, zeroed allocation for this bounded text
            // including its terminator. Encode directly into the HGLOBAL.
            let words = unsafe { std::slice::from_raw_parts_mut(ptr, count) };
            for (slot, word) in words.iter_mut().zip(text.units()) {
                *slot = word;
            }
            Ok(())
        })?;
        Ok((allocate(size_of::<u32>())?, data))
    }

    fn empty(&mut self) -> Result<(), Error> {
        // SAFETY: the sequence was just compared under this same open.
        unsafe { EmptyClipboard() }.map_err(Error::from)
    }

    fn publish_marker(&mut self, (marker, data): Self::Prepared) -> Result<Self::Payload, Error> {
        // Never publish text if history/cloud monitoring could not be opted out.
        publish(self.exclude, marker)?;
        Ok(data)
    }

    fn publish_text(&mut self, data: Self::Payload) -> Result<(), Error> {
        if let Err(error) = publish(UNICODE, data) {
            // SAFETY: still inside our exclusive open, with only our own
            // exclusion marker installed. Never retry cleanup after close.
            let _ = unsafe { EmptyClipboard() };
            return Err(error);
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(dead_code)] // Only the separately compiled disposable-desktop test uses these.
impl Clipboard<Windows> {
    pub fn empty_baseline_for_test(&mut self) -> Result<u64, Error> {
        use windows::Win32::{
            Foundation::GetLastError, System::DataExchange::EnumClipboardFormats,
        };
        self.ready()?;
        self.opened(&|| true, |clip| {
            // SAFETY: enumerate under open, distinguishing failure from EOF.
            unsafe {
                SetLastError(ERROR_SUCCESS);
                if EnumClipboardFormats(0) != 0 || GetLastError() != ERROR_SUCCESS {
                    return Err(Error::Unavailable);
                }
            }
            clip.counter()
        })
    }

    fn with_fixture<T>(
        &mut self,
        expected: u64,
        action: impl FnOnce(&mut Windows) -> Result<T, Error>,
    ) -> Result<T, Error> {
        self.ready()?;
        self.opened(&|| true, |clip| {
            // Check both witnesses under the same open as the read or
            // removal. Never request delayed data from another owner.
            if clip.counter()? != expected || !clip.port.owns_clipboard() {
                return Err(Error::Changed);
            }
            action(&mut clip.port)
        })
    }

    pub fn read_fixture(&mut self, expected: u64) -> Result<Option<String>, Error> {
        self.with_fixture(expected, Port::read)
    }

    pub fn restore_empty_for_test(&mut self, expected: u64) -> Result<(), Error> {
        self.with_fixture(expected, |_| {
            // SAFETY: exclusively open, still our own test generation.
            unsafe { EmptyClipboard() }.map_err(Error::from)
        })
    }
}
