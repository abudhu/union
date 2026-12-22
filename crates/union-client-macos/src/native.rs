//! Small Rust ownership boundary around the compiler-checked, offline SDK bridge.
//! AppKit access is private to a !Send main-thread presenter; callbacks only hand
//! retained, immutable CVPixelBuffers to the bounded queue.
use crate::{
    callback::{CallbackQueue, PresentResult, present_one},
    h264::{AccessUnit, access_units},
    physical_key::translate_ansi_key_code,
    presentation::{
        EnqueueStatus, ImageObservation, PictureStamp, Presentation, PresentationOutput,
        PresentationRenderer, PresentationReport,
    },
    stream::{DecodeBackend, DecodedFrame, MICROSECOND_SCALE, NativeStats, Timing},
};
use std::cell::{Cell, OnceCell, RefCell};
use std::ffi::c_void;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::pin;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use union_core::{
    geometry::{Rect, ScreenHalf, map_pointer},
    lease::{HeldInput, Key},
    session::{ClientInputScope, ClientUpdate, InputEvent, SessionInfo},
    video::CodecConfig,
    wire::CAP_INPUT,
};
use union_net::{
    ClientConnection, ClientShiftLease, PresentationAuthority, SessionFailure,
    ShiftTapClientAcquire, VideoReader,
};

#[cfg(test)]
#[path = "b5_pointer_turn_tests.rs"]
mod b5_pointer_turn_tests;

type Output = extern "C" fn(*mut c_void, i32, u32, *mut c_void, i64, i32);
type FocusBeforeDeadline = extern "C" fn(*const c_void) -> bool;
// VTErrors.h VTDecodeInfoFlags, checked against the installed SDK in probe.m.
const DECODE_ASYNCHRONOUS: u32 = 1 << 0;
const DECODE_FRAME_DROPPED: u32 = 1 << 1;
const DECODE_FRAME_INTERRUPTED: u32 = 1 << 4;
unsafe extern "C" {
    fn union_decoder_create(
        vps: *const u8,
        vps_len: usize,
        sps: *const u8,
        sps_len: usize,
        pps: *const u8,
        pps_len: usize,
        width: u32,
        height: u32,
        output: Output,
        context: *mut c_void,
        status: *mut i32,
        hardware: *mut i32,
    ) -> *mut c_void;
    fn union_decoder_submit(
        decoder: *mut c_void,
        bytes: *const u8,
        len: usize,
        pts: i64,
        duration: i64,
        scale: i32,
    ) -> i32;
    fn union_decoder_wait(decoder: *mut c_void) -> i32;
    fn union_decoder_destroy(decoder: *mut c_void, invalidated: *mut i32) -> i32;
    fn union_image_retain(image: *mut c_void);
    fn union_image_release(image: *mut c_void);
    fn union_window_create() -> *mut c_void;
    fn union_window_stream_create() -> *mut c_void;
    fn union_window_view_create(placement: extern "C" fn(Rect) -> Rect) -> *mut c_void;
    fn union_window_trial_create(
        placement: extern "C" fn(Rect) -> Rect,
        source: i32,
    ) -> *mut c_void;
    fn union_window_trial_pump(
        window: *mut c_void,
        ack_epoch: *const u64,
        flags: *mut u32,
        epoch: *mut u64,
        edge: *mut u32,
        tap_ready: *mut u32,
    ) -> i32;
    fn union_window_trial_confirm(
        window: *mut c_void,
        epoch: u64,
        timely: FocusBeforeDeadline,
        deadline: *const c_void,
    ) -> i32;
    fn union_window_trial_button_trace(window: *mut c_void, words: *mut u32, count: usize) -> i32;
    fn union_window_poll(window: *mut c_void, displayed: *mut i32) -> i32;
    fn union_window_pump(window: *mut c_void) -> i32;
    fn union_window_observe(window: *mut c_void, displayed: *mut PictureStamp) -> i32;
    fn union_window_stream_flush(window: *mut c_void) -> i32;
    fn union_window_enqueue(
        window: *mut c_void,
        image: *mut c_void,
        pts: i64,
        pts_scale: i32,
        duration: i64,
        duration_scale: i32,
        stamp: PictureStamp,
        display_mode: *mut u8,
    ) -> i32;
    fn union_window_destroy(window: *mut c_void) -> i32;
    fn union_focus_window_create(placement: extern "C" fn(Rect) -> Rect, hover: i32)
    -> *mut c_void;
    fn union_focus_window_pump(window: *mut c_void, flags: *mut u32, epoch: *mut u64) -> i32;
    fn union_focus_window_pump_b5(window: *mut c_void, flags: *mut u32, epoch: *mut u64) -> i32;
    fn union_focus_window_pump_b5_motion(
        window: *mut c_void,
        flags: *mut u32,
        epoch: *mut u64,
        expected_epoch: u64,
        sample: *mut RawFocusMotion,
    ) -> i32;
    fn union_focus_window_pump_b5_shift(
        window: *mut c_void,
        flags: *mut u32,
        epoch: *mut u64,
        expected_epoch: u64,
        edge: *mut u32,
    ) -> i32;
    fn union_focus_window_show(window: *mut c_void, state: i32) -> i32;
    fn union_focus_window_confirm_ack(
        window: *mut c_void,
        epoch: u64,
        timely: FocusBeforeDeadline,
        deadline: *const c_void,
    ) -> i32;
    fn union_focus_window_return(
        window: *mut c_void,
        epoch: u64,
        timely: FocusBeforeDeadline,
        deadline: *const c_void,
    ) -> i32;
    fn union_focus_window_disarm(window: *mut c_void) -> i32;
    fn union_focus_window_destroy(window: *mut c_void) -> i32;
}
#[derive(Default)]
struct Counts {
    callbacks: AtomicUsize,
    decoded: AtomicUsize,
    errors: AtomicUsize,
    asynchronous: AtomicUsize,
    retained: AtomicUsize,
    released: AtomicUsize,
    panics: AtomicUsize,
    shutdown_errors: AtomicUsize,
    last_callback_status: AtomicI32,
}
pub(crate) struct Image {
    pub(crate) raw: NonNull<c_void>,
    pts: i64,
    scale: i32,
    counts: Arc<Counts>,
}
// SAFETY: CVPixelBuffers are retained before handoff, never mutated, and only
// used on the main thread. CoreVideo retain/release are thread-safe.
unsafe impl Send for Image {}
impl Image {
    pub(crate) fn presentation_timestamp(&self) -> (i64, i32) {
        (self.pts, self.scale)
    }
}
impl Drop for Image {
    fn drop(&mut self) {
        // SAFETY: each Image owns exactly one retain obtained in output().
        unsafe {
            union_image_release(self.raw.as_ptr());
        }
        self.counts.released.fetch_add(1, Ordering::Relaxed);
    }
}
struct State {
    queue: CallbackQueue<Image>,
    counts: Arc<Counts>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_pump_distinguishes_close_from_local_failures() {
        assert_eq!(window_pump_result(0), Ok(true));
        assert_eq!(window_pump_result(-2), Ok(false));
        assert_eq!(window_pump_result(-5).unwrap_err(), DISCONNECT);
        for (status, message) in [
            (-10, "AppKit title bar geometry unusable"),
            (-11, "AppKit title bar content view not restored"),
            (-12, "AppKit title bar video layer binding failed"),
            (-13, "AppKit title bar exception"),
            (-14, "AppKit Sharper Fit Metal surface attachment failed"),
            (-15, "AppKit picture fitting failed"),
            (-4, "AppKit event pump failed"),
            (-99, "AppKit event pump failed"),
            (1, "AppKit event pump failed"),
        ] {
            assert_eq!(window_pump_result(status).unwrap_err(), message);
        }
    }

    #[test]
    fn b5_motion_maps_local_points_and_closed_edges_in_either_orientation() {
        let geometry = B5PointerGeometry {
            viewport: Rect {
                x: 0.0,
                y: 0.0,
                w: 100.0,
                h: 60.0,
            },
            pixels: (100, 60),
            origin: (-200, -150),
        };
        for flipped in [0, 1] {
            let motion = RawFocusMotion {
                bounds_x: -40.0,
                bounds_y: 35.0,
                width: 100.0,
                height: 60.0,
                flipped,
                present: 1,
                ..RawFocusMotion::default()
            };
            let (top, bottom) = if flipped == 1 {
                (35.0, 95.0)
            } else {
                (95.0, 35.0)
            };
            for (x, y, expected) in [
                (-40.0, top, InputEvent::Pointer { x: -200, y: -150 }),
                (60.0, bottom, InputEvent::Pointer { x: -101, y: -91 }),
            ] {
                assert_eq!(
                    geometry.map(RawFocusMotion { x, y, ..motion }),
                    Some(expected)
                );
            }
        }
    }

    #[test]
    fn b5_motion_rejects_letterbox_and_invalid_geometry() {
        let geometry = B5PointerGeometry {
            viewport: Rect {
                x: 10.0,
                y: 20.0,
                w: 80.0,
                h: 60.0,
            },
            pixels: (200, 100),
            origin: (-200, 0),
        };
        let motion = RawFocusMotion {
            x: 40.0,
            y: 110.0,
            bounds_x: -10.0,
            bounds_y: 100.0,
            width: 100.0,
            height: 100.0,
            flipped: 1,
            present: 1,
        };
        assert_eq!(geometry.map(motion), None); // outside the layout viewport
        assert_eq!(geometry.map(RawFocusMotion { y: 125.0, ..motion }), None); // letterbox
        assert_eq!(
            geometry.map(RawFocusMotion { y: 130.0, ..motion }),
            Some(InputEvent::Pointer { x: -101, y: 0 })
        ); // exact video edge
        for invalid in [
            RawFocusMotion {
                present: 0,
                ..motion
            },
            RawFocusMotion {
                present: 2,
                ..motion
            },
            RawFocusMotion {
                flipped: 2,
                ..motion
            },
            RawFocusMotion {
                x: f64::NAN,
                ..motion
            },
            RawFocusMotion {
                height: f64::INFINITY,
                ..motion
            },
            RawFocusMotion {
                width: 0.0,
                ..motion
            },
            RawFocusMotion {
                bounds_y: f64::MAX,
                ..motion
            },
        ] {
            assert_eq!(
                geometry.map(RawFocusMotion {
                    y: 130.0,
                    ..invalid
                }),
                None
            );
        }
        let inside = RawFocusMotion { y: 150.0, ..motion };
        assert!(geometry.map(inside).is_some());
        assert_eq!(
            B5PointerGeometry {
                pixels: (0, 100),
                ..geometry
            }
            .map(inside),
            None
        );
        assert_eq!(
            B5PointerGeometry {
                origin: (i32::MAX, 0),
                ..geometry
            }
            .map(inside),
            None
        );
        for invalid in [
            Rect {
                h: 0.0,
                ..geometry.viewport
            },
            Rect {
                x: f64::NAN,
                ..geometry.viewport
            },
            Rect {
                x: 30.0,
                ..geometry.viewport
            }, // extends beyond view bounds
        ] {
            assert_eq!(
                B5PointerGeometry {
                    viewport: invalid,
                    ..geometry
                }
                .map(inside),
                None
            );
        }
    }

    #[test]
    fn b5_motion_tick_preserves_focus_independently_of_the_point() {
        use union_core::{
            PROTOCOL_VERSION,
            session::{ClientOpening, ClientUpdate},
            wire::{CAP_INPUT, Control, Header, Kind, encode_control},
        };

        let instance = [1; 16];
        let session = [2; 16];
        let header = |sequence, control| {
            let length = encode_control(&control, &mut [0; 64]).unwrap().len();
            Header::new(Kind::Control, 1, sequence, length as u32).unwrap()
        };
        let welcome = Control::Welcome {
            version: PROTOCOL_VERSION,
            instance,
            session,
            capabilities: CAP_INPUT,
        };
        let mut client = ClientOpening::new([3; 16], instance, CAP_INPUT)
            .unwrap()
            .accept(&header(0, welcome), welcome)
            .unwrap();
        client.enter_focus().unwrap();
        let ack = Control::AcquireAck {
            session,
            request_id: 1,
            lease_id: 1,
        };
        assert_eq!(
            client.receive(&header(1, ack), ack),
            Ok(ClientUpdate::Acquired)
        );
        let scope = client.input_scope().unwrap();

        let geometry = B5PointerGeometry {
            viewport: Rect {
                x: 0.0,
                y: 0.0,
                w: 100.0,
                h: 100.0,
            },
            pixels: (200, 100),
            origin: (-200, -150),
        };
        let sample = RawFocusMotion {
            y: 25.0,
            width: 100.0,
            height: 100.0,
            flipped: 1,
            present: 1,
            ..RawFocusMotion::default()
        };
        let tick = |status, flags, epoch, expected_epoch, sample| {
            B5FocusTick::from_native(
                status,
                B5FocusObservation { flags, epoch },
                sample,
                expected_epoch,
                &scope,
                &geometry,
            )
        };

        for epoch in [0, 1] {
            let result = tick(0, 7, epoch, epoch, sample).unwrap();
            assert_eq!((result.focus.flags, result.focus.epoch), (7, epoch));
            let motion = result.motion.unwrap();
            assert!(std::ptr::eq(motion.scope, &scope));
            assert_eq!(motion.event, InputEvent::Pointer { x: -200, y: -150 });
        }
        for (case, flags, epoch, expected_epoch, sample) in [
            ("loss", 23, 0, 0, sample),
            ("clean leave", 13, 1, 1, sample),
            ("drag", 39, 1, 1, sample),
            ("close", 67, 1, 1, sample),
            ("unknown flag", 135, 1, 1, sample),
            ("caller epoch stale", 7, 1, 0, sample),
            ("observation epoch stale", 7, 0, 1, sample),
            ("absent", 7, 1, 1, RawFocusMotion::default()),
            (
                "invalid",
                7,
                1,
                1,
                RawFocusMotion {
                    x: f64::NAN,
                    ..sample
                },
            ),
            ("letterboxed", 7, 1, 1, RawFocusMotion { y: 24.0, ..sample }),
        ] {
            let result = tick(0, flags, epoch, expected_epoch, sample).unwrap();
            assert_eq!(
                (result.focus.flags, result.focus.epoch),
                (flags, epoch),
                "{case}"
            );
            assert!(result.motion.is_none(), "{case}");
        }
        // Even eligible-looking output from a failed FFI call is not a tick.
        assert_eq!(
            tick(-2, 7, 1, 1, sample).err().as_deref(),
            Some("B5 focus window motion pump: OSStatus -2")
        );
    }

