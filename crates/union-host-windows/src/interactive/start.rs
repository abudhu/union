//! Ask Windows to open Start. While an elevated window has focus, SendInput
//! reports success but Windows drops every record, even one aimed at an
//! ordinary window. This system command is not input and reaches no
//! elevated window: the shell opens its own menu and takes the focus.
use windows::{
    Win32::{
        Foundation::{LPARAM, WPARAM},
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_MESSAGE, SC_TASKLIST,
            WM_SYSCOMMAND, WS_CHILD,
        },
    },
    core::w,
};

/// True means requested. Windows returns no result, and Start may stay closed.
pub(crate) fn open() -> bool {
    // SAFETY: a system-class, message-only window created, used and destroyed
    // on this thread. DefWindowProc documents that an application can carry
    // out any system command at any time. No callback or pointer is retained.
    unsafe {
        let Ok(window) = CreateWindowExW(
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
        ) else {
            return false;
        };
        DefWindowProcW(
            window,
            WM_SYSCOMMAND,
            WPARAM(SC_TASKLIST as usize),
            LPARAM(0),
        );
        let _ = DestroyWindow(window);
    }
    true
}
