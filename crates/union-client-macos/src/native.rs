//! Small Rust ownership boundary around the compiler-checked, offline SDK bridge.
//! AppKit access is private to a !Send main-thread presenter; callbacks only hand
//! retained, immutable CVPixelBuffers to the bounded queue.
use std::cell::RefCell;
use std::ffi::c_void;
use std::marker::PhantomData;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use union_client_macos::{
    callback::{CallbackQueue, PresentResult, present_one},
    h264::{AccessUnit, Parameters},
};

type Output = extern "C" fn(*mut c_void, i32, u32, *mut c_void, i64, i32);
unsafe extern "C" {
    fn union_decoder_create(
        sps: *const u8,
        sps_len: usize,
        pps: *const u8,
        pps_len: usize,
        output: Output,
        context: *mut c_void,
        status: *mut i32,
        hardware: *mut i32,
    ) -> *mut c_void;
    fn union_decoder_submit(decoder: *mut c_void, bytes: *const u8, len: usize, index: i64) -> i32;
    fn union_decoder_wait(decoder: *mut c_void) -> i32;
    fn union_decoder_destroy(decoder: *mut c_void) -> i32;
    fn union_image_retain(image: *mut c_void);
    fn union_image_release(image: *mut c_void);
    fn union_window_create() -> *mut c_void;
    fn union_window_poll(window: *mut c_void, displayed: *mut i32) -> i32;
    fn union_window_enqueue(window: *mut c_void, image: *mut c_void, pts: i64, scale: i32) -> i32;
    fn union_window_destroy(window: *mut c_void) -> i32;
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
}
struct Image {
    raw: NonNull<c_void>,
    pts: i64,
    scale: i32,
    counts: Arc<Counts>,
}
// SAFETY: CVPixelBuffers are retained before handoff, never mutated, and only
// used on the main thread. CoreVideo retain/release are thread-safe.
unsafe impl Send for Image {}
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
extern "C" fn output(
    context: *mut c_void,
    status: i32,
    flags: u32,
    image: *mut c_void,
    pts: i64,
    scale: i32,
) {
    // SAFETY: Box<State> is stable and alive through wait + invalidate, including
    // error paths. No callback can run after decoder destruction returns.
    let state = unsafe { &*context.cast::<State>() };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        state.counts.callbacks.fetch_add(1, Ordering::Relaxed);
        if flags & 1 != 0 {
            state.counts.asynchronous.fetch_add(1, Ordering::Relaxed);
        }
        if status != 0 || flags & 2 != 0 || scale <= 0 {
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
struct Decoder<'a> {
    raw: Option<NonNull<c_void>>,
    state: &'a State,
    _main: PhantomData<Rc<()>>,
}
impl<'a> Decoder<'a> {
    fn new(p: &Parameters, state: &'a State) -> Result<Self, String> {
        let (mut status, mut hardware) = (-1, 0);
        // SAFETY: validated nonempty parameter slices live for this call and
        // CoreMedia copies them. State stays live for the complete session.
        let raw = unsafe {
            union_decoder_create(
                p.sps.as_ptr(),
                p.sps.len(),
                p.pps.as_ptr(),
                p.pps.len(),
                output,
                std::ptr::from_ref(state).cast_mut().cast(),
                &mut status,
                &mut hardware,
            )
        };
        let raw = NonNull::new(raw)
            .ok_or_else(|| format!("hardware-required decoder create failed: OSStatus {status}"))?;
        let mut decoder = Self {
            raw: Some(raw),
            state,
            _main: PhantomData,
        };
        if hardware != 1 {
            decoder.shutdown()?;
            return Err("hardware verification returned false".into());
        }
        Ok(decoder)
    }
    fn submit(&self, unit: &AccessUnit, index: usize) -> Result<(), String> {
        // SAFETY: live session, bounded bytes copied into a CMBlockBuffer by the
        // bridge; native code does not retain a borrowed Vec pointer.
        let status = unsafe {
            union_decoder_submit(
                self.raw.unwrap().as_ptr(),
                unit.avcc.as_ptr(),
                unit.avcc.len(),
                index as i64,
            )
        };
        check(status, "VTDecompressionSessionDecodeFrame")
    }
    fn wait(&self) -> Result<(), String> {
        // SAFETY: live session and still-owned callback context; main thread.
        check(
            unsafe { union_decoder_wait(self.raw.unwrap().as_ptr()) },
            "VTDecompressionSessionWaitForAsynchronousFrames",
        )
    }
    fn shutdown(&mut self) -> Result<(), String> {
        if let Some(raw) = self.raw.take() {
            // SAFETY: unique native handle. Wait, invalidate, release complete
            // before State can be dropped, even when native wait reports error.
            let status = unsafe { union_decoder_destroy(raw.as_ptr()) };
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
impl Drop for Decoder<'_> {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}
struct Window {
    raw: Option<NonNull<c_void>>,
    pending: RefCell<Option<Image>>,
    _main: PhantomData<Rc<()>>,
}
impl Window {
    fn new() -> Result<Self, String> {
        // SAFETY: run() is invoked from main. Bridge additionally checks NSThread.
        let raw = unsafe { union_window_create() };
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
    fn enqueue(&self, image: &Image) -> Result<bool, String> {
        // SAFETY: window and retained immutable image are live. CoreMedia and
        // the renderer retain the image when the local sample buffer is released.
        let status = unsafe {
            union_window_enqueue(
                self.raw.unwrap().as_ptr(),
                image.raw.as_ptr(),
                image.pts,
                image.scale,
            )
        };
        match status {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(format!("native image sample enqueue failed: {status}")),
        }
    }
    fn shutdown(&mut self) -> Result<(), String> {
        self.pending.get_mut().take();
        if let Some(raw) = self.raw.take() {
            // SAFETY: unique main-thread window; flush/detach/close then release.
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
fn check(status: i32, op: &str) -> Result<(), String> {
    if status == 0 {
        Ok(())
    } else {
        Err(format!("{op}: OSStatus {status}"))
    }
}
#[derive(Default, Debug)]
pub struct Report {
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
                window.enqueue(image)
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
/// Explicit native acceptance entrypoint. Never called by unit tests.
pub fn run(units: &[AccessUnit], seconds: u32, headless: bool) -> Result<Report, String> {
    let state = Box::new(State {
        queue: CallbackQueue::new(8),
        counts: Arc::default(),
    });
    let mut report = Report::default();
    let mut window = if headless { None } else { Some(Window::new()?) };
    let mut decoder: Option<Decoder<'_>> = None;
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
            decoder = Some(Decoder::new(&unit.parameters, &state)?);
            generation = unit.parameters.generation;
            report.sessions += 1;
        }
        let scheduled = Duration::from_secs_f64(index as f64 / 30.0);
        while start.elapsed() < scheduled {
            drain(&state, window.as_ref(), &mut report)?;
            std::thread::sleep(Duration::from_millis(2));
        }
        decoder.as_ref().unwrap().submit(unit, index)?;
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