    #[test]
    fn live_window_selects_the_requested_placement_callback_without_ui() {
        let visible = Rect {
            x: -1800.0,
            y: 38.0,
            w: 1600.0,
            h: 850.0,
        };
        for (half, x) in [(ScreenHalf::Left, -1800.0), (ScreenHalf::Right, -1000.0)] {
            let place = live_window_placement(half);
            assert_eq!(
                place(visible),
                Rect {
                    x,
                    w: 800.0,
                    ..visible
                }
            );
            assert_eq!(place(Rect { w: 0.0, ..visible }).w, 0.0);
        }
    }

    #[test]
    fn fixture_probe_rejects_duration_and_fixture_before_native_work() {
        for seconds in [0, 31, u32::MAX] {
            assert_eq!(
                run_fixture_probe(&[], seconds, true).unwrap_err(),
                "seconds must be 1..30"
            );
        }
        for seconds in [1, 30] {
            assert_eq!(
                run_fixture_probe(&[], seconds, true).unwrap_err(),
                "empty or oversized Annex B input"
            );
        }
    }

    unsafe extern "C" {
        fn CVPixelBufferCreate(
            allocator: *const c_void,
            width: usize,
            height: usize,
            pixel_format: u32,
            attributes: *const c_void,
            out: *mut *mut c_void,
        ) -> i32;
    }

    struct TestImage(NonNull<c_void>);
    impl TestImage {
        fn new() -> Self {
            let mut raw = std::ptr::null_mut();
            // SAFETY: valid out parameter; no IOSurface attributes or decoder.
            let status = unsafe {
                CVPixelBufferCreate(
                    std::ptr::null(),
                    2,
                    2,
                    u32::from_be_bytes(*b"BGRA"),
                    std::ptr::null(),
                    &mut raw,
                )
            };
            assert_eq!(status, 0);
            Self(NonNull::new(raw).unwrap())
        }
    }
    impl Drop for TestImage {
        fn drop(&mut self) {
            // SAFETY: release the test's create retain, not the callback's.
            unsafe { union_image_release(self.0.as_ptr()) };
        }
    }

    #[test]
    fn interrupted_callback_never_queues_or_owns_an_image() {
        let state = State {
            queue: CallbackQueue::new(1),
            counts: Arc::default(),
        };
        let context = std::ptr::from_ref(&state).cast_mut().cast();
        let good = TestImage::new();
        let good_ptr = good.0;
        output(context, 0, 0, good_ptr.as_ptr(), 0, MICROSECOND_SCALE);
        drop(good);
        let last_good = state.queue.pop().unwrap();

        let interrupted = TestImage::new();
        output(
            context,
            0,
            DECODE_ASYNCHRONOUS | DECODE_FRAME_INTERRUPTED,
            interrupted.0.as_ptr(),
            33_333,
            MICROSECOND_SCALE,
        );
        drop(interrupted);
        let counts = &state.counts;
        let load = |c: &AtomicUsize| c.load(Ordering::Acquire);
        assert_eq!(load(&counts.callbacks), 2);
        assert_eq!(load(&counts.asynchronous), 1);
        assert_eq!(load(&counts.errors), 1, "interrupted callback must fail");
        assert_eq!(load(&counts.decoded), 1);
        assert_eq!(load(&counts.retained), 1);
        assert_eq!(load(&counts.released), 0);
        assert_eq!(load(&counts.panics), 0);
        assert!(state.queue.pop().is_none());
        assert_eq!(last_good.raw, good_ptr);

        // Synchronous fault injection has returned. Close the queue just as
        // retirement does after native drain, then release the last good owner.
        state.queue.close();
        drop(last_good);
        assert_eq!(load(&counts.released), 1);
        assert_eq!(load(&state.queue.overflow), 0);
        assert_eq!(load(&state.queue.after_close), 0);
    }
}

extern "C" fn output(
    context: *mut c_void,
    status: i32,
    flags: u32,
    image: *mut c_void,
    pts: i64,
    scale: i32,
) {
    // SAFETY: Arc<State> is stable and alive through wait + invalidate, including
    // error paths. No callback can run after decoder destruction returns.
    let state = unsafe { &*context.cast::<State>() };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        state.counts.callbacks.fetch_add(1, Ordering::Relaxed);
        if flags & DECODE_ASYNCHRONOUS != 0 {
            state.counts.asynchronous.fetch_add(1, Ordering::Relaxed);
        }
        // Interrupted output may be non-null but contain only black pixels.
        if status != 0
            || flags & (DECODE_FRAME_DROPPED | DECODE_FRAME_INTERRUPTED) != 0
            || scale <= 0
        {
            state
                .counts
                .last_callback_status
                .store(status, Ordering::Relaxed);
            state.counts.errors.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let Some(raw) = NonNull::new(image) else {
            state.counts.errors.fetch_add(1, Ordering::Relaxed);
            return;
        };
        // SAFETY: borrowed callback image is valid until callback returns. Retain
        // now; the queue's Image owns it beyond that native borrowed lifetime.
        unsafe {
            union_image_retain(raw.as_ptr());
        }
        state.counts.retained.fetch_add(1, Ordering::Relaxed);
        state.counts.decoded.fetch_add(1, Ordering::Relaxed);
        state.queue.push(Image {
            raw,
            pts,
            scale,
            counts: state.counts.clone(),
        });
    }));
    if result.is_err() {
        state.counts.panics.fetch_add(1, Ordering::Relaxed);
    }
}
struct Decoder {
    raw: Option<NonNull<c_void>>,
    state: Arc<State>,
    invalidation_completed: bool,
    _main: PhantomData<Rc<()>>,
}
impl Decoder {
    fn new(
        vps: Option<&[u8]>,
        sps: &[u8],
        pps: &[u8],
        dimensions: Option<(u16, u16)>,
        state: Arc<State>,
    ) -> Result<Self, String> {
        let (mut status, mut hardware) = (-1, 0);
        let (width, height) = dimensions.unwrap_or_default();
        let (vps, vps_len) = vps.map_or((std::ptr::null(), 0), |v| (v.as_ptr(), v.len()));
        // SAFETY: validated nonempty parameter slices live for this call and
        // CoreMedia copies them. State stays live for the complete session.
        let raw = unsafe {
            union_decoder_create(
                vps,
                vps_len,
                sps.as_ptr(),
                sps.len(),
                pps.as_ptr(),
                pps.len(),
                u32::from(width),
                u32::from(height),
                output,
                Arc::as_ptr(&state).cast_mut().cast(),
                &mut status,
                &mut hardware,
            )
        };
        let raw = NonNull::new(raw)
            .ok_or_else(|| format!("hardware-required decoder create failed: OSStatus {status}"))?;
        let mut decoder = Self {
            raw: Some(raw),
            state,
            invalidation_completed: false,
            _main: PhantomData,
        };
        if hardware != 1 {
            decoder.shutdown()?;
            return Err("hardware verification returned false".into());
        }
        Ok(decoder)
    }
    fn submit(&self, bytes: &[u8], pts: i64, duration: i64, scale: i32) -> Result<(), String> {
        // SAFETY: live session, bounded bytes copied into a CMBlockBuffer by the
        // bridge; native code does not retain a borrowed Vec pointer.
        let status = unsafe {
            union_decoder_submit(
                self.raw.unwrap().as_ptr(),
                bytes.as_ptr(),
                bytes.len(),
                pts,
                duration,
                scale,
            )
        };
        check(status, "VTDecompressionSessionDecodeFrame")
    }
    fn wait(&self) -> Result<(), String> {
        // SAFETY: live session and still-owned callback context on the decoder owner.
        check(
            unsafe { union_decoder_wait(self.raw.unwrap().as_ptr()) },
            "VTDecompressionSessionWaitForAsynchronousFrames",
        )
    }
    fn shutdown(&mut self) -> Result<(), String> {
        if let Some(raw) = self.raw.take() {
            let mut invalidated = 0;
            // SAFETY: unique native handle and live out parameter. Wait,
            // invalidate and release all precede dropping the callback State.
            let status = unsafe { union_decoder_destroy(raw.as_ptr(), &mut invalidated) };
            self.invalidation_completed = invalidated != 0;
            if status != 0 {
                self.state
                    .counts
                    .shutdown_errors
                    .fetch_add(1, Ordering::Relaxed);
            }
            check(status, "decoder quiescent shutdown")?;
        }
        Ok(())
    }
}
impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

/// Same hardware decoder and retained callback as the finite probe, but
/// one ordered sample and one callback slot per binding, with no UI.
pub(crate) struct StreamDecoder {
    decoder: Decoder,
    completed: usize,
    sample_waits: usize,
    final_drain_ok: bool,
}
impl StreamDecoder {
    pub(crate) fn open(config: CodecConfig<'_>) -> Result<Self, String> {
        let meta = config.meta();
        let state = Arc::new(State {
            queue: CallbackQueue::new(1),
            counts: Arc::default(),
        });
        Ok(Self {
            decoder: Decoder::new(
                config.vps(),
                config.sps(),
                config.pps(),
                Some((meta.width, meta.height)),
                state,
            )?,
            completed: 0,
            sample_waits: 0,
            final_drain_ok: false,
        })
    }
}
impl DecodeBackend for StreamDecoder {
    type Image = Image;

    fn submit(&mut self, bytes: &[u8], timing: Timing) -> Result<(), String> {
        self.decoder
            .submit(bytes, timing.pts_us, timing.duration_us, MICROSECOND_SCALE)
    }

    fn complete(&mut self, timing: Timing) -> Result<Image, String> {
        self.decoder.wait()?;
        self.sample_waits += 1;
        let stats = self.stats();
        if stats.callbacks != self.completed + 1
            || stats.decoded != self.completed + 1
            || stats.queue_overflow != 0
            || stats.callback_errors != 0
            || stats.callback_panics != 0
        {
            return Err(format!(
                "expected one successful callback for the ordered sample: {stats:?}"
            ));
        }
        let image = self
            .decoder
            .state
            .queue
            .pop()
            .ok_or("missing completed image")?;
        if i128::from(image.pts) * i128::from(MICROSECOND_SCALE)
            != i128::from(timing.pts_us) * i128::from(image.scale)
        {
            return Err(
                "VideoToolbox completion timestamp disagrees with submitted decoder PTS".into(),
            );
        }
        self.completed += 1;
        Ok(image)
    }

    fn shutdown(&mut self) -> Result<(), String> {
        let result = self.decoder.shutdown();
        self.final_drain_ok = result.is_ok();
        self.decoder.state.queue.close();
        result
    }

    fn stats(&self) -> NativeStats {
        let state = &self.decoder.state;
        let load = |c: &AtomicUsize| c.load(Ordering::Acquire);
        NativeStats {
            hardware_verified: true, // Decoder::new requires native readback before returning.
            decoded: load(&state.counts.decoded),
            callbacks: load(&state.counts.callbacks),
            asynchronous_callbacks: load(&state.counts.asynchronous),
            callback_errors: load(&state.counts.errors),
            last_callback_status: state.counts.last_callback_status.load(Ordering::Acquire),
            callback_panics: load(&state.counts.panics),
            callback_after_close: load(&state.queue.after_close),
            queue_overflow: load(&state.queue.overflow),
            retained: load(&state.counts.retained),
            released: load(&state.counts.released),
            sample_waits: self.sample_waits,
            final_drain_ok: self.final_drain_ok,
            invalidation_completed: self.decoder.invalidation_completed,
        }
    }
}

mod input_window;
pub use input_window::{HandoffReport, InputWindow, PairedInput};

struct Window {
    raw: Option<NonNull<c_void>>,
    pending: RefCell<Option<Image>>,
    _main: PhantomData<Rc<()>>,
}
enum WindowKind {
    Fixture,
    TypedLoopback,
    InputLab,
    LiveControl(ScreenHalf),
    LiveView(ScreenHalf),
    #[allow(dead_code, reason = "the private paired trial has no entry yet")]
    ShiftTrial(ScreenHalf, B5TrialFinish),
}

