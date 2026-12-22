//! Main-thread adapter for one enabled, connected episode.

use std::{ffi::c_void, ptr::NonNull};

unsafe extern "C" {
    fn union_clipboard_start(baseline: *mut u64) -> *mut c_void;
    fn union_clipboard_stop(owner: *mut c_void);
    fn union_clipboard_idle() -> bool;
    fn union_clipboard_counter(owner: *mut c_void, counter: *mut u64) -> bool;
    fn union_clipboard_read(
        owner: *mut c_void,
        limit: usize,
        counter: *mut u64,
        copy: extern "C" fn(*mut c_void, *const u8, usize) -> bool,
        output: *mut c_void,
    ) -> bool;
    fn union_clipboard_write(
        owner: *mut c_void,
        expected: u64,
        bytes: *const u8,
        length: usize,
        counter: *mut u64,
        allowed: extern "C" fn(*const c_void) -> bool,
        context: *const c_void,
    ) -> bool;
}

extern "C" fn copy_text(output: *mut c_void, bytes: *const u8, length: usize) -> bool {
    std::panic::catch_unwind(|| {
        let bytes = if length == 0 {
            &[]
        } else {
            // SAFETY: the bridge lends a bounded, immutable NSData region
            // for this call. Empty NSData may have a null bytes pointer.
            unsafe { std::slice::from_raw_parts(bytes, length) }
        };
        if let Ok(text) = std::str::from_utf8(bytes)
            && !text.contains('\0')
        {
            // SAFETY: snapshot lends its initialized output exclusively.
            unsafe { *output.cast::<Option<String>>() = Some(text.to_owned()) };
        }
    })
    .is_ok()
}

pub(crate) extern "C" fn permitted(context: *const c_void) -> bool {
    std::panic::catch_unwind(|| {
        // SAFETY: write lends the predicate synchronously on the same thread.
        let allowed = unsafe { *context.cast::<&dyn Fn() -> bool>() };
        allowed()
    })
    .unwrap_or(false)
}

pub struct Pasteboard {
    // NonNull keeps this ARC owner !Send and !Sync, including its destructor.
    owner: NonNull<c_void>,
    send: bool,
    receive: bool,
    limit: usize,
}

impl Pasteboard {
    pub fn idle() -> bool {
        // SAFETY: the single viewer polls its process-local group on main.
        unsafe { union_clipboard_idle() }
    }

    /// Connect and resume establish a fresh baseline without reading old text.
    /// Drop on pause, disconnect or permission change, before reconnecting.
    pub fn connect(
        connected: bool,
        send: bool,
        receive: bool,
        limit: usize,
    ) -> Option<(Self, u64)> {
        if !connected || !(send || receive) {
            return None;
        }
        let mut baseline = 0;
        // SAFETY: synchronous out parameter; the bridge checks main-thread
        // ownership before obtaining a pasteboard.
        let raw = unsafe { union_clipboard_start(&mut baseline) };
        Some((
            Self {
                owner: NonNull::new(raw)?,
                send,
                receive,
                limit,
            },
            baseline,
        ))
    }

    pub fn counter(&self) -> Option<u64> {
        let mut count = 0;
        // SAFETY: live retained owner on its creating thread; no pointer escapes.
        unsafe { union_clipboard_counter(self.owner.as_ptr(), &mut count) }.then_some(count)
    }

    /// Only after a counter change. Transfer the bounded UTF-8 buffer directly
    /// to the sender; never keep scratch containing the previous clipboard.
    pub fn snapshot(&mut self) -> Option<(u64, Option<String>)> {
        if !self.send {
            return Some((self.counter()?, None));
        }
        let mut counter = 0;
        let mut text = None;
        // SAFETY: unique live owner; both outputs are writable for the
        // synchronous call. The bridge retains neither address.
        let stable = unsafe {
            union_clipboard_read(
                self.owner.as_ptr(),
                self.limit,
                &mut counter,
                copy_text,
                std::ptr::from_mut(&mut text).cast(),
            )
        };
        stable.then_some((counter, text))
    }

    /// For Clipboard::receive. A failed or interrupted replacement is not
    /// an acknowledgment and must not be retried against a newer counter.
    pub fn write(&mut self, expected: u64, text: &str, allowed: &dyn Fn() -> bool) -> Option<u64> {
        if !self.receive || text.len() > self.limit || text.as_bytes().contains(&0) {
            return None;
        }
        let mut count = 0;
        // SAFETY: live owner, valid UTF-8 input and writable output throughout
        // the synchronous call. Native borrows the predicate only during this
        // call, on this thread. The native item owns a copy of the text.
        unsafe {
            union_clipboard_write(
                self.owner.as_ptr(),
                expected,
                text.as_ptr(),
                text.len(),
                &mut count,
                permitted,
                std::ptr::from_ref(&allowed).cast(),
            )
        }
        .then_some(count)
    }
}

impl Drop for Pasteboard {
    fn drop(&mut self) {
        // SAFETY: sole owner, consumed once on its creating thread.
        unsafe { union_clipboard_stop(self.owner.as_ptr()) };
    }
}
