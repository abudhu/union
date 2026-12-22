//! Read-only eligibility observation of this process and its owner thread.
//! These samples are not an atomic OS fence: transitions between observations
//! may be missed. A positive sample is not permission to inject input into
//! another window, a secure desktop, or anywhere else.

const STATION: &[u8] = b"WinSta0";
const DESKTOP: &[u8] = b"Default";

pub(super) fn with_current_owner(
    current: impl Fn() -> bool,
    observe: impl FnOnce() -> bool,
) -> bool {
    if !current() {
        return false;
    }
    let eligible = observe();
    // Synchronous native calls may dispatch reentrantly. A close, lost HWND
    // or accepted WTS stop inside the sample must veto even a positive result.
    current() && eligible
}

fn exact_name(buffer: &[u16], bytes: u32, expected: &[u8]) -> bool {
    let units = expected.len() + 1; // including the terminator
    bytes as usize == units * size_of::<u16>()
        && buffer.get(..units).is_some_and(|name| {
            name.iter()
                .copied()
                .eq(expected.iter().copied().map(u16::from).chain([0]))
        })
}

fn exact_scalar(bytes: u32, read: impl FnOnce() -> i32, expected: i32) -> bool {
    bytes as usize == size_of::<i32>() && read() == expected
}

fn exact_input(bytes: u32, io: i32) -> Option<bool> {
    match (bytes as usize, io) {
        (size, 0 | 1) if size == size_of::<i32>() => Some(io == 1),
        _ => None,
    }
}

#[cfg(all(windows, target_arch = "aarch64"))]
pub(crate) mod native {
    use super::{DESKTOP, STATION, exact_name, exact_scalar};
    use std::ptr::NonNull;
    use windows::{
        Win32::{
            Foundation::HANDLE,
            System::{
                RemoteDesktop::{
                    WTS_CONNECTSTATE_CLASS, WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION,
                    WTSActive, WTSConnectState, WTSFreeMemory, WTSQuerySessionInformationW,
                },
                StationsAndDesktops::{
                    GetProcessWindowStation, GetThreadDesktop, GetUserObjectInformationW, UOI_IO,
                    UOI_NAME,
                },
                Threading::GetCurrentThreadId,
            },
        },
        core::{BOOL, PWSTR},
    };

    // Own only an output transferred by a successful WTS query, not station
    // or desktop handles. Even a rejected shape frees this output once.
    struct WtsState(NonNull<WTS_CONNECTSTATE_CLASS>);

    impl Drop for WtsState {
        fn drop(&mut self) {
            // SAFETY: this is the non-null allocation of the successful query.
            unsafe { WTSFreeMemory(self.0.as_ptr().cast()) };
        }
    }

    pub(crate) fn session_active() -> bool {
        let mut output = PWSTR::null();
        let mut bytes = 0;
        // SAFETY: use only the local server and the process's own current
        // session (attach already forbids session 0). The API writes these
        // out parameters and owns the allocation until successful transfer.
        if unsafe {
            WTSQuerySessionInformationW(
                Some(WTS_CURRENT_SERVER_HANDLE),
                WTS_CURRENT_SESSION,
                WTSConnectState,
                &mut output,
                &mut bytes,
            )
        }
        .is_err()
        {
            return false;
        }
        let Some(ptr) = NonNull::new(output.0.cast::<WTS_CONNECTSTATE_CLASS>()) else {
            return false;
        };
        let state = WtsState(ptr);
        state.0.is_aligned()
            && exact_scalar(
                bytes,
                || {
                    // SAFETY: successful WTSConnectState query, non-null, aligned,
                    // exact enum-sized payload. The binding is an i32 newtype, so an
                    // unknown discriminant is a valid Rust value, but not WTSActive.
                    unsafe { state.0.as_ptr().read().0 }
                },
                WTSActive.0,
            )
    }

    fn named(object: HANDLE, expected: &[u8]) -> bool {
        // WinUser.h: a single bounded output; no dynamic retry or logging.
        // Nonzero fill rejects an unwritten suffix/terminator.
        let mut name = [u16::MAX; 32];
        let mut bytes = 0;
        // SAFETY: object is a borrowed station/desktop of this process/thread;
        // both output pointers are writable for the supplied bounded lengths.
        unsafe {
            GetUserObjectInformationW(
                object,
                UOI_NAME,
                Some(name.as_mut_ptr().cast()),
                size_of_val(&name) as u32,
                Some(&mut bytes),
            )
        }
        .is_ok()
            && exact_name(&name, bytes, expected)
    }