// A synchronous, non-panicking placement callback. Rect is passed and returned
// by value; no Rust data or callback is retained. An empty frame means reject.
extern "C" fn live_window_frame<const LEFT: bool>(visible: Rect) -> Rect {
    let half = if LEFT {
        ScreenHalf::Left
    } else {
        ScreenHalf::Right
    };
    half.frame(visible).unwrap_or(Rect {
        x: 0.0,
        y: 0.0,
        w: 0.0,
        h: 0.0,
    })
}

fn live_window_placement(half: ScreenHalf) -> extern "C" fn(Rect) -> Rect {
    match half {
        ScreenHalf::Left => live_window_frame::<true>,
        ScreenHalf::Right => live_window_frame::<false>,
    }
}

/// Internal to the separate, opt-in focus probe binary mode. No renderer.
#[doc(hidden)]
pub struct FocusWindow(NonNull<c_void>, PhantomData<Rc<()>>);

// UnionFocusMotion in probe.m. No Rust enum, bool or scope crosses the ABI.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RawFocusMotion {
    x: f64,
    y: f64,
    bounds_x: f64,
    bounds_y: f64,
    width: f64,
    height: f64,
    flipped: u32,
    present: u32,
}

/// The current rendered video's aspect-fit container, in content-local,
/// top-left logical points (not the already fitted image or backing pixels).
/// Its pixel dimensions and signed host origin come from trusted display state.
pub(crate) struct B5PointerGeometry {
    pub viewport: Rect,
    pub pixels: (u32, u32),
    pub origin: (i32, i32),
}

#[allow(dead_code, reason = "the B5 scheduler is not wired in this slice")]
pub(crate) struct B5ScopedInput<'scope> {
    pub scope: &'scope ClientInputScope,
    pub event: InputEvent,
}

pub(crate) type B5PointerMotion<'scope> = B5ScopedInput<'scope>;

/// Native lifecycle and veto bits, independent of data and caller epoch.
/// The epoch can be zero in a valid observation; interpret it with the flags.
#[derive(Debug)]
pub(crate) struct B5FocusObservation {
    pub flags: u32,
    pub epoch: u64,
}

#[allow(dead_code, reason = "the B5 scheduler is not wired in this slice")]
pub(crate) struct B5FocusTick<'scope> {
    pub focus: B5FocusObservation,
    pub motion: Option<B5PointerMotion<'scope>>,
}

// The bridge's exact positive states (confirmed and owned) and close bit.
const B5_OWNED_INSIDE: u32 = 7;
const B5_OWNED_EXITED: u32 = 13;
const B5_WINDOW_CLOSED: u32 = 64;

impl<'scope> B5FocusTick<'scope> {
    fn from_native(
        status: i32,
        focus: B5FocusObservation,
        sample: RawFocusMotion,
        expected_epoch: u64,
        scope: &'scope ClientInputScope,
        geometry: &B5PointerGeometry,
    ) -> Result<Self, String> {
        check(status, "B5 focus window motion pump")?;
        // Match the native confirmed/inside/owned bits exactly: no veto or
        // unknown bit is compatible with a point, even when present is set.
        let motion = if focus.flags == B5_OWNED_INSIDE && focus.epoch == expected_epoch {
            geometry
                .map(sample)
                .map(|event| B5PointerMotion { scope, event })
        } else {
            None
        };
        Ok(Self { focus, motion })
    }
}

#[derive(Debug)]
#[must_use = "handle the observed stop or failure before further input"]
#[allow(
    dead_code,
    reason = "the future owner does not consume this result yet"
)]
pub(crate) enum B5InputOutcome {
    NoAcknowledgedScope,
    NoSample,
    /// One local record acceptance, not evidence of host receipt or application.
    AcceptedLocally,
    /// One local record acceptance for the named Shift edge, not host receipt.
    ShiftAcceptedLocally(B5ShiftEdge),
    /// A local tap request accepted by the writer, not a native edge or guest receipt.
    TapAcceptedLocally,
    /// A valid Shift sample on a turn that did not attempt a write.
    ShiftObserved(B5ShiftEdge),
    UnexpectedShiftEdge {
        expected: B5ShiftEdge,
        observed: B5ShiftEdge,
    },
    FocusVeto(B5FocusObservation),
    Exited,
    WindowClosed,
    NativeFailure(String),
    LatchedVeto,
    /// Initial sender guard veto: no reservation or write, still locally live.
    GuardVetoLive,
    /// The pending operation was dropped before returning; never retry it.
    PendingAbandoned,
    WriteFailed(SessionFailure),
}

pub(crate) type B5PointerOutcome = B5InputOutcome;

impl B5InputOutcome {
    fn from_write(
        result: Poll<Result<(), SessionFailure>>,
        is_live: impl FnOnce() -> bool,
    ) -> Self {
        match result {
            Poll::Pending => Self::PendingAbandoned,
            Poll::Ready(Ok(())) => Self::AcceptedLocally,
            Poll::Ready(Err(SessionFailure::LocalInputVeto)) if is_live() => Self::GuardVetoLive,
            Poll::Ready(Err(error)) => Self::WriteFailed(error),
        }
    }
}

fn poll_b5_pointer_write<F: Future>(cx: &mut Context<'_>, write: F) -> Poll<F::Output> {
    // This is a synchronous scheduler turn, not an awaited Pending. The
    // pinned future drops here before the caller can inspect the result.
    pin!(write).poll(cx)
}

fn b5_pointer_turn(
    scope: Option<ClientInputScope>,
    expected_epoch: u64,
    veto: &Cell<bool>,
    pump: impl for<'scope> FnOnce(&'scope ClientInputScope) -> Result<B5FocusTick<'scope>, String>,
    attempt: impl FnOnce(B5PointerMotion<'_>) -> B5PointerOutcome,
) -> B5PointerOutcome {
    b5_input_turn(
        scope,
        expected_epoch,
        veto,
        |scope| {
            let B5FocusTick { focus, motion } = pump(scope)?;
            Ok((focus, motion))
        },
        attempt,
    )
}

fn b5_input_turn(
    scope: Option<ClientInputScope>,
    expected_epoch: u64,
    veto: &Cell<bool>,
    pump: impl for<'scope> FnOnce(
        &'scope ClientInputScope,
    )
        -> Result<(B5FocusObservation, Option<B5ScopedInput<'scope>>), String>,
    attempt: impl FnOnce(B5ScopedInput<'_>) -> B5InputOutcome,
) -> B5InputOutcome {
    let Some(scope) = scope else {
        return B5InputOutcome::NoAcknowledgedScope;
    };
    if veto.get() {
        return B5InputOutcome::LatchedVeto;
    }
    let (focus, sample) = match pump(&scope) {
        Ok(tick) => tick,
        Err(error) => return B5InputOutcome::NativeFailure(error),
    };
    // No sample says nothing about authority. Interpret the independent native
    // observation first; do not settle or rearm the owner's focus policy here.
    match focus.flags {
        flags if flags & B5_WINDOW_CLOSED != 0 => return B5InputOutcome::WindowClosed,
        B5_OWNED_EXITED if focus.epoch == expected_epoch => return B5InputOutcome::Exited,
        B5_OWNED_INSIDE if focus.epoch == expected_epoch => (),
        _ => return B5InputOutcome::FocusVeto(focus),
    }
    match sample {
        Some(sample) => attempt(sample),
        None if veto.get() => B5InputOutcome::LatchedVeto,
        None => B5InputOutcome::NoSample,
    }
}

fn send_b5_input_once(
    client: &mut ClientConnection,
    sample: B5ScopedInput<'_>,
    veto: &Cell<bool>,
    cx: &mut Context<'_>,
) -> B5InputOutcome {
    let result = poll_b5_pointer_write(
        cx,
        client.send_input(sample.scope, sample.event, || !veto.get()),
    );
    B5InputOutcome::from_write(result, || client.live_info().is_some())
}

// Only these discriminants cross the FFI; no key code or modifier state does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum B5ShiftEdge {
    Down,
    Up,
}

#[derive(Clone, Copy)]
#[allow(
    dead_code,
    reason = "no runtime caller before separate paired trial review"
)]
pub(crate) enum B5ShiftTurn {
    Expect(B5ShiftEdge),
    ObserveOnly,
}

struct B5ShiftTick {
    focus: B5FocusObservation,
    edge: Option<B5ShiftEdge>,
}

impl B5ShiftTick {
    fn from_native(status: i32, focus: B5FocusObservation, edge: u32) -> Result<Self, String> {
        check(status, "B5 focus window Left Shift pump")?;
        let edge = match edge {
            0 => None,
            1 => Some(B5ShiftEdge::Down),
            2 => Some(B5ShiftEdge::Up),
            _ => return Err("invalid B5 Left Shift sample".into()),
        };
        Ok(Self { focus, edge })
    }
}

fn b5_shift_turn(
    scope: Option<ClientInputScope>,
    expected_epoch: u64,
    veto: &Cell<bool>,
    turn: B5ShiftTurn,
    pump: impl FnOnce() -> Result<B5ShiftTick, String>,
    attempt: impl FnOnce(B5ScopedInput<'_>) -> B5InputOutcome,
) -> B5InputOutcome {
    // The sample and edge are scoped to this synchronous turn. Interpret
    // lifecycle first even when observing without a write.
    let observed_edge = Cell::new(None);
    b5_input_turn(
        scope,
        expected_epoch,
        veto,
        |scope| {
            // kVK_Shift, checked against the installed SDK in probe.m. This is
            // deliberately not an entry point for arbitrary ANSI key codes.
            const LEFT_SHIFT: Key = match translate_ansi_key_code(0x38) {
                Some(key) => key,
                None => panic!("missing physical Left Shift mapping"),
            };
            let B5ShiftTick { focus, edge } = pump()?;
            let sample = edge.map(|edge| {
                observed_edge.set(Some(edge));
                let key = HeldInput::Key(LEFT_SHIFT);
                let event = match edge {
                    B5ShiftEdge::Down => InputEvent::Down(key),
                    B5ShiftEdge::Up => InputEvent::Up(key),
                };
                B5ScopedInput { scope, event }
            });
            Ok((focus, sample))
        },
        |sample| {
            if veto.get() {
                return B5InputOutcome::LatchedVeto;
            }
            let observed = observed_edge
                .get()
                .expect("only a Shift edge forms a sample");
            match turn {
                B5ShiftTurn::ObserveOnly => B5InputOutcome::ShiftObserved(observed),
                B5ShiftTurn::Expect(expected) if expected != observed => {
                    B5InputOutcome::UnexpectedShiftEdge { expected, observed }
                }
                B5ShiftTurn::Expect(_) => match attempt(sample) {
                    B5InputOutcome::AcceptedLocally => {
                        B5InputOutcome::ShiftAcceptedLocally(observed)
                    }
                    outcome => outcome,
                },
            }
        },
    )
}

// Obtain a writer only after the actual viewer pump returns. The resolved
// writer may borrow the exact client, but native dispatch never sees it.
fn b5_viewer_shift_turn<W>(
    ack: Option<(&ClientInputScope, u64)>,
    veto: &Cell<bool>,
    turn: B5ShiftTurn,
    pump: impl FnOnce(u64) -> Result<B5ShiftTick, String>,
    writer_after_pump: impl FnOnce() -> Option<W>,
) -> B5InputOutcome
where
    W: for<'scope> FnOnce(B5ScopedInput<'scope>) -> B5InputOutcome,
{
    let Some((scope, epoch)) = ack else {
        return B5InputOutcome::NoAcknowledgedScope;
    };
    let writer = RefCell::new(None::<W>);
    b5_shift_turn(
        Some(scope.clone()),
        epoch,
        veto,
        turn,
        || {
            let tick = pump(epoch)?;
            let resolved = writer_after_pump();
            if resolved.is_none() {
                veto.set(true);
            }
            *writer.borrow_mut() = resolved;
            Ok(tick)
        },
        |sample| match writer.borrow_mut().take() {
            Some(write) => write(sample),
            None => B5InputOutcome::LatchedVeto,
        },
    )
}

impl B5PointerGeometry {
    fn map(&self, motion: RawFocusMotion) -> Option<InputEvent> {
        if motion.present != 1 || motion.flipped > 1 {
            return None;
        }
        fn local_axis(point: f64, start: f64, size: f64, reverse: bool) -> Option<f64> {
            let end = start + size;
            if ![point, start, end].into_iter().all(f64::is_finite)
                || end <= start
                || point < start
                || point > end
            {
                return None;
            }
            // Preserve the closed edge even when origin + size rounded.
            let local = if reverse {
                if point == start { size } else { end - point }
            } else if point == end {
                size
            } else {
                point - start
            };
            (0.0..=size).contains(&local).then_some(local)
        }
        let x = local_axis(motion.x, motion.bounds_x, motion.width, false)?;
        let y = local_axis(
            motion.y,
            motion.bounds_y,
            motion.height,
            motion.flipped == 0,
        )?;
        if self.viewport.x < 0.0
            || self.viewport.y < 0.0
            || self.viewport.x + self.viewport.w > motion.width
            || self.viewport.y + self.viewport.h > motion.height
        {
            return None;
        }
        let (x, y) = map_pointer(self.viewport, self.pixels, self.origin, (x, y))?;
        Some(InputEvent::Pointer { x, y })
    }
}

