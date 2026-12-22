//! Main-thread owner for an independently consented image pasteboard episode.
use std::{ffi::c_void, ptr::NonNull};
use union_core::clipboard_image::{self, MAX_PIXELS, MAX_SIDE};

unsafe extern "C" {
    fn union_clipboard_image_start(baseline: *mut u64) -> *mut c_void;
    fn union_clipboard_image_idle() -> bool;
    fn union_clipboard_stop(owner: *mut c_void);
    fn union_clipboard_counter(owner: *mut c_void, counter: *mut u64) -> bool;
    fn union_clipboard_image_read(
        owner: *mut c_void,
        limit: usize,
        side: u32,
        pixels: u32,
        counter: *mut u64,
        copy: extern "C" fn(*mut c_void, u32, u32, *const u8, usize) -> bool,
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

extern "C" fn encode(
    output: *mut c_void,
    width: u32,
    height: u32,
    bytes: *const u8,
    len: usize,
) -> bool {
    std::panic::catch_unwind(|| {
        if clipboard_image::pixel_count(width, height).is_none_or(|pixels| len != pixels * 4)
            || bytes.is_null()
        {
            return false;
        }
        // SAFETY: the bridge lends a complete immutable RGBA plane for this
        // call.
        let rgba = unsafe { std::slice::from_raw_parts(bytes, len) };
        // SAFETY: the Rust owner lends an initialized optional output.
        unsafe {
            *output.cast::<Option<Vec<u8>>>() = clipboard_image::encode_rgba(width, height, rgba)
        };
        true
    })
    .unwrap_or(false)
}

pub(crate) struct ImagePasteboard(NonNull<c_void>);

impl ImagePasteboard {
    pub fn idle() -> bool {
        // SAFETY: only the owning main-thread viewer polls this group.
        unsafe { union_clipboard_image_idle() }
    }

    pub fn connect() -> Option<(Self, u64)> {
        let mut baseline = 0;
        // SAFETY: synchronous output, bridge checks main-thread ownership.
        let owner = unsafe { union_clipboard_image_start(&mut baseline) };
        Some((Self(NonNull::new(owner)?), baseline))
    }

    pub fn counter(&self) -> Option<u64> {
        let mut counter = 0;
        // SAFETY: live main-thread owner and synchronous write-only output.
        unsafe { union_clipboard_counter(self.0.as_ptr(), &mut counter) }.then_some(counter)
    }

    pub fn snapshot(&mut self) -> Option<(u64, Option<Vec<u8>>)> {
        let mut png = None;
        let mut counter = 0;
        // SAFETY: the bridge's provider job never borrows Rust data. It calls
        // encode synchronously on the owner thread once the snapshot is stable.
        let stable = unsafe {
            union_clipboard_image_read(
                self.0.as_ptr(),
                16 * 1024 * 1024,
                MAX_SIDE,
                MAX_PIXELS,
                &mut counter,
                encode,
                std::ptr::from_mut(&mut png).cast(),
            )
        };
        stable.then_some((counter, png))
    }

    pub fn write(&mut self, expected: u64, png: &[u8], allowed: &dyn Fn() -> bool) -> Option<u64> {
        let mut counter = 0;
        // SAFETY: canonical, decoded PNG. Native prepares an owned copy;
        // the input, output and effect predicate do not escape this call.
        unsafe {
            union_clipboard_write(
                self.0.as_ptr(),
                expected,
                png.as_ptr(),
                png.len(),
                &mut counter,
                crate::clipboard::permitted,
                std::ptr::from_ref(&allowed).cast(),
            )
        }
        .then_some(counter)
    }
}

impl Drop for ImagePasteboard {
    fn drop(&mut self) {
        // SAFETY: consume the retained owner once on its creating thread.
        unsafe { union_clipboard_stop(self.0.as_ptr()) }
    }
}