    /// Called only on the positively fenced owner thread, outside WndProc.
    pub(crate) fn ordinary_desktop() -> Option<HANDLE> {
        // SAFETY: no preconditions. These handles are borrowed, never closed.
        let station = unsafe { GetProcessWindowStation() }.ok()?;
        if !named(HANDLE(station.0), STATION) {
            return None;
        }
        // SAFETY: query this same owner thread's desktop, not another desktop.
        let desktop = HANDLE(unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok()?.0);
        named(desktop, DESKTOP).then_some(desktop)
    }

    pub(crate) fn interactive() -> bool {
        ordinary_desktop().is_some_and(|desktop| session_active() && receives_input(desktop))
    }

    /// Direct sample of the same borrowed desktop, without any WTS query.
    pub(crate) fn receives_input(desktop: HANDLE) -> bool {
        input_state(desktop) == Some(true)
    }

    /// Only a successful, exact FALSE witnesses loss of input. Unknown is
    /// neither a safe desktop nor evidence of a temporary switch.
    pub(crate) fn input_state(desktop: HANDLE) -> Option<bool> {
        let mut io = BOOL(-1);
        let mut bytes = 0;
        // Microsoft defines UOI_IO on a desktop as a BOOL witness that it
        // currently receives input. OpenInputDesktop instead can succeed for
        // a disconnected session's future input desktop. Do not open it.
        // SAFETY: same borrowed desktop; both outputs have exact valid shape.
        unsafe {
            GetUserObjectInformationW(
                desktop,
                UOI_IO,
                Some((&mut io as *mut BOOL).cast()),
                size_of::<BOOL>() as u32,
                Some(&mut bytes),
            )
        }
        .ok()?;
        super::exact_input(bytes, io.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn guarded_desktop_names_require_complete_exact_ordinary_utf16() {
        for (expected, others) in [
            (STATION, ["Service-0", "Winsta0", "WinSta0x"]),
            (DESKTOP, ["Winlogon", "Disconnect", "Defaultx"]),
        ] {
            let normal: Vec<_> = expected.iter().copied().map(u16::from).chain([0]).collect();
            let bytes = size_of_val(normal.as_slice()) as u32;
            assert!(exact_name(&normal, bytes, expected));
            for other in others {
                let other: Vec<_> = other.encode_utf16().chain([0]).collect();
                assert!(!exact_name(
                    &other,
                    size_of_val(other.as_slice()) as u32,
                    expected
                ));
            }
            for bad_size in [0, bytes - 2, bytes - 1, bytes + 1, bytes + 2, u32::MAX] {
                assert!(!exact_name(&normal, bad_size, expected));
            }
            assert!(!exact_name(&normal[..normal.len() - 1], bytes, expected));
            let mut malformed = normal.clone();
            malformed[0] = 0xd800;
            assert!(!exact_name(&malformed, bytes, expected));
            let mut unterminated = normal;
            *unterminated.last_mut().unwrap() = u16::MAX;
            assert!(!exact_name(&unterminated, bytes, expected));
        }
    }

    #[test]
    fn guarded_desktop_requires_complete_active_session_and_current_input() {
        assert!(exact_scalar(4, || 0, 0)); // WTSActive
        assert_eq!(exact_input(4, 1), Some(true));
        assert_eq!(exact_input(4, 0), Some(false));
        for state in [1, 4, -1, i32::MAX] {
            // connected-only, disconnected, unknown
            assert!(!exact_scalar(4, || state, 0));
        }
        for value in [-1, 2, i32::MAX] {
            assert_eq!(exact_input(4, value), None);
        }
        for bytes in [0, 1, 2, 3, 5, u32::MAX] {
            assert_eq!(exact_input(bytes, 0), None);
            assert_eq!(exact_input(bytes, 1), None);
            assert!(!exact_scalar(
                bytes,
                || panic!("partial result must not be read"),
                0
            ));
        }
    }

    #[test]
    fn guarded_desktop_rechecks_owner_after_reentrant_close_loss_or_stop() {
        let current = Cell::new(true);
        let attempts = Cell::new(0);
        assert!(with_current_owner(|| current.get(), || true));
        assert!(!with_current_owner(
            || current.get(),
            || {
                current.set(false);
                attempts.set(attempts.get() + 1);
                true
            }
        ));
        assert!(!with_current_owner(
            || current.get(),
            || panic!("already stopped")
        ));
        assert_eq!(attempts.get(), 1);
    }
}