#[doc(hidden)]
#[repr(i32)]
pub enum FocusIndicator {
    WaitingForAck = 2,
    Releasing = 4,
    Released = 5,
    Stopped = 6,
}

// The only Rust callback at native admission: an immutable clock check, no
// transport, policy, UI or owner reentry. Native does not retain it or its data.
extern "C" fn focus_before_deadline(raw: *const c_void) -> bool {
    std::panic::catch_unwind(|| {
        // SAFETY: the focus effect call lends a live Instant synchronously.
        Instant::now() < unsafe { *raw.cast::<Instant>() }
    })
    .unwrap_or(false)
}

fn focus_effect_result(status: i32, effect: &str) -> Result<bool, String> {
    match status {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(format!("{effect} failed: {status}")),
    }
}

impl FocusWindow {
    pub fn new(hover: bool) -> Result<Self, String> {
        // SAFETY: bridge checks the main thread; callback is synchronous and
        // non-panicking. The resulting owner is neither Send nor Sync.
        let raw = unsafe {
            union_focus_window_create(live_window_placement(ScreenHalf::Right), i32::from(hover))
        };
        Ok(Self(
            NonNull::new(raw).ok_or("AppKit focus window creation failed")?,
            PhantomData,
        ))
    }

    pub fn pump(&self) -> Result<(u32, u64), String> {
        let mut flags = 0;
        let mut epoch = 0;
        // SAFETY: live, retained main-thread handle and writable out parameters.
        let status = unsafe { union_focus_window_pump(self.0.as_ptr(), &mut flags, &mut epoch) };
        check(status, "focus window pump")?;
        Ok((flags, epoch))
    }

    /// Opt in on every tick of an owned B5 window; do not mix with `pump`.
    /// Stop ordinary work on loss (including a local pause) or native error,
    /// before settling and closing the session on the serialized scheduler.
    #[allow(dead_code, reason = "the B5 scheduler is not wired in this slice")]
    pub(crate) fn pump_b5(&self) -> Result<(u32, u64), String> {
        let mut flags = 0;
        let mut epoch = 0;
        // SAFETY: live, retained main-thread handle and writable out parameters.
        let status = unsafe { union_focus_window_pump_b5(self.0.as_ptr(), &mut flags, &mut epoch) };
        check(status, "B5 focus window pump")?;
        Ok((flags, epoch))
    }

    /// Explicit B5-only tick. The focus observation does not depend on getting
    /// a point. Motion uses the given lease scope, expected observer epoch and
    /// current rendered layout. No existing mode enables mouse-moved delivery.
    /// A result is not a permit to send later: fresh local vetoes and guarded
    /// transport remain separate.
    #[allow(dead_code, reason = "the B5 scheduler is not wired in this slice")]
    pub(crate) fn pump_b5_with_motion<'scope>(
        &self,
        scope: &'scope ClientInputScope,
        expected_epoch: u64,
        geometry: B5PointerGeometry,
    ) -> Result<B5FocusTick<'scope>, String> {
        let mut flags = 0;
        let mut epoch = 0;
        let mut sample = RawFocusMotion::default();
        // SAFETY: live, retained main-thread handle and writable POD outputs.
        let status = unsafe {
            union_focus_window_pump_b5_motion(
                self.0.as_ptr(),
                &mut flags,
                &mut epoch,
                expected_epoch,
                &mut sample,
            )
        };
        B5FocusTick::from_native(
            status,
            B5FocusObservation { flags, epoch },
            sample,
            expected_epoch,
            scope,
            &geometry,
        )
    }

    /// One turn for a separately opted-in click owner, after native confirmation
    /// and a matching ACK for this episode on `client`. The owner supplies the
    /// confirmed native epoch and trusted currently shown geometry for this
    /// turn, applies ready control updates first, and latches local vetoes for
    /// this episode without reentering or driving control during the pump.
    ///
    /// Drive this from the existing client's Tokio scheduler context. Poll
    /// one guarded record once; ready short writes may progress within that
    /// poll. On Pending the armed-operation drop retires this exact client.
    /// The caller owns lifecycle/cleanup and must not continue on a stop.
    /// This observes neither an unapplied peer update nor host input effects.
    #[allow(dead_code, reason = "no runtime caller before separate viewer opt-in")]
    pub(crate) fn send_b5_pointer_turn(
        &self,
        client: &mut ClientConnection,
        confirmed_epoch: u64,
        geometry: B5PointerGeometry,
        veto: &Cell<bool>,
        cx: &mut Context<'_>,
    ) -> B5PointerOutcome {
        let scope = client.input_scope();
        b5_pointer_turn(
            scope,
            confirmed_epoch,
            veto,
            |scope| self.pump_b5_with_motion(scope, confirmed_epoch, geometry),
            |motion| send_b5_input_once(client, motion, veto, cx),
        )
    }

    fn pump_b5_with_shift(&self, confirmed_epoch: u64) -> Result<B5ShiftTick, String> {
        let mut flags = 0;
        let mut epoch = 0;
        let mut edge = 0;
        // SAFETY: live, retained main-thread handle and writable POD outputs.
        let status = unsafe {
            union_focus_window_pump_b5_shift(
                self.0.as_ptr(),
                &mut flags,
                &mut epoch,
                confirmed_epoch,
                &mut edge,
            )
        };
        B5ShiftTick::from_native(status, B5FocusObservation { flags, epoch }, edge)
    }

    /// One explicitly opted-in Left Shift turn, only after the actual click,
    /// native confirmation, and a matching ACK on this client for that episode.
    /// Apply ready control updates first. The caller selects the expected edge
    /// or observation only and owns phase changes and settlement. Do not mix in
    /// other pumps, or continue on a stop or unexpected edge. A pending guarded
    /// write is dropped, never resumed or restamped.
    #[allow(
        dead_code,
        reason = "no runtime caller before separate paired trial review"
    )]
    pub(crate) fn send_b5_shift_turn(
        &self,
        client: &mut ClientConnection,
        confirmed_epoch: u64,
        veto: &Cell<bool>,
        turn: B5ShiftTurn,
        cx: &mut Context<'_>,
    ) -> B5InputOutcome {
        let scope = client.input_scope();
        b5_shift_turn(
            scope,
            confirmed_epoch,
            veto,
            turn,
            || self.pump_b5_with_shift(confirmed_epoch),
            |edge| send_b5_input_once(client, edge, veto, cx),
        )
    }

    pub fn show(&self, indicator: FocusIndicator) -> Result<(), String> {
        // SAFETY: live main-thread handle and enum matching the bridge's states.
        let status = unsafe { union_focus_window_show(self.0.as_ptr(), indicator as i32) };
        check(status, "focus window status")
    }

    /// Call only after a matched client ACK and host grant. `None` means green
    /// was published; `Some` carries the first rejecting native check.
    pub fn confirm_ack(
        &self,
        epoch: u64,
        deadline: Instant,
    ) -> Result<Option<&'static str>, String> {
        // SAFETY: live main-thread handle, deadline borrowed for this call only.
        let status = unsafe {
            union_focus_window_confirm_ack(
                self.0.as_ptr(),
                epoch,
                focus_before_deadline,
                std::ptr::from_ref(&deadline).cast(),
            )
        };
        // UnionFocusAdmission in the native bridge. Only the exact admitted
        // code can publish the probe's acknowledged lease state.
        match status {
            1 => Ok(None),
            2 => Ok(Some("indicator_unavailable")),
            3 => Ok(Some("focus_ineligible")),
            4 => Ok(Some("pending_event")),
            5 => Ok(Some("observer_uncertain")),
            6 => Ok(Some("deadline_expired")),
            _ => Err(format!("focus ACK publication failed: {status}")),
        }
    }

    /// Call inline only after matched handoff settlement. `true` is a request,
    /// not an observation of activation.
    pub fn request_previous_app(&self, epoch: u64, deadline: Instant) -> Result<bool, String> {
        // SAFETY: live main-thread handle, deadline borrowed for this call only.
        let status = unsafe {
            union_focus_window_return(
                self.0.as_ptr(),
                epoch,
                focus_before_deadline,
                std::ptr::from_ref(&deadline).cast(),
            )
        };
        focus_effect_result(status, "focus return request")
    }

    pub fn disarm(&self) -> Result<(), String> {
        // SAFETY: live, retained main-thread handle.
        let status = unsafe { union_focus_window_disarm(self.0.as_ptr()) };
        check(status, "focus window disarm")
    }

    pub fn dispose(self) -> Result<(), String> {
        let this = std::mem::ManuallyDrop::new(self);
        // SAFETY: consume the unique main-thread handle exactly once.
        let status = unsafe { union_focus_window_destroy(this.0.as_ptr()) };
        if status == -3 {
            return Err(
                "focus workspace observer did not quiesce before its shutdown deadline".into(),
            );
        }
        check(status, "focus window shutdown")
    }
}

impl Drop for FocusWindow {
    fn drop(&mut self) {
        // SAFETY: on the main thread; self still owns the unique retain.
        unsafe {
            union_focus_window_destroy(self.0.as_ptr());
        }
    }
}

impl Window {
    fn new(kind: WindowKind) -> Result<Self, String> {
        // SAFETY: the bridge rejects calls off the AppKit main thread before
        // creating window state. This owner is !Send and !Sync.
        let raw = unsafe {
            match kind {
                WindowKind::Fixture => union_window_create(),
                WindowKind::TypedLoopback => union_window_stream_create(),
                WindowKind::InputLab => input_window::create(ScreenHalf::Right, false),
                WindowKind::LiveControl(half) => input_window::create(half, true),
                WindowKind::LiveView(half) => union_window_view_create(live_window_placement(half)),
                WindowKind::ShiftTrial(half, finish) => union_window_trial_create(
                    live_window_placement(half),
                    finish.tap_source().map_or(0, |source| source as i32),
                ),
            }
        };
        Ok(Self {
            raw: Some(NonNull::new(raw).ok_or("AppKit probe window creation failed")?),
            pending: RefCell::new(None),
            _main: PhantomData,
        })
    }
    fn poll(&self) -> Result<(i32, bool), String> {
        let mut displayed = 0;
        // SAFETY: unique main-thread window handle and valid output pointer.
        let status = unsafe { union_window_poll(self.raw.unwrap().as_ptr(), &mut displayed) };
        if status < 0 {
            return Err(format!("native renderer/window poll failed: {status}"));
        }
        Ok((status, displayed == 1))
    }
    fn enqueue_image(
        &self,
        image: &Image,
        duration: i64,
        duration_scale: i32,
        stamp: PictureStamp,
    ) -> Result<EnqueueStatus, String> {
        let mut mode = 0;
        // SAFETY: window, retained image and mode out-pointer are live.
        // The native renderer retains any source used after this call.
        let status = unsafe {
            union_window_enqueue(
                self.raw.unwrap().as_ptr(),
                image.raw.as_ptr(),
                image.pts,
                image.scale,
                duration,
                duration_scale,
                stamp,
                &mut mode,
            )
        };
        match status {
            0 => Ok(EnqueueStatus::Enqueued(mode)),
            1 => Ok(EnqueueStatus::Busy),
            2 => Ok(EnqueueStatus::Started),
            3 => Ok(EnqueueStatus::NoDrawable),
            _ => Err(format!("native image sample enqueue failed: {status}")),
        }
    }
    fn shutdown(&mut self) -> Result<(), String> {
        self.pending.get_mut().take();
        if let Some(raw) = self.raw.take() {
            // SAFETY: unique main-thread window; detach/close and consume once.
            let status = unsafe { union_window_destroy(raw.as_ptr()) };
            check(status, "window shutdown")?;
        }
        Ok(())
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}
impl PresentationRenderer for Window {
    fn enqueue(
        &mut self,
        frame: DecodedFrame<'_>,
        stamp: PictureStamp,
    ) -> Result<EnqueueStatus, String> {
        // VideoToolbox may return an equivalent PTS in a different timescale.
        self.enqueue_image(
            frame.image,
            i64::from(frame.meta.duration_us),
            MICROSECOND_SCALE,
            stamp,
        )
    }

    fn flush(&mut self) -> Result<bool, String> {
        // SAFETY: live main-thread owner; the bridge owns its completion state.
        let status = unsafe { union_window_stream_flush(self.raw.unwrap().as_ptr()) };
        match status {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(format!("renderer image removal failed: {status}")),
        }
    }

    fn observe_image(&mut self) -> Result<ImageObservation, String> {
        let mut displayed = PictureStamp::default();
        // SAFETY: live main-thread owner and valid output pointer. No AppKit
        // dispatch here; the bridge releases the optional observation retain.
        let status = unsafe { union_window_observe(self.raw.unwrap().as_ptr(), &mut displayed) };
        if status < 0 {
            return Err(format!("renderer observation failed: {status}"));
        }
        Ok(if displayed.number == 0 {
            ImageObservation::Missing
        } else {
            ImageObservation::Displayed(displayed)
        })
    }
}

const B5_ACQUIRE_TICK: Duration = Duration::from_millis(8);

// The armed future borrows only the supplied client, never the main-thread
// viewer. This is the effect seam for the trial's socket/window-free tests.
trait B5AcquireViewer {
    type Client;
    type Ack;

    fn observe_click(&mut self) -> Result<bool, String>;
    fn arm<'client>(
        &mut self,
        client: &'client mut Self::Client,
        stop: Instant,
        trace: Option<&'client mut ShiftTapClientAcquire>,
    ) -> Result<impl Future<Output = Result<Self::Ack, SessionFailure>> + use<'client, Self>, String>;
    fn confirm(&mut self, ack: Self::Ack, client: &Self::Client) -> Result<(), String>;
    fn abort(client: Self::Client) -> impl Future<Output = Result<(), SessionFailure>>;
    fn shutdown(&mut self) -> Result<(), String>;
    fn tap_diagnostic_source(&self) -> Option<B5TapSource> {
        None
    }
    fn button_trace(&self) -> Option<B5ButtonTrace> {
        None
    }
    fn first_button_shutdown(&self) -> Option<&Result<(), String>> {
        None
    }
}

#[derive(Default)]
struct B5ButtonClose {
    trace: OnceCell<Option<B5ButtonTrace>>,
    first_shutdown: Option<Result<(), String>>,
}

impl B5ButtonClose {
    fn snapshot(&self, read: impl FnOnce() -> Option<B5ButtonTrace>) -> Option<B5ButtonTrace> {
        // An unavailable first snapshot is still final.
        *self.trace.get_or_init(read)
    }

    fn close(
        &mut self,
        read: impl FnOnce() -> Option<B5ButtonTrace>,
        shutdown: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        if self.first_shutdown.is_some() {
            // Only the first close caller attaches its cleanup detail.
            return Ok(());
        }
        self.snapshot(read);
        let result = shutdown();
        self.first_shutdown = Some(result.clone());
        result
    }

    fn first_shutdown(&self) -> Option<&Result<(), String>> {
        self.first_shutdown.as_ref()
    }
}

// The AppKit bridge stores observations in a fixed-width POD array.
#[derive(Clone, Copy, Debug)]
struct B5ButtonTrace([u32; 8]);

impl B5ButtonTrace {
    fn append(out: &mut String, trace: Option<Self>) {
        use std::fmt::Write as _;
        let Some(Self(
            [
                version,
                source,
                veto,
                event,
                observed,
                flags,
                wait,
                wait_event,
            ],
        )) = trace
        else {
            out.push_str(" native_trace=unavailable");
            return;
        };
        if (version, source) != (1, 2) {
            let _ = write!(
                out,
                " native_trace=unknown_schema native_version={version} native_source={source}"
            );
            return;
        }
        let reason = [
            "none",
            "widget_detached",
            "owner_identity",
            "window_not_visible_or_close",
            "owner_ineligible_snapshot",
            "window_resigned_key",
            "occlusion_changed",
            "window_geometry_changed",
            "focus_epoch_changed",
            "button_press_modifiers",
            "button_release_hit",
            "button_release_modifiers",
            "button_release_sequence",
            "unexpected_event",
            "foreign_event",
            "missing_dispatch_callback",
            "dispatch_hit_changed",
            "duplicate_or_wrong_callback",
            "event_budget_exhausted",
            "stale_ack_epoch",
            "native_exception",
            "reentrant_pump",
            "other_latched_veto",
            "ack_click_or_state_missing",
            "ack_tap_incomplete",
            "ack_pending_appkit_event",
            "ack_missing_cue_or_color",
            "ack_deadline_before_paint",
            "ack_deadline_after_paint",
        ]
        .get(veto as usize)
        .copied()
        .unwrap_or("unknown");
        let waiting = ["none", "not_preowned", "press_missed_button"]
            .get(wait as usize)
            .copied()
            .unwrap_or("unknown");
        let _ = write!(
            out,
            " native_trace=recorded first_veto={reason}:{veto} first_event={event} \
             veto_flags=0x{flags:x} last_wait={waiting}:{wait} last_wait_event={wait_event} milestones="
        );
        let mut wrote = false;
        for (bit, label) in [
            "owner_eligible",
            "press_seen",
            "press_admitted",
            "press_dispatched",
            "release_seen",
            "release_admitted",
            "release_dispatched",
            "intent_published",
            "ack_confirmed",
        ]
        .into_iter()
        .enumerate()
        {
            if observed & (1 << bit) != 0 {
                if wrote {
                    out.push(',');
                }
                out.push_str(label);
                wrote = true;
            }
        }
        if !wrote {
            out.push_str("none");
        }
        let _ = write!(out, " milestone_bits=0x{observed:x}");
    }
}

fn tap_source_label(source: B5TapSource) -> &'static str {
    match source {
        B5TapSource::Physical => "physical",
        B5TapSource::Button => "button",
    }
}

#[allow(
    dead_code,
    reason = "separate authenticated paired-trial entry is pending"
)]
async fn drive_b5_acquire<V: B5AcquireViewer>(
    viewer: &mut V,
    mut client: V::Client,
    stop: Instant,
    now: impl Fn() -> Instant,
    mut arm_wake: impl FnMut(&mut Context<'_>, Instant),
    mut trace: Option<&mut ShiftTapClientAcquire>,
) -> Result<V::Client, String> {
    const WAITING_GESTURE: &str = "waiting for local gesture";
    const WAITING_ACQUIRE: &str = "waiting for Acquire result";
    let before_stop = |stage| {
        if now() >= stop {
            Err(format!(
                "trial viewer Acquire reached caller cutoff: {stage}"
            ))
        } else {
            Ok(())
        }
    };
    let mut watch = |cx: &mut Context<'_>| arm_wake(cx, (now() + B5_ACQUIRE_TICK).min(stop));
    // Record the actual owning stages and poll count, not guesses made from
    // the eventual error or elapsed wall time. No logging in the live turn.
    let mut phase = "await_local_gesture";
    let mut gesture_checks = 0_u32;
    let mut acquire_polls = 0_u32;
    let result = async {
        std::future::poll_fn(|cx| {
            before_stop(WAITING_GESTURE)?;
            gesture_checks = gesture_checks.saturating_add(1);
            let clicked = viewer.observe_click()?;
            before_stop(if clicked {
                "gesture observed before Acquire"
            } else {
                WAITING_GESTURE
            })?;
            if clicked {
                Poll::Ready(Ok::<_, String>(()))
            } else {
                watch(cx);
                Poll::Pending
            }
        })
        .await?;

        let ack = {
            phase = "arm_acquire";
            let mut work = pin!(viewer.arm(&mut client, stop, trace.as_deref_mut())?);
            phase = "acquire_armed";
            let mut first = true;
            std::future::poll_fn(|cx| {
                before_stop(if first {
                    "Acquire armed but not polled"
                } else {
                    WAITING_ACQUIRE
                })?;
                // The initial gesture was verified this turn before arming.
                // Every repoll (regardless of what woke us) observes that
                // same owner before polling transport, never inside it.
                if !std::mem::take(&mut first) {
                    phase = "revalidate_pending_acquire";
                    gesture_checks = gesture_checks.saturating_add(1);
                    if !viewer.observe_click()? {
                        return Poll::Ready(Err("trial viewer click or owner lost".into()));
                    }
                    before_stop(WAITING_ACQUIRE)?;
                }
                phase = "poll_acquire";
                acquire_polls = acquire_polls.saturating_add(1);
                match work.as_mut().poll(cx) {
                    // Preserve a causal error even if the cutoff passed in poll.
                    Poll::Ready(result) => Poll::Ready(result.map_err(|error| error.to_string())),
                    Poll::Pending => {
                        phase = "await_acquire";
                        before_stop(WAITING_ACQUIRE)?;
                        watch(cx);
                        Poll::Pending
                    }
                }
            })
            .await?
        };
        // A ready ACK is not cue authority. The pinned borrow is gone;
        // confirm the exact viewer using the original Net lease cutoff.
        phase = "confirm_ack";
        before_stop("ACK returned before viewer confirmation")?;
        viewer.confirm(ack, &client)
    }
    .await;

    match result {
        Ok(()) => Ok(client),
        Err(mut cause) => {
            // The operation may have already initiated retirement on drop.
            // Abort the exact client even if no operation started, and shut
            // down the viewer before awaiting the client's bounded idle wait.
            let drain = V::abort(client);
            let source = viewer.tap_diagnostic_source();
            let native = if source == Some(B5TapSource::Button) {
                viewer.button_trace()
            } else {
                None
            };
            let shutdown = viewer.shutdown();
            let idle = drain.await;
            if let Err(error) = &shutdown {
                cause.push_str(&format!("; viewer shutdown: {error}"));
            }
            if let Err(error) = &idle {
                cause.push_str(&format!("; client drain: {error}"));
            }
            if let Some(source) = source {
                let label = tap_source_label(source);
                let first_shutdown = viewer.first_button_shutdown().unwrap_or(&shutdown);
                let window_shutdown = if first_shutdown.is_ok() {
                    "ok"
                } else {
                    "error"
                };
                let endpoint_idle = if idle.is_ok() { "ok" } else { "error" };
                cause.push_str(&format!(
                    "\nunion_tap_diag_v1 source={label} phase={phase} acquire_polls={acquire_polls} \
                     gesture_checks={gesture_checks} window_shutdown={window_shutdown} endpoint_idle={endpoint_idle}"
                ));
                if source == B5TapSource::Button {
                    append_b5_acquire_trace(&mut cause, trace.as_deref(), false);
                    B5ButtonTrace::append(&mut cause, native);
                }
            }
            Err(cause)
        }
    }
}

fn append_b5_acquire_trace(
    out: &mut String,
    trace: Option<&ShiftTapClientAcquire>,
    confirmed: bool,
) {
    use std::fmt::Write as _;
    if let Some(trace) = trace {
        let _ = write!(
            out,
            " acquire_net={trace:?} viewer_ack_confirmed={confirmed}"
        );
    } else {
        out.push_str(" acquire_net=unavailable");
    }
}

// The only caller is the consumed post-ACK owner below. Replace transport,
// the single main-thread turn and cleanup at this seam in no-effect tests.
trait B5PostAckViewer: B5AcquireViewer {
    fn poll_control(
        client: &mut Self::Client,
        cx: &mut Context<'_>,
        stop: Instant,
    ) -> Poll<B5TrialControl>;
    fn shift_tick(
        &mut self,
        client: &mut Self::Client,
        turn: B5ShiftTurn,
        cx: &mut Context<'_>,
        stop: Instant,
    ) -> B5InputOutcome;
    fn tap_tick(
        &mut self,
        client: &mut Self::Client,
        cx: &mut Context<'_>,
        stop: Instant,
    ) -> B5InputOutcome;
    fn idle_after_peer_close(
        client: Self::Client,
    ) -> impl Future<Output = Result<(), SessionFailure>>;
}

enum B5TrialControl {
    PeerNormalClose,
    Failed(SessionFailure),
    Update(ClientUpdate),
}

#[derive(Clone, Copy)]
enum B5PostAckPhase {
    Tap,
    Down,
    Up,
    ObserveHeld,
    ObserveAfterUp,
    ObserveAfterTapRequest,
}

impl B5PostAckPhase {
    fn turn(self) -> Option<B5ShiftTurn> {
        match self {
            Self::Down => Some(B5ShiftTurn::Expect(B5ShiftEdge::Down)),
            Self::Up => Some(B5ShiftTurn::Expect(B5ShiftEdge::Up)),
            Self::ObserveHeld => Some(B5ShiftTurn::ObserveOnly),
            Self::Tap | Self::ObserveAfterUp | Self::ObserveAfterTapRequest => None,
        }
    }
}

/// Local Shift writes followed by an observed normal peer close. Neither
/// variant proves host ordering, expiry, key delivery, or release cleanup.
#[derive(Debug, PartialEq, Eq)]
#[allow(
    dead_code,
    reason = "separate authenticated paired-trial entry is pending"
)]
#[allow(
    clippy::enum_variant_names,
    reason = "the shared suffix identifies local peer-close observations"
)]
pub(crate) enum B5LocalShiftEnd {
    TapRequestedThenPeerClose,
    DownAndUpThenPeerClose,
    DownOnlyThenPeerClose,
}

#[derive(Debug)]
#[allow(
    dead_code,
    reason = "separate authenticated paired-trial entry is pending"
)]
pub(crate) enum B5PostAckCause {
    OwningCutoff,
    PeerCloseAtCutoff,
    PeerCloseBefore(B5ShiftEdge),
    Control(SessionFailure),
    UnexpectedControl(ClientUpdate),
    Local(B5InputOutcome),
    UpWindowShutdown,
}

#[derive(Debug)]
#[allow(
    dead_code,
    reason = "separate authenticated paired-trial entry is pending"
)]
pub(crate) struct B5PostAckFailure {
    pub(crate) cause: Option<B5PostAckCause>,
    pub(crate) observed_end: Option<B5LocalShiftEnd>,
    pub(crate) tap_locally_accepted: bool,
    pub(crate) window_shutdown: Option<String>,
    pub(crate) client_idle: Option<SessionFailure>,
    button_trace: Option<B5ButtonTrace>,
}

async fn drive_b5_post_ack<V: B5PostAckViewer>(
    viewer: &mut V,
    mut client: V::Client,
    finish: B5TrialFinish,
    stop: Instant,
    now: impl Fn() -> Instant,
    mut arm_wake: impl FnMut(&mut Context<'_>, Instant),
) -> Result<B5LocalShiftEnd, B5PostAckFailure> {
    let before_stop = || {
        if now() >= stop {
            Err(B5PostAckCause::OwningCutoff)
        } else {
            Ok(())
        }
    };
    let mut tap_locally_accepted = false;
    let mut phase = match finish {
        B5TrialFinish::Tap | B5TrialFinish::TapButton => B5PostAckPhase::Tap,
        _ => B5PostAckPhase::Down,
    };
    let mut close_attempted = false;
    let mut window_shutdown = None;
    let result = std::future::poll_fn(|cx| {
        before_stop()?;
        // One control poll first. Pending permits one local turn; any ready
        // control update, including Ignored, is unexpected after this ACK.
        match V::poll_control(&mut client, cx, stop) {
            Poll::Ready(B5TrialControl::Failed(error)) => {
                return Poll::Ready(Err(B5PostAckCause::Control(error)));
            }
            Poll::Ready(B5TrialControl::Update(update)) => {
                return Poll::Ready(Err(B5PostAckCause::UnexpectedControl(update)));
            }
            Poll::Ready(B5TrialControl::PeerNormalClose) => {
                if now() >= stop {
                    return Poll::Ready(Err(B5PostAckCause::PeerCloseAtCutoff));
                }
                return Poll::Ready(match phase {
                    B5PostAckPhase::Tap | B5PostAckPhase::Down => {
                        Err(B5PostAckCause::PeerCloseBefore(B5ShiftEdge::Down))
                    }
                    B5PostAckPhase::Up => Err(B5PostAckCause::PeerCloseBefore(B5ShiftEdge::Up)),
                    B5PostAckPhase::ObserveAfterTapRequest => {
                        Ok(B5LocalShiftEnd::TapRequestedThenPeerClose)
                    }
                    B5PostAckPhase::ObserveAfterUp => Ok(B5LocalShiftEnd::DownAndUpThenPeerClose),
                    B5PostAckPhase::ObserveHeld => Ok(B5LocalShiftEnd::DownOnlyThenPeerClose),
                });
            }
            Poll::Pending => (),
        }
        before_stop()?;
        if matches!(phase, B5PostAckPhase::Tap) {
            match viewer.tap_tick(&mut client, cx, stop) {
                B5InputOutcome::TapAcceptedLocally => {
                    tap_locally_accepted = true;
                    phase = B5PostAckPhase::ObserveAfterTapRequest;
                }
                failure => return Poll::Ready(Err(B5PostAckCause::Local(failure))),
            }
        } else if let Some(turn) = phase.turn() {
            let outcome = viewer.shift_tick(&mut client, turn, cx, stop);
            match (phase, outcome) {
                (_, B5InputOutcome::NoSample) => (),
                (B5PostAckPhase::Down, B5InputOutcome::ShiftAcceptedLocally(B5ShiftEdge::Down)) => {
                    phase = match finish {
                        B5TrialFinish::Tap | B5TrialFinish::TapButton => {
                            unreachable!("tap has its own one-shot turn")
                        }
                        B5TrialFinish::MatchingUp => B5PostAckPhase::Up,
                        B5TrialFinish::LeaseExpiry => B5PostAckPhase::ObserveHeld,
                    };
                }
                (B5PostAckPhase::Up, B5InputOutcome::ShiftAcceptedLocally(B5ShiftEdge::Up)) => {
                    before_stop()?;
                    // The ordered turn still closes in the Up acceptance tick.
                    // No native work remains while waiting for the peer close.
                    close_attempted = true;
                    window_shutdown = viewer.shutdown().err();
                    if window_shutdown.is_some() {
                        return Poll::Ready(Err(B5PostAckCause::UpWindowShutdown));
                    }
                    phase = B5PostAckPhase::ObserveAfterUp;
                }
                (_, failure) => return Poll::Ready(Err(B5PostAckCause::Local(failure))),
            }
        }
        before_stop()?;
        let at = if phase.turn().is_none() {
            stop
        } else {
            (now() + B5_ACQUIRE_TICK).min(stop)
        };
        arm_wake(cx, at);
        Poll::Pending
    })
    .await;

    // Snapshot even on apparent success because shutdown can still fail.
    let button_trace = if finish.tap_source() == Some(B5TapSource::Button) {
        viewer.button_trace()
    } else {
        None
    };
    let mut close_window = || {
        if !close_attempted {
            window_shutdown = viewer.shutdown().err();
        }
    };
    let client_idle = if result.is_err() {
        // Synchronous abort of this exact client before any remaining native
        // cleanup. Idle has its own bounded cleanup budget, not trial time.
        let idle = V::abort(client);
        close_window();
        idle.await.err()
    } else {
        // The receive path already retired the peer-closed owner.
        close_window();
        if window_shutdown.is_some() {
            V::abort(client).await.err()
        } else {
            V::idle_after_peer_close(client).await.err()
        }
    };
    match result {
        Ok(end) if window_shutdown.is_none() && client_idle.is_none() => Ok(end),
        result => {
            let (cause, observed_end) = match result {
                Ok(end) => (None, Some(end)),
                Err(cause) => (Some(cause), None),
            };
            Err(B5PostAckFailure {
                cause,
                tap_locally_accepted,
                observed_end,
                window_shutdown,
                client_idle,
                button_trace,
            })
        }
    }
}

/// The same viewer and client returned by the one consuming Acquire. The
/// continuation cannot replace either owner or extend the original stop.
#[allow(
    dead_code,
    reason = "separate authenticated paired-trial entry is pending"
)]
pub(crate) struct B5TrialOwner {
    viewer: B5TrialViewer,
    client: ClientConnection,
    stop: Instant,
}

#[allow(
    dead_code,
    reason = "separate authenticated paired-trial entry is pending"
)]
impl B5TrialOwner {
    /// Drive to a terminal result on the AppKit thread with Tokio I/O and
    /// time enabled. Dropping the future is not evidence of endpoint idle.
    pub(crate) async fn post_ack(self) -> Result<B5LocalShiftEnd, B5PostAckFailure> {
        let Self {
            mut viewer,
            client,
            stop,
        } = self;
        let finish = viewer.finish;
        let mut wake = pin!(tokio::time::sleep_until(tokio::time::Instant::from_std(
            stop
        )));
        drive_b5_post_ack(&mut viewer, client, finish, stop, Instant::now, |cx, at| {
            wake.as_mut().reset(tokio::time::Instant::from_std(at));
            if wake.as_mut().poll(cx).is_ready() {
                cx.waker().wake_by_ref();
            }
        })
        .await
    }
}

// Only the distinct, reviewed paired-trial caller may construct this owner.
// This type never promotes a WindowPresentation or changes view-only admission.
#[allow(
    dead_code,
    reason = "separate authenticated paired-trial entry is pending"
)]
pub(crate) struct B5TrialViewer {
    window: Window,
    owner: PresentationAuthority,
    session: SessionInfo,
    episode: Rc<()>,
    clicked: Option<u64>,
    tap_intent: Option<B5ViewerTapIntent>,
    acquiring: bool,
    ack: Option<ViewerAck>,
    veto: Cell<bool>,
    finish: B5TrialFinish,
    button_close: B5ButtonClose,
}

#[allow(
    dead_code,
    reason = "separate authenticated paired-trial entry is pending"
)]
#[derive(Clone, Copy)]
pub(crate) enum B5TrialFinish {
    Tap,
    TapButton,
    MatchingUp,
    LeaseExpiry,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
enum B5TapSource {
    Physical = 1,
    Button = 2,
}

impl B5TapSource {
    fn from_readiness(readiness: u32) -> Result<Option<Self>, String> {
        match readiness {
            0 => Ok(None),
            1 => Ok(Some(Self::Physical)),
            2 => Ok(Some(Self::Button)),
            _ => Err("invalid trial viewer tap readiness".into()),
        }
    }
}

impl B5TrialFinish {
    fn tap_source(self) -> Option<B5TapSource> {
        match self {
            Self::Tap => Some(B5TapSource::Physical),
            Self::TapButton => Some(B5TapSource::Button),
            Self::MatchingUp | Self::LeaseExpiry => None,
        }
    }
}

#[derive(Clone, Copy)]
struct B5TapScope<'a> {
    episode: &'a Rc<()>,
    source: B5TapSource,
}

// Mint only on the exact client's locally applied AcquireAck, under the same
// client borrow that sent Acquire. A subsequent lease cannot replace this scope.
pub(crate) struct B5ViewerAcquire {
    episode: Rc<()>,
    epoch: u64,
    lease: ClientShiftLease,
}

struct B5TrialTick {
    shift: B5ShiftTick,
    tap_ready: Option<B5TapSource>,
}

// A single local intent, minted before Acquire. Neither this nor the native
// readiness value is a key sample, a lease, or a queued transport frame.
struct B5ViewerTapIntent {
    episode: Rc<()>,
    epoch: u64,
    source: B5TapSource,
}

impl B5ViewerTapIntent {
    fn matches(&self, scope: B5TapScope<'_>, epoch: u64) -> bool {
        self.epoch == epoch
            && self.source == scope.source
            && Rc::ptr_eq(&self.episode, scope.episode)
    }
}

fn observe_b5_viewer_tap(
    tick: B5TrialTick,
    clicked: &mut Option<u64>,
    intent: &mut Option<B5ViewerTapIntent>,
    scope: B5TapScope<'_>,
) -> Result<bool, String> {
    let B5TrialTick {
        shift: B5ShiftTick { focus, edge },
        tap_ready,
    } = tick;
    if edge.is_none() && tap_ready.is_none_or(|source| source == scope.source) {
        match focus.flags {
            B5_OWNED_INSIDE if clicked.is_none_or(|epoch| epoch == focus.epoch) => {
                *clicked = Some(focus.epoch);
                match (tap_ready, intent.as_ref()) {
                    (Some(_), Some(intent)) if intent.matches(scope, focus.epoch) => {
                        return Ok(true);
                    }
                    (Some(source), None) => {
                        *intent = Some(B5ViewerTapIntent {
                            episode: Rc::clone(scope.episode),
                            epoch: focus.epoch,
                            source,
                        });
                        return Ok(true);
                    }
                    (None, None) => return Ok(false),
                    _ => (),
                }
            }
            0 if focus.epoch == 0
                && tap_ready.is_none()
                && clicked.is_none()
                && intent.is_none() =>
            {
                return Ok(false);
            }
            _ => (),
        }
    }
    // This is the rejected tick, not a second native observation. Keep the
    // authority decision above unchanged and omit the identity/epoch values.
    let saw_click = clicked.is_some();
    let saw_intent = intent.is_some();
    let reason = if edge.is_some() {
        "unexpected_key_sample"
    } else if tap_ready.is_some_and(|source| source != scope.source) {
        "wrong_readiness_source"
    } else if focus.flags & B5_WINDOW_CLOSED != 0 {
        "window_closed"
    } else if focus.flags != B5_OWNED_INSIDE {
        "focus_observation_rejected"
    } else if clicked.is_some_and(|epoch| epoch != focus.epoch) {
        "click_epoch_changed"
    } else if tap_ready.is_none() {
        "readiness_withdrawn"
    } else {
        "intent_scope_changed"
    };
    Err(format!(
        "trial viewer tap or owner lost: reason={reason} focus_flags=0x{:x} \
         had_click={saw_click} had_intent={saw_intent}",
        focus.flags
    ))
}

fn b5_viewer_tap_turn(
    ack_epoch: Option<u64>,
    intent: Option<B5ViewerTapIntent>,
    scope: B5TapScope<'_>,
    veto: &Cell<bool>,
    timely: impl Fn() -> bool,
    pump: impl FnOnce(u64) -> Result<B5TrialTick, String>,
    attempt: impl FnOnce() -> B5InputOutcome,
) -> B5InputOutcome {
    let Some(epoch) = ack_epoch else {
        return B5InputOutcome::NoAcknowledgedScope;
    };
    if veto.get() || !intent.is_some_and(|intent| intent.matches(scope, epoch)) || !timely() {
        return B5InputOutcome::LatchedVeto;
    }
    let tick = match pump(epoch) {
        Ok(tick) => tick,
        Err(error) => return B5InputOutcome::NativeFailure(error),
    };
    let focus = tick.shift.focus;
    if focus.flags & B5_WINDOW_CLOSED != 0 {
        return B5InputOutcome::WindowClosed;
    }
    if focus.flags != B5_OWNED_INSIDE || focus.epoch != epoch {
        return B5InputOutcome::FocusVeto(focus);
    }
    if tick.shift.edge.is_some() || tick.tap_ready != Some(scope.source) || veto.get() || !timely()
    {
        return B5InputOutcome::LatchedVeto;
    }
    match attempt() {
        B5InputOutcome::AcceptedLocally => B5InputOutcome::TapAcceptedLocally,
        outcome => outcome,
    }
}

fn b5_tap_write_authorized(
    same_owner: bool,
    active_lease: impl FnOnce() -> Option<u64>,
    acknowledged_lease: u64,
    timely: impl FnOnce() -> bool,
) -> bool {
    same_owner && active_lease() == Some(acknowledged_lease) && timely()
}

struct ViewerAck {
    lease: ClientShiftLease,
    epoch: u64,
}

#[allow(
    dead_code,
    reason = "separate authenticated paired-trial entry is pending"
)]
impl B5TrialViewer {
    pub(crate) fn new(
        placement: ScreenHalf,
        finish: B5TrialFinish,
        client: &ClientConnection,
    ) -> Result<Self, String> {
        let session = client.live_info().ok_or("trial connection is not live")?;
        if session.capabilities & CAP_INPUT == 0
            || client.lease_id().is_some()
            || (finish.tap_source().is_some() != client.is_shift_tap())
        {
            return Err("trial requires a fresh input-capable admission".into());
        }
        let owner = client.presentation_authority();
        Ok(Self {
            window: Window::new(WindowKind::ShiftTrial(placement, finish))?,
            owner,
            session,
            episode: Rc::new(()),
            clicked: None,
            tap_intent: None,
            acquiring: false,
            ack: None,
            veto: Cell::new(false),
            finish,
            button_close: B5ButtonClose::default(),
        })
    }

    fn bound(&self, client: &ClientConnection) -> bool {
        self.owner == client.presentation_authority() && client.live_info() == Some(self.session)
    }

    fn pump(&self, ack_epoch: Option<u64>) -> Result<B5TrialTick, String> {
        let raw = self.window.raw.ok_or("trial viewer already closed")?;
        let (mut flags, mut epoch, mut edge, mut tap_ready) = (0, 0, 0, 0);
        // SAFETY: the retained trial Window is main-thread owned; AppKit sees
        // only its own attachment and synchronous POD outputs, never a client.
        let status = unsafe {
            union_window_trial_pump(
                raw.as_ptr(),
                ack_epoch
                    .as_ref()
                    .map_or(std::ptr::null(), std::ptr::from_ref),
                &mut flags,
                &mut epoch,
                &mut edge,
                &mut tap_ready,
            )
        };
        let shift = B5ShiftTick::from_native(status, B5FocusObservation { flags, epoch }, edge)?;
        let tap_ready = B5TapSource::from_readiness(tap_ready)?;
        if tap_ready.is_some() && tap_ready != self.finish.tap_source() {
            return Err("invalid trial viewer tap source".into());
        }
        Ok(B5TrialTick { shift, tap_ready })
    }

    /// Wait for this viewer's exact gesture and confirm one Acquire on the owned
    /// admission. Drive on the AppKit thread with Tokio I/O and time enabled.
    /// Success transfers both owners and the original stop into one post-ACK step.
    async fn acquire(
        mut self,
        client: ClientConnection,
        stop: Instant,
        trace: Option<&mut ShiftTapClientAcquire>,
    ) -> Result<B5TrialOwner, String> {
        let mut wake = pin!(tokio::time::sleep_until(tokio::time::Instant::from_std(
            stop
        )));
        let client = drive_b5_acquire(
            &mut self,
            client,
            stop,
            Instant::now,
            |cx, at| {
                wake.as_mut().reset(tokio::time::Instant::from_std(at));
                if wake.as_mut().poll(cx).is_ready() {
                    cx.waker().wake_by_ref();
                }
            },
            trace,
        )
        .await?;
        Ok(B5TrialOwner {
            viewer: self,
            client,
            stop,
        })
    }

    /// Service the same viewer and verify its local gesture before and during Acquire.
    pub(crate) fn poll_click(&mut self) -> Result<bool, String> {
        if self.ack.is_some() || self.veto.get() {
            return self.stop("unavailable trial viewer click turn");
        }
        let tick = self.pump(None);
        if let Some(source) = self.finish.tap_source() {
            let scope = B5TapScope {
                episode: &self.episode,
                source,
            };
            return match tick.and_then(|tick| {
                observe_b5_viewer_tap(tick, &mut self.clicked, &mut self.tap_intent, scope)
            }) {
                Ok(ready) => Ok(ready),
                Err(error) => self.stop(&error),
            };
        }
        match tick.map(|tick| tick.shift) {
            Ok(tick)
                if tick.edge.is_none()
                    && tick.focus.flags == B5_OWNED_INSIDE
                    && self.clicked.is_none_or(|epoch| epoch == tick.focus.epoch) =>
            {
                self.clicked = Some(tick.focus.epoch);
                Ok(true)
            }
            Ok(tick) if self.clicked.is_none() && tick.edge.is_none() && tick.focus.flags == 0 => {
                Ok(false)
            }
            Ok(_) => self.stop("trial viewer click or owner lost"),
            Err(error) => self.stop(&error),
        }
    }

    pub(crate) fn begin_acquire<'client>(
        &mut self,
        client: &'client mut ClientConnection,
        owning_stop: Option<Instant>,
        trace: Option<&'client mut ShiftTapClientAcquire>,
    ) -> Result<impl Future<Output = Result<B5ViewerAcquire, SessionFailure>> + use<'client>, String>
    {
        let Some(epoch) = self.clicked else {
            return self.stop("no exact viewer content click");
        };
        if self.veto.get()
            || self.acquiring
            || !self.has_trial_gesture(epoch)
            || !self.bound(client)
            || client.lease_id().is_some()
        {
            return self.stop("trial Acquire has stale or foreign authority");
        }
        self.acquiring = true;
        let episode = Rc::clone(&self.episode);
        // Arm immediately, before the first Acquire effect or scheduler poll.
        // No viewer borrow or native work can enter the guarded client path.
        let acquire = client.acquire_shift_trial_with_trace(owning_stop, trace);
        Ok(async move {
            Ok(B5ViewerAcquire {
                episode,
                epoch,
                lease: acquire.await?,
            })
        })
    }

    /// Confirm only the original acknowledgement on the original connection.
    /// A successful cue isn't evidence of host key delivery.
    pub(crate) fn confirm_ack(
        &mut self,
        acquire: B5ViewerAcquire,
        client: &ClientConnection,
    ) -> Result<(), String> {
        let deadline = acquire.lease.deadline();
        if self.veto.get()
            || !self.acquiring
            || self.ack.is_some()
            || self.clicked != Some(acquire.epoch)
            || !self.has_trial_gesture(acquire.epoch)
            || !Rc::ptr_eq(&self.episode, &acquire.episode)
            || !self.bound(client)
            || client.lease_id() != Some(acquire.lease.lease_id())
            || deadline <= Instant::now()
        {
            return self.stop("trial viewer ACK is stale or foreign");
        }
        let raw = self.window.raw.ok_or("trial viewer already closed")?;
        // SAFETY: exact viewer acquired above; only the immutable monotonic
        // deadline is lent synchronously. The non-dequeue check never dispatches.
        let status = unsafe {
            union_window_trial_confirm(
                raw.as_ptr(),
                acquire.epoch,
                focus_before_deadline,
                std::ptr::from_ref(&deadline).cast(),
            )
        };
        if status != 1 {
            return self.stop(&format!("trial viewer cue was not confirmed ({status})"));
        }
        self.ack = Some(ViewerAck {
            lease: acquire.lease,
            epoch: acquire.epoch,
        });
        Ok(())
    }

    /// One native viewer tick and at most one guarded writer poll. The scheduler
    /// applies ready control first, and supplies exclusive access to the exact
    /// client only after AppKit has finished. No Up, Release or renewal is sent
    /// by the expiry path. Either case requires a separately fresh owner.
    fn shift_turn<'client>(
        &mut self,
        client_after_pump: impl FnOnce() -> &'client mut ClientConnection,
        turn: B5ShiftTurn,
        cx: &mut Context<'_>,
        stop: Instant,
    ) -> B5InputOutcome {
        let ack = self.ack.as_ref();
        if ack.is_some_and(|ack| {
            self.owner.current_scope().is_none_or(|scope| {
                scope.session_id != self.session.session
                    || scope.control_generation != self.session.generation
            }) || (matches!(turn, B5ShiftTurn::Expect(_)) && Instant::now() >= ack.lease.deadline())
        }) {
            self.veto.set(true);
        }
        let veto = &self.veto;
        let viewer = &*self;
        b5_viewer_shift_turn(
            ack.map(|ack| (ack.lease.input_scope(), ack.epoch)),
            veto,
            turn,
            |epoch| {
                if Instant::now() >= stop {
                    return Err("trial viewer reached owning cutoff before pump".into());
                }
                viewer.pump(Some(epoch)).map(|tick| tick.shift)
            },
            || {
                let ack = ack?;
                let client = client_after_pump();
                if Instant::now() >= stop
                    || !viewer.bound(client)
                    || client.lease_id() != Some(ack.lease.lease_id())
                    || (matches!(turn, B5ShiftTurn::Expect(_))
                        && Instant::now() >= ack.lease.deadline())
                {
                    return None;
                }
                Some(move |sample: B5ScopedInput<'_>| {
                    // The preceding turn classifier supplies only this exact
                    // expected physical Shift edge. Never lend its scope to the
                    // ordinary sender; the guarded writer consumes the bound ACK.
                    let pressed = matches!(sample.event, InputEvent::Down(_));
                    let result = poll_b5_pointer_write(
                        cx,
                        client.send_shift_trial_edge(&ack.lease, pressed, || !veto.get()),
                    );
                    B5InputOutcome::from_write(result, || client.live_info().is_some())
                })
            },
        )
    }

    fn has_trial_gesture(&self, epoch: u64) -> bool {
        self.finish.tap_source().is_none_or(|source| {
            self.tap_intent.as_ref().is_some_and(|intent| {
                intent.matches(
                    B5TapScope {
                        episode: &self.episode,
                        source,
                    },
                    epoch,
                )
            })
        })
    }

    fn tap_turn<'client>(
        &mut self,
        client_after_pump: impl FnOnce() -> &'client mut ClientConnection,
        cx: &mut Context<'_>,
        stop: Instant,
    ) -> B5InputOutcome {
        let intent = self.tap_intent.take(); // Single use on every path, even veto or Pending.
        let ack = self.ack.as_ref();
        let veto = &self.veto;
        let timely = || {
            Instant::now() < stop && ack.is_some_and(|ack| Instant::now() < ack.lease.deadline())
        };
        let Some(source) = self.finish.tap_source() else {
            veto.set(true);
            return B5InputOutcome::LatchedVeto;
        };
        if !self.owns_current_scope() {
            veto.set(true);
        }
        b5_viewer_tap_turn(
            ack.map(|ack| ack.epoch),
            intent,
            B5TapScope {
                episode: &self.episode,
                source,
            },
            veto,
            timely,
            |epoch| self.pump(Some(epoch)),
            || {
                let ack = ack.expect("tap turn requires an ACK");
                let client = client_after_pump();
                if !b5_tap_write_authorized(
                    self.bound(client),
                    || client.lease_id(),
                    ack.lease.lease_id(),
                    timely,
                ) {
                    return B5InputOutcome::LatchedVeto;
                }
                // The isolated peer accepts one fixed request on the original
                // guard and cutoff. The local Up completed intent; do not send it.
                let result = poll_b5_pointer_write(
                    cx,
                    client.send_shift_trial_edge(&ack.lease, true, || !veto.get()),
                );
                B5InputOutcome::from_write(result, || client.live_info().is_some())
            },
        )
    }

    fn owns_current_scope(&self) -> bool {
        self.owner.current_scope().is_some_and(|scope| {
            scope.session_id == self.session.session
                && scope.control_generation == self.session.generation
        })
    }

    pub(crate) fn close(&mut self) -> Result<(), String> {
        self.veto.set(true);
        self.ack = None;
        self.tap_intent = None;
        if self.finish.tap_source() == Some(B5TapSource::Button) {
            let raw = self.window.raw;
            self.button_close
                .close(|| read_b5_button_trace(raw?), || self.window.shutdown())
        } else {
            self.window.shutdown()
        }
    }

    fn stop<T>(&mut self, why: &str) -> Result<T, String> {
        match self.close() {
            Ok(()) => Err(why.to_owned()),
            Err(cleanup) => Err(format!("{why}; {cleanup}")),
        }
    }
}

impl B5AcquireViewer for B5TrialViewer {
    type Client = ClientConnection;
    type Ack = B5ViewerAcquire;

    fn observe_click(&mut self) -> Result<bool, String> {
        self.poll_click()
    }

    fn arm<'client>(
        &mut self,
        client: &'client mut ClientConnection,
        stop: Instant,
        trace: Option<&'client mut ShiftTapClientAcquire>,
    ) -> Result<impl Future<Output = Result<B5ViewerAcquire, SessionFailure>> + use<'client>, String>
    {
        self.begin_acquire(client, Some(stop), trace)
    }

    fn confirm(&mut self, ack: B5ViewerAcquire, client: &ClientConnection) -> Result<(), String> {
        self.confirm_ack(ack, client)
    }

    fn abort(client: ClientConnection) -> impl Future<Output = Result<(), SessionFailure>> {
        client.abort()
    }

    fn shutdown(&mut self) -> Result<(), String> {
        self.close()
    }

    fn tap_diagnostic_source(&self) -> Option<B5TapSource> {
        self.finish.tap_source()
    }

    fn button_trace(&self) -> Option<B5ButtonTrace> {
        self.button_close
            .snapshot(|| read_b5_button_trace(self.window.raw?))
    }
    fn first_button_shutdown(&self) -> Option<&Result<(), String>> {
        self.button_close.first_shutdown()
    }
}

fn read_b5_button_trace(raw: NonNull<c_void>) -> Option<B5ButtonTrace> {
    let mut words = [0; 8];
    // SAFETY: the exact main-thread viewer is live, and the bridge copies
    // at most the eight words in this synchronous call without dispatch.
    let status =
        unsafe { union_window_trial_button_trace(raw.as_ptr(), words.as_mut_ptr(), words.len()) };
    (status == 0).then_some(B5ButtonTrace(words))
}

impl B5PostAckViewer for B5TrialViewer {
    fn poll_control(
        client: &mut ClientConnection,
        cx: &mut Context<'_>,
        stop: Instant,
    ) -> Poll<B5TrialControl> {
        client
            .poll_receive_shift_trial(cx, stop)
            .map(|result| match result {
                Ok(update) => B5TrialControl::Update(update),
                Err(error) if error.is_peer_normal_close() => B5TrialControl::PeerNormalClose,
                Err(error) => B5TrialControl::Failed(error),
            })
    }

    fn shift_tick(
        &mut self,
        client: &mut ClientConnection,
        turn: B5ShiftTurn,
        cx: &mut Context<'_>,
        stop: Instant,
    ) -> B5InputOutcome {
        self.shift_turn(|| client, turn, cx, stop)
    }

    fn tap_tick(
        &mut self,
        client: &mut ClientConnection,
        cx: &mut Context<'_>,
        stop: Instant,
    ) -> B5InputOutcome {
        self.tap_turn(|| client, cx, stop)
    }

    fn idle_after_peer_close(
        client: ClientConnection,
    ) -> impl Future<Output = Result<(), SessionFailure>> {
        client.shutdown()
    }
}

/// Run one separately admitted Shift tap viewer on the AppKit thread. A
/// successful return observes the local request, a normal peer close, window
/// shutdown and endpoint idle; it never attests guest insertion or delivery.
#[doc(hidden)]
pub fn run_shift_tap(
    pair: union_net::ShiftTapPair,
    identity: &union_net::Identity,
    host: &union_net::EnrolledPeer,
) -> Result<(), String> {
    run_isolated_tap(pair, identity, host, B5TrialFinish::Tap)
}

/// Same isolated one-shot owner, requiring readiness from the lab button.
#[doc(hidden)]
pub fn run_shift_tap_button(
    pair: union_net::ShiftTapPair,
    identity: &union_net::Identity,
    host: &union_net::EnrolledPeer,
) -> Result<(), String> {
    run_isolated_tap(pair, identity, host, B5TrialFinish::TapButton)
}

fn run_isolated_tap(
    pair: union_net::ShiftTapPair,
    identity: &union_net::Identity,
    host: &union_net::EnrolledPeer,
    finish: B5TrialFinish,
) -> Result<(), String> {
    let source = finish.tap_source().expect("isolated tap source");
    let label = tap_source_label(source);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| {
            format!("{error}\nunion_tap_diag_v1 source={label} phase=runtime_init acquire_polls=0")
        })?;
    runtime.block_on(async {
        let client = pair
            .connect(identity, host)
            .await
            .map_err(|error| {
                format!("{error}\nunion_tap_diag_v1 source={label} phase=connect acquire_polls=0")
            })?;
        let stop = Instant::now() + Duration::from_secs(14);
        let viewer = match B5TrialViewer::new(ScreenHalf::Left, finish, &client) {
            Ok(viewer) => viewer,
            Err(error) => {
                let idle = client.abort().await;
                let status = if idle.is_ok() { "ok" } else { "error" };
                return Err(format!(
                    "{error}; endpoint_idle={idle:?}\nunion_tap_diag_v1 source={label} \
                     phase=viewer_create acquire_polls=0 endpoint_idle={status}"
                ));
            }
        };
        let mut trace = (source == B5TapSource::Button).then(ShiftTapClientAcquire::default);
        match viewer.acquire(client, stop, trace.as_mut()).await?.post_ack().await {
            Ok(B5LocalShiftEnd::TapRequestedThenPeerClose) => Ok(()),
            Ok(_) => Err("wrong local terminal for the tap owner".into()),
            Err(mut error) => {
                let native = error.button_trace.take();
                let phase = if error.cause.is_none() { "settlement" }
                    else if error.tap_locally_accepted { "wait_for_peer_close" }
                    else { "post_ack_before_write_acceptance" };
                let shutdown = if error.window_shutdown.is_none() { "ok" } else { "error" };
                let idle = if error.client_idle.is_none() { "ok" } else { "error" };
                let mut message = format!(
                    "local Shift tap terminal: {error:?}\nunion_tap_diag_v1 source={label} phase={phase} \
                     ack_confirmed=true local_request_accepted={} window_shutdown={shutdown} endpoint_idle={idle}",
                    error.tap_locally_accepted
                );
                if source == B5TapSource::Button {
                    append_b5_acquire_trace(&mut message, trace.as_ref(), true);
                    B5ButtonTrace::append(&mut message, native);
                }
                Err(message)
            }
        }
    })
}

/// The launcher pipe and an explicit AppKit Quit or Close request the same shutdown.
pub const DISCONNECT: &str = "desktop disconnect requested";

// Both live pumps return the same native statuses. Only fixed local messages
// cross the launcher boundary; a visibility loss is not a pump fault.
fn window_pump_result(status: i32) -> Result<bool, String> {
    let message = match status {
        0 => return Ok(true),
        -2 => return Ok(false),
        -5 => DISCONNECT,
        -10 => "AppKit title bar geometry unusable",
        -11 => "AppKit title bar content view not restored",
        -12 => "AppKit title bar video layer binding failed",
        -13 => "AppKit title bar exception",
        -14 => "AppKit Sharper Fit Metal surface attachment failed",
        -15 => "AppKit picture fitting failed",
        _ => "AppKit event pump failed",
    };
    Err(message.into())
}

/// Own-window stream adapter. The raw renderer cannot be used without the
/// exact control owner through `service`. Event dispatch is a separate call.
#[doc(hidden)]
pub struct WindowPresentation(Presentation<Window>);

impl WindowPresentation {
    pub fn new(reader: &VideoReader) -> Result<(Self, PresentationOutput), String> {
        Self::open(reader, WindowKind::TypedLoopback)
    }

    pub fn new_live(
        reader: &VideoReader,
        placement: ScreenHalf,
    ) -> Result<(Self, PresentationOutput), String> {
        Self::open(reader, WindowKind::LiveView(placement))
    }

    fn open(reader: &VideoReader, kind: WindowKind) -> Result<(Self, PresentationOutput), String> {
        let (presentation, output) = Presentation::new(reader, Window::new(kind)?)?;
        Ok((Self(presentation), output))
    }

    /// False means the bridge reports that this owned window is no longer
    /// visible. It does not distinguish a close from another visibility loss.
    pub fn pump_events(&mut self) -> Result<bool, String> {
        let raw = self.0.renderer_mut().raw.unwrap();
        // SAFETY: live main-thread owner. Caller holds no control or image
        // borrow across event dispatch and commits of layer transactions.
        window_pump_result(unsafe { union_window_pump(raw.as_ptr()) })
    }

    pub fn service(&mut self, control: &ClientConnection) -> Result<(), String> {
        self.0.service(control)
    }

    pub fn quiesce(&mut self, control: &ClientConnection) -> Result<bool, String> {
        self.0.quiesce(control)
    }

    pub fn report(&self) -> PresentationReport {
        self.0.report()
    }

    pub fn timing(&self) -> crate::view_timing::ViewerTiming {
        self.0.timing()
    }

    pub fn stop(&mut self) {
        self.0.stop();
    }

    pub fn close(mut self) -> Result<(), String> {
        self.stop();
        self.0.renderer_mut().shutdown()
    }
}

fn check(status: i32, op: &str) -> Result<(), String> {
    if status == 0 {
        Ok(())
    } else {
        Err(format!("{op}: OSStatus {status}"))
    }
}
#[derive(Default, Debug)]
pub struct Report {
    pub input_access_units: usize,
    pub width: u32,
    pub height: u32,
    pub submitted: usize,
    pub decoded: usize,
    pub callbacks: usize,
    pub asynchronous_callbacks: usize,
    pub enqueued: usize,
    pub renderer_backpressure: usize,
    pub renderer_status: i32,
    pub displayed_image_observations: usize,
    pub sessions: usize,
    pub retained: usize,
    pub released: usize,
    pub shutdown_errors: usize,
    pub callback_after_shutdown: usize,
    pub callback_errors: usize,
    pub callback_panics: usize,
    pub queue_overflow: usize,
    pub hardware_verified: bool,
    pub shutdown_quiescent: bool,
}
fn drain(state: &State, window: Option<&Window>, report: &mut Report) -> Result<(), String> {
    if let Some(window) = window {
        loop {
            match present_one(&state.queue, &mut window.pending.borrow_mut(), |image| {
                window
                    .enqueue_image(image, 1, 30, PictureStamp::default())
                    .map(|result| matches!(result, EnqueueStatus::Enqueued(_)))
            })? {
                PresentResult::Empty => break,
                PresentResult::Enqueued => report.enqueued += 1,
                PresentResult::Backpressure => {
                    report.renderer_backpressure += 1;
                    break;
                }
            }
        }
    } else {
        while state.queue.pop().is_some() {} // headless: release retained images.
    }
    if let Some(window) = window {
        let (status, image) = window.poll()?;
        report.renderer_status = status;
        report.displayed_image_observations += usize::from(image);
    }
    Ok(())
}
/// Validate the duration and bounded Annex B fixture before starting a
/// hardware decoder or opening the optional probe window.
pub fn run_fixture_probe(bytes: &[u8], seconds: u32, headless: bool) -> Result<Report, String> {
    if !(1..=30).contains(&seconds) {
        return Err("seconds must be 1..30".into());
    }
    let units = access_units(bytes)?;
    let first = &units.first().ok_or("no coded pictures")?.parameters;
    Ok(Report {
        input_access_units: units.len(),
        width: first.width,
        height: first.height,
        ..run(&units, seconds, headless)?
    })
}

fn run(units: &[AccessUnit], seconds: u32, headless: bool) -> Result<Report, String> {
    let state = Arc::new(State {
        queue: CallbackQueue::new(8),
        counts: Arc::default(),
    });
    let mut report = Report::default();
    let mut window = if headless {
        None
    } else {
        Some(Window::new(WindowKind::Fixture)?)
    };
    let mut decoder: Option<Decoder> = None;
    let mut generation = 0;
    let start = Instant::now();
    let count = units.len().min(seconds as usize * 30);
    for (index, unit) in units[..count].iter().enumerate() {
        if generation != unit.parameters.generation {
            if let Some(mut old) = decoder.take() {
                old.wait()?;
                drain(&state, window.as_ref(), &mut report)?;
                old.shutdown()?;
            }
            if !unit.idr {
                return Err("session must begin with IDR".into());
            }
            let p = &unit.parameters;
            decoder = Some(Decoder::new(None, &p.sps, &p.pps, None, state.clone())?);
            generation = unit.parameters.generation;
            report.sessions += 1;
        }
        let scheduled = Duration::from_secs_f64(index as f64 / 30.0);
        while start.elapsed() < scheduled {
            drain(&state, window.as_ref(), &mut report)?;
            std::thread::sleep(Duration::from_millis(2));
        }
        decoder
            .as_ref()
            .ok_or("missing decoder for fixture generation")?
            .submit(&unit.avcc, index as i64, 1, 30)?;
        report.submitted += 1;
        drain(&state, window.as_ref(), &mut report)?;
    }
    if let Some(mut decoder) = decoder.take() {
        decoder.wait()?;
        drain(&state, window.as_ref(), &mut report)?;
        decoder.shutdown()?;
    }
    let callbacks_at_quiescence = state.counts.callbacks.load(Ordering::Acquire);
    // Leave the final synthetic frame displayed and service the native app.
    // Also keep the now-quiescent callback context live through this interval.
    let until =
        Duration::from_secs(u64::from(seconds)).max(start.elapsed()) + Duration::from_millis(100);
    while start.elapsed() < until {
        drain(&state, window.as_ref(), &mut report)?;
        std::thread::sleep(Duration::from_millis(4));
    }
    state.queue.close();
    if let Some(window) = &mut window {
        window.shutdown()?;
    }
    let load = |c: &AtomicUsize| c.load(Ordering::Acquire);
    report.decoded = load(&state.counts.decoded);
    report.callbacks = load(&state.counts.callbacks);
    report.asynchronous_callbacks = load(&state.counts.asynchronous);
    report.callback_errors = load(&state.counts.errors);
    report.callback_panics = load(&state.counts.panics);
    report.callback_after_shutdown = report.callbacks.saturating_sub(callbacks_at_quiescence);
    report.queue_overflow = load(&state.queue.overflow);
    report.retained = load(&state.counts.retained);
    report.released = load(&state.counts.released);
    report.shutdown_errors = load(&state.counts.shutdown_errors);
    report.hardware_verified = report.sessions > 0;
    report.shutdown_quiescent = report.shutdown_errors == 0
        && report.retained == report.released
        && report.callback_after_shutdown == 0;
    if report.submitted == 0
        || report.decoded != report.submitted
        || report.callback_errors != 0
        || report.callback_panics != 0
        || report.queue_overflow != 0
        || !report.shutdown_quiescent
    {
        return Err(format!("native decode/ownership gate failed: {report:?}"));
    }
    if !headless
        && (report.enqueued != report.decoded
            || report.renderer_status != 1
            || report.displayed_image_observations == 0)
    {
        return Err(format!("presentation not exercised: {report:?}"));
    }
    Ok(report)
}
