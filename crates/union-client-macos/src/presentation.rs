//! A one-slot completed-image handoff. This module does not drive control,
//! start a worker, pump AppKit events, or create a window.
use std::{
    marker::PhantomData,
    rc::Rc,
    sync::{Arc, Mutex},
};

use union_core::video::{AuMeta, VideoScope};
use union_net::{ClientConnection, PresentationAuthority, VideoReader};

use crate::{native::Image, stream::DecodedFrame, view_timing::ViewerTiming};

pub(crate) fn is_main_thread() -> bool {
    unsafe extern "C" {
        fn pthread_main_np() -> std::ffi::c_int;
    }
    // SAFETY: macOS pthread query has no arguments or ownership effects.
    (unsafe { pthread_main_np() }) == 1
}

fn require_main_thread() -> Result<(), String> {
    if is_main_thread() {
        Ok(())
    } else {
        Err("presentation requires the process main thread".into())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EnqueueStatus {
    /// No new work was accepted, including polls of an outstanding job.
    Busy,
    /// Asynchronous processing started for this source; flush owns its retirement.
    Started,
    /// The worker finished without a drawable. No image is borrowed now.
    NoDrawable,
    /// Native display mode sampled at admission, not at decode.
    Enqueued(u8),
}

/// Opaque proof of which submitted image was observed. Copied by value;
/// never a Rust pointer or a timestamp on the Windows clock.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PictureStamp {
    pub(crate) number: u64,
    received_ns: u64,
    // Filled by the renderer at admission, before a later mode switch.
    mode: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImageObservation {
    Missing,
    Displayed(PictureStamp),
}

/// The renderer is owned by the main-thread presenter. Operations must not
/// pump the run loop, wait for native work or reenter the presenter, control
/// owner or producer. Dropping it must dispose of its resources.
pub trait PresentationRenderer {
    /// Only `Enqueued` transfers the image to the display queue.
    fn enqueue(
        &mut self,
        frame: DecodedFrame<'_>,
        stamp: PictureStamp,
    ) -> Result<EnqueueStatus, String>;

    /// Start or poll the same flush, discarding queued and displayed images.
    /// False means still in flight; no successor may enqueue until true.
    fn flush(&mut self) -> Result<bool, String>;

    /// Optional renderer-owned observation, not a distinct displayed frame.
    fn observe_image(&mut self) -> Result<ImageObservation, String> {
        Ok(ImageObservation::Missing)
    }
}

/// This end may be moved to the decoder's owner; only a typed consumer can publish.
pub struct PresentationOutput(pub(crate) Output<Image, PresentationAuthority>);

/// Last renderer progress, local to the bound generation. Busy polls leave it unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnqueueAttempt {
    Started(u64),
    Enqueued(u64),
}

/// Separate from the decoder's completed count (`StreamReport::completed`).
#[derive(Clone, Copy, Debug, Default)]
pub struct PresentationReport {
    pub enqueued: usize,
    pub renderer_backpressure: usize,
    pub displayed_image_observations: usize,
    pub last_attempt: Option<EnqueueAttempt>,
    pub last_display_mode: u8,
    /// Window-lifetime enqueue number of the last observed picture.
    pub observed_picture: usize,
}

pub struct Presentation<R> {
    // Drop the input (revoke / clear) before disposing of the renderer.
    input: Presenter<Image, PresentationAuthority>,
    renderer: Adapter<R>,
    _main: PhantomData<Rc<()>>,
}

impl<R: PresentationRenderer> Presentation<R> {
    /// Create a handoff for the local owner of an accepted typed reader.
    /// Moving the output to a decoder cannot change that expected owner.
    pub fn new(reader: &VideoReader, renderer: R) -> Result<(Self, PresentationOutput), String> {
        require_main_thread()?;
        let (output, input) = Presenter::pair(reader.presentation_authority());
        Ok((
            Self {
                input,
                renderer: Adapter(renderer),
                _main: PhantomData,
            },
            PresentationOutput(output),
        ))
    }

    /// The exact client's shared borrow spans each renderer call. Client
    /// control publication, retirement and drop need exclusive access, so
    /// cannot overtake the live check and enqueue. Link loss is checked when
    /// locally observed; a later remote close cannot undo a prior enqueue.
    /// The independent read-only handle is not an enqueue permit. The owning
    /// scheduler can use [`ClientConnection::poll_receive`] before service;
    /// `Pending` preserves the cursor without retaining the exclusive borrow.
    ///
    /// ```compile_fail
    /// use union_client_macos::presentation::{Presentation, PresentationRenderer};
    /// use union_net::ClientConnection;
    /// async fn during_read<R: PresentationRenderer>(
    ///     presenter: &mut Presentation<R>, control: &mut ClientConnection,
    /// ) {
    ///     let pending = std::pin::pin!(control.receive());
    ///     presenter.service(control).unwrap();
    ///     let _update = pending.await;
    /// }
    /// ```
    pub fn service(&mut self, control: &ClientConnection) -> Result<(), String> {
        self.service_image(control).map(|_| ())
    }

    pub(crate) fn service_image(&mut self, control: &ClientConnection) -> Result<bool, String> {
        self.input.service_control(control, &mut self.renderer)?;
        if self.input.last_picture.is_some() && !self.input.flushing {
            match self.renderer.0.observe_image() {
                Ok(observation) => return Ok(self.input.observe(observation)),
                Err(error) => {
                    self.input.stop();
                    return Err(error);
                }
            }
        }
        Ok(false)
    }

    pub(crate) fn image_deadline(&self) -> Option<tokio::time::Instant> {
        self.input.image_deadline()
    }

    pub(crate) fn fence_desktop(&mut self, through: u64, after: tokio::time::Instant) {
        self.input.desktop_cut = Some(DesktopCut::Waiting { through, after });
    }

    pub(crate) fn desktop_ready(&self) -> bool {
        matches!(
            self.input.desktop_cut,
            Some(DesktopCut::Presenting(Some(_)))
        ) && !self.input.flushing
    }

    pub(crate) fn desktop_preview(&self) -> bool {
        self.input.desktop_preview()
    }

    pub(crate) fn desktop_revealed(&mut self) {
        self.input.desktop_cut = None;
    }

    pub(crate) fn owned_image(&self) -> bool {
        self.input.owned_image()
    }

    /// Clear the old handoff and poll image removal without servicing any
    /// frame. The scheduler calls this before handing a successor to the worker.
    pub(crate) fn quiesce(&mut self, control: &ClientConnection) -> Result<bool, String> {
        self.input
            .quiesce(&control.presentation_authority(), &mut self.renderer)
    }

    pub fn report(&self) -> PresentationReport {
        self.input.report()
    }

    pub(crate) fn timing(&self) -> ViewerTiming {
        self.input.timing()
    }

    // The own-window adapter uses this only for event pumping and disposal;
    // application code cannot take its renderer out of the authority fence.
    pub(crate) fn renderer_mut(&mut self) -> &mut R {
        &mut self.renderer.0
    }

    /// Clear the pending owner immediately, including on window close. The
    /// scheduler must stop/join its decoder owner and dispose of the renderer.
    pub fn stop(&mut self) {
        self.input.stop();
    }
}

struct Adapter<R>(R);
impl<R: PresentationRenderer> Renderer<Image> for Adapter<R> {
    fn enqueue(
        &mut self,
        scope: VideoScope,
        meta: AuMeta,
        image: &Image,
        stamp: PictureStamp,
    ) -> Result<EnqueueStatus, String> {
        self.0.enqueue(DecodedFrame { scope, meta, image }, stamp)
    }

    fn flush(&mut self) -> Result<bool, String> {
        self.0.flush()
    }
}

// Shared by the real reader-bound authority and pure ownership tests. Never
// expose this interface or accept an application-provided authority.
pub(crate) trait LiveAuthority: Clone + Eq {
    fn current_scope(&self) -> Option<VideoScope>;
}
impl LiveAuthority for PresentationAuthority {
    fn current_scope(&self) -> Option<VideoScope> {
        self.current_scope()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Source<A> {
    pub(crate) owner: A,
    pub(crate) scope: VideoScope,
}
impl<A: LiveAuthority> Source<A> {
    pub(crate) fn is_current(&self) -> bool {
        self.owner.current_scope() == Some(self.scope)
    }
}

struct Completed<T> {
    meta: AuMeta,
    image: T,
    received: tokio::time::Instant,
    submitted: tokio::time::Instant,
    decoded_at: tokio::time::Instant,
}

struct Slot<T, A> {
    owner: A, // fixed for the pair's lifetime, even between generations
    source: Option<Source<A>>,
    // Keep the exact source already retained by Sharp until its job finishes.
    // Only the one waiting frame is replaceable. Revoke drops both before VT drain.
    processing: Option<Completed<T>>,
    frame: Option<Completed<T>>,
    superseded_jobs: usize,
    stopped: bool,
}
impl<T, A> Slot<T, A> {
    fn revoke(&mut self) {
        self.source = None;
        self.processing = None;
        self.frame = None;
    }

    fn stop(&mut self) {
        self.revoke();
        self.stopped = true;
    }
}

pub(crate) struct Output<T, A>(Arc<Mutex<Slot<T, A>>>);
impl<T, A: LiveAuthority> Output<T, A> {
    pub(crate) fn bind(&mut self, source: &Source<A>) -> Result<(), String> {
        let mut slot = self.0.lock().map_err(|_| "presentation handoff poisoned")?;
        if slot.stopped || slot.source.is_some() {
            return Err("presentation handoff stopped or already bound".into());
        }
        if source.owner != slot.owner || !source.is_current() {
            return Err(
                "presentation source does not match the live handoff owner and scope".into(),
            );
        }
        slot.source = Some(source.clone());
        Ok(())
    }

    pub(crate) fn complete(
        &mut self,
        source: &Source<A>,
        meta: AuMeta,
        image: T,
        received: tokio::time::Instant,
        submitted: tokio::time::Instant,
    ) -> Result<bool, String> {
        // Start at the decoder's completed-image handoff, before any lock
        // wait. Replacement and revocation discard this AU's timestamp too.
        let decoded_at = tokio::time::Instant::now();
        let frame = Completed {
            meta,
            image,
            received,
            submitted,
            decoded_at,
        };
        let mut slot = self.0.lock().map_err(|_| "presentation handoff poisoned")?;
        if slot.stopped {
            return Err("presentation handoff stopped".into());
        }
        // A main-thread tick can revoke us while the owner's decode is in
        // flight. That completion releases its image without reopening the slot.
        Ok(slot.source.as_ref() == Some(source) && slot.frame.replace(frame).is_some())
    }

    pub(crate) fn revoke(&mut self) -> usize {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        slot.revoke();
        std::mem::take(&mut slot.superseded_jobs)
    }
}
impl<T, A> Drop for Output<T, A> {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).stop();
    }
}

pub(crate) trait Renderer<T> {
    fn enqueue(
        &mut self,
        scope: VideoScope,
        meta: AuMeta,
        image: &T,
        stamp: PictureStamp,
    ) -> Result<EnqueueStatus, String>;
    fn flush(&mut self) -> Result<bool, String>;
}

#[derive(Clone, Copy)]
enum DesktopCut {
    Waiting {
        through: u64,
        after: tokio::time::Instant,
    },
    // Keep the reveal fence conservative until AppKit removes the cover.
    Presenting(Option<tokio::time::Instant>),
}

pub(crate) struct Presenter<T, A> {
    slot: Arc<Mutex<Slot<T, A>>>,
    // Includes an in-flight Sharp job even before the first actual enqueue.
    renderer_source: Option<Source<A>>,
    last_enqueue: Option<tokio::time::Instant>,
    receipt_epoch: Option<tokio::time::Instant>,
    last_picture: Option<PictureStamp>,
    retired_through: u64,
    visible_receipt: Option<tokio::time::Instant>,
    desktop_cut: Option<DesktopCut>,
    timing: ViewerTiming,
    flushing: bool,
    report: PresentationReport,
}
impl<T> Presenter<T, PresentationAuthority> {
    pub(crate) fn service_control(
        &mut self,
        control: &ClientConnection,
        renderer: &mut impl Renderer<T>,
    ) -> Result<(), String> {
        self.service(&control.presentation_authority(), renderer)
    }
}
impl<T, A: LiveAuthority> Presenter<T, A> {
    pub(crate) fn report(&self) -> PresentationReport {
        self.report
    }

    pub(crate) fn timing(&self) -> ViewerTiming {
        ViewerTiming {
            since_last_enqueue: self
                .last_enqueue
                .and_then(|last| tokio::time::Instant::now().checked_duration_since(last)),
            ..self.timing
        }
    }

    pub(crate) fn observe(&mut self, image: ImageObservation) -> bool {
        self.visible_receipt = None;
        let (ImageObservation::Displayed(stamp), Some(last), Some(epoch)) =
            (image, self.last_picture, self.receipt_epoch)
        else {
            return false;
        };
        if stamp.number <= self.retired_through
            || stamp.number > last.number
            || stamp.number < self.report.observed_picture as u64
            || stamp.received_ns > last.received_ns
        {
            return false;
        }
        let received = epoch + std::time::Duration::from_nanos(stamp.received_ns);
        self.visible_receipt = Some(received);
        self.report.displayed_image_observations += 1;
        if self.report.observed_picture != stamp.number as usize {
            self.report.observed_picture = stamp.number as usize;
            if let Some(mode) = self.timing.by_display_mode.get_mut(usize::from(stamp.mode)) {
                mode.receive_to_observation
                    .record(tokio::time::Instant::now().duration_since(received));
            }
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn last_submission(&self) -> ImageObservation {
        ImageObservation::Displayed(self.last_picture.expect("no submission"))
    }

    fn owned_image(&self) -> bool {
        self.last_picture.is_some()
            && !self.flushing
            && self.renderer_source.as_ref().is_some_and(|rendered| {
                self.slot.lock().is_ok_and(|slot| {
                    slot.source.as_ref() == Some(rendered) && rendered.is_current()
                })
            })
    }

    // Permission to composite only. A full renderer flush precedes the first
    // post-cut enqueue. Never treat enqueue as evidence of presentation.
    fn desktop_preview(&self) -> bool {
        let Some(DesktopCut::Presenting(Some(first))) = self.desktop_cut else {
            return false;
        };
        self.owned_image()
            && tokio::time::Instant::now()
                < first + std::time::Duration::from_micros(union_core::video::FRAME_AGE_LIMIT_US)
    }

    pub(crate) fn image_deadline(&self) -> Option<tokio::time::Instant> {
        if !self.owned_image() {
            return None;
        }
        // Sample after ownership checks. Transport rechecks the copied cutoff
        // without taking presentation or connection locks from a write poll.
        // Time in read-ahead, decode and renderer queues all counts against
        // input eligibility. Enqueue does not make an old image fresh.
        let visible = self.visible_receipt?;
        let oldest = match self.desktop_cut {
            Some(DesktopCut::Waiting { .. } | DesktopCut::Presenting(None)) => return None,
            Some(DesktopCut::Presenting(Some(first))) => first.min(visible),
            None => visible,
        };
        let deadline =
            oldest + std::time::Duration::from_micros(union_core::video::FRAME_AGE_LIMIT_US);
        (tokio::time::Instant::now() < deadline).then_some(deadline)
    }

    pub(crate) fn pair(owner: A) -> (Output<T, A>, Self) {
        let slot = Arc::new(Mutex::new(Slot {
            owner,
            source: None,
            processing: None,
            frame: None,
            superseded_jobs: 0,
            stopped: false,
        }));
        (
            Output(slot.clone()),
            Self {
                slot,
                renderer_source: None,
                last_enqueue: None,
                receipt_epoch: None,
                last_picture: None,
                retired_through: 0,
                visible_receipt: None,
                desktop_cut: None,
                timing: ViewerTiming::default(),
                flushing: false,
                report: PresentationReport::default(),
            },
        )
    }

    pub(crate) fn service(
        &mut self,
        control_owner: &A,
        renderer: &mut impl Renderer<T>,
    ) -> Result<(), String> {
        let mut slot = match self.slot.lock() {
            Ok(slot) => slot,
            Err(error) => {
                error.into_inner().stop();
                return Err("presentation handoff poisoned".into());
            }
        };
        if *control_owner != slot.owner {
            return Err("presentation requires its original control owner".into());
        }
        // Lock order: handoff -> short transport observation. Transport never
        // enters the handoff; the observation releases its lock before any
        // renderer operation. The caller's exact control borrow is the fence,
        // not this snapshot. Only enqueue holds the handoff for the image borrow.
        match slot.owner.current_scope() {
            None => slot.stop(),
            Some(scope) if slot.source.as_ref().is_some_and(|s| s.scope != scope) => slot.revoke(),
            _ => (),
        }
        // One operation per tick. The next tick checks live control again
        // after any flush, including when a successor was already pending.
        self.flushing |= self.renderer_source.is_some() && self.renderer_source != slot.source;
        // Old video can arrive after its control notice. Finish any pinned
        // work behind the cover, then remove *all* old rasters before the
        // first post-cut enqueue.
        if !self.flushing
            && let Some(cut) = self.desktop_cut
            && slot.processing.is_none()
            && let Some(frame) = &slot.frame
        {
            let remove = match cut {
                DesktopCut::Waiting { through, after } => {
                    frame.meta.capture_us > through && frame.received > after
                }
                DesktopCut::Presenting(Some(first)) => {
                    tokio::time::Instant::now()
                        >= first
                            + std::time::Duration::from_micros(
                                union_core::video::FRAME_AGE_LIMIT_US,
                            )
                }
                DesktopCut::Presenting(None) => false,
            };
            if remove {
                self.desktop_cut = Some(DesktopCut::Presenting(None));
                self.flushing = self.renderer_source.is_some();
            }
        }
        if self.flushing {
            drop(slot);
            return self.poll_flush(renderer).map(|_| ());
        }
        if let (Some(source), Some(frame)) = (
            &slot.source,
            slot.processing.as_ref().or(slot.frame.as_ref()),
        ) {
            let epoch = *self.receipt_epoch.get_or_insert(frame.received);
            let stamp = PictureStamp {
                number: self.report.enqueued as u64 + 1,
                received_ns: frame.received.duration_since(epoch).as_nanos() as u64,
                mode: 0,
            };
            match renderer.enqueue(source.scope, frame.meta, &frame.image, stamp) {
                Ok(EnqueueStatus::Enqueued(mode)) => {
                    self.report.last_display_mode = mode;
                    let now = tokio::time::Instant::now();
                    self.timing.enqueue_cadence.record(now.into_std());
                    self.timing
                        .receive_to_submit
                        .record(frame.submitted.duration_since(frame.received));
                    self.timing.record(
                        self.last_enqueue
                            .and_then(|last| now.checked_duration_since(last)),
                        frame.decoded_at.duration_since(frame.submitted),
                        now.checked_duration_since(frame.decoded_at),
                        mode,
                        now.checked_duration_since(frame.received),
                    );
                    self.renderer_source.get_or_insert_with(|| source.clone());
                    self.last_enqueue = Some(now);
                    self.last_picture = Some(PictureStamp { mode, ..stamp });
                    if let Some(DesktopCut::Presenting(oldest)) = &mut self.desktop_cut {
                        oldest.get_or_insert(frame.received);
                    }
                    self.report.enqueued += 1;
                    self.report.last_attempt = Some(EnqueueAttempt::Enqueued(frame.meta.sequence));
                    if slot.processing.take().is_none() {
                        slot.frame = None;
                    }
                }
                Ok(EnqueueStatus::Started) => {
                    self.renderer_source.get_or_insert_with(|| source.clone());
                    self.report.last_attempt = Some(EnqueueAttempt::Started(frame.meta.sequence));
                    if slot.processing.is_none() {
                        slot.processing = slot.frame.take();
                    }
                }
                Ok(EnqueueStatus::Busy) => self.report.renderer_backpressure += 1,
                Ok(EnqueueStatus::NoDrawable) => {
                    self.timing.drawable_misses += 1;
                    self.report.last_attempt = None;
                    // Only interactive read-ahead can supply a replacement.
                    // An IDR barrier or final frame with no successor is retried.
                    if let Some(job) = slot.processing.take() {
                        if slot.frame.is_some() {
                            slot.superseded_jobs += 1;
                        } else {
                            slot.frame = Some(job);
                        }
                    }
                }
                Err(error) => {
                    // Enqueue might have transferred a sample before reporting
                    // failure. Do not retry it; the renderer owner must dispose.
                    self.renderer_source.get_or_insert_with(|| source.clone());
                    slot.stop();
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn quiesce(
        &mut self,
        control_owner: &A,
        renderer: &mut impl Renderer<T>,
    ) -> Result<bool, String> {
        {
            let mut slot = self
                .slot
                .lock()
                .map_err(|_| "presentation handoff poisoned")?;
            if *control_owner != slot.owner || slot.owner.current_scope().is_none() {
                return Err("renderer retirement requires its original live control owner".into());
            }
            slot.revoke();
        }
        self.flushing |= self.renderer_source.is_some();
        self.poll_flush(renderer)
    }

    fn poll_flush(&mut self, renderer: &mut impl Renderer<T>) -> Result<bool, String> {
        if !self.flushing {
            return Ok(true);
        }
        match renderer.flush() {
            Ok(false) => Ok(false),
            Ok(true) => {
                self.flushing = false;
                self.renderer_source = None;
                self.last_picture = None;
                self.retired_through = self.report.enqueued as u64;
                if let Some(DesktopCut::Presenting(oldest)) = &mut self.desktop_cut {
                    *oldest = None;
                }
                self.visible_receipt = None;
                self.report.last_attempt = None;
                Ok(true)
            }
            Err(error) => {
                self.stop();
                Err(error)
            }
        }
    }
}
impl<T, A> Presenter<T, A> {
    fn stop(&mut self) {
        self.slot.lock().unwrap_or_else(|e| e.into_inner()).stop();
    }
}
impl<T, A> Drop for Presenter<T, A> {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    // Pure opaque identity; never changes a session ID or sends traffic.
    #[derive(Clone)]
    pub(crate) struct TestAuthority(Arc<Mutex<Option<VideoScope>>>);
    impl TestAuthority {
        pub(crate) fn new(scope: VideoScope) -> Self {
            Self(Arc::new(Mutex::new(Some(scope))))
        }

        pub(crate) fn set(&self, scope: Option<VideoScope>) {
            *self.0.lock().unwrap() = scope;
        }

        pub(crate) fn source(&self, scope: VideoScope) -> Source<Self> {
            Source {
                owner: self.clone(),
                scope,
            }
        }
    }
    impl PartialEq for TestAuthority {
        fn eq(&self, other: &Self) -> bool {
            Arc::ptr_eq(&self.0, &other.0)
        }
    }
    impl Eq for TestAuthority {}
    impl LiveAuthority for TestAuthority {
        fn current_scope(&self) -> Option<VideoScope> {
            *self.0.lock().unwrap()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn presenter_requires_main_thread() {
        let result = std::thread::spawn(require_main_thread).join().unwrap();
        assert_eq!(
            result.unwrap_err(),
            "presentation requires the process main thread"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn delayed_pre_pause_video_cannot_qualify_an_old_raster_as_returned() {
        use tokio::time::{Instant, advance};
        #[derive(Default)]
        struct Display {
            removed: bool,
            visible: Option<u64>,
            lagging: bool,
        }
        impl Renderer<()> for Display {
            fn enqueue(
                &mut self,
                _: VideoScope,
                meta: AuMeta,
                _: &(),
                _: PictureStamp,
            ) -> Result<EnqueueStatus, String> {
                if !self.lagging {
                    self.visible = Some(meta.capture_us);
                }
                Ok(EnqueueStatus::Enqueued(0))
            }
            fn flush(&mut self) -> Result<bool, String> {
                if self.removed {
                    self.visible = None;
                }
                Ok(self.removed)
            }
        }
        let scope = VideoScope {
            session_id: [1; 16],
            control_generation: 1,
            video_generation: 1,
        };
        let owner = test_support::TestAuthority::new(scope);
        let source = owner.source(scope);
        let (mut output, mut p) = Presenter::pair(owner.clone());
        output.bind(&source).unwrap();
        let mut display = Display::default();
        let mut send = |sequence, capture_us| {
            let now = Instant::now();
            let meta = AuMeta {
                generation: 1,
                config_id: 1,
                sequence,
                capture_us,
                duration_us: 33_333,
                keyframe: sequence == 0,
            };
            output.complete(&source, meta, (), now, now).unwrap();
        };
        send(0, 20);
        p.service(&owner, &mut display).unwrap();
        p.desktop_cut = Some(DesktopCut::Waiting {
            through: 50,
            after: Instant::now(),
        });
        advance(std::time::Duration::from_secs(1)).await;
        send(1, 50);
        p.service(&owner, &mut display).unwrap();
        assert!(p.image_deadline().is_none());
        send(2, 51);
        p.service(&owner, &mut display).unwrap();
        assert!(p.flushing && p.image_deadline().is_none());
        assert_eq!(display.visible, Some(50));
        assert!(!p.desktop_preview());
        display.removed = true;
        p.service(&owner, &mut display).unwrap();
        assert!(display.visible.is_none() && p.image_deadline().is_none());
        assert!(!p.desktop_preview(), "flush alone is not a replacement");
        p.service(&owner, &mut display).unwrap();
        assert!(
            p.desktop_preview() && p.image_deadline().is_none(),
            "a post-cut raster can composite without arming input"
        );
        let visible = p.last_submission();
        p.observe(visible);
        assert_eq!(display.visible, Some(51));
        let first = p.image_deadline().unwrap();
        display.lagging = true;
        advance(std::time::Duration::from_millis(210)).await;
        send(3, 52);
        p.service(&owner, &mut display).unwrap();
        p.observe(visible);
        assert_eq!(display.visible, Some(51));
        assert_eq!(p.image_deadline(), Some(first));
        advance(std::time::Duration::from_millis(42)).await;
        assert!(p.image_deadline().is_none());
        assert!(
            !p.desktop_preview(),
            "a later enqueue cannot extend the first receipt"
        );
        send(4, 53);
        p.service(&owner, &mut display).unwrap();
        assert!(display.visible.is_none() && p.image_deadline().is_none());
        display.lagging = false;
        p.service(&owner, &mut display).unwrap();
        assert!(!p.observe(visible), "retired stamps cannot cross a flush");
        p.observe(p.last_submission());
        assert_eq!(display.visible, Some(53));
        assert!(p.image_deadline().unwrap() > first);
    }

    #[tokio::test(start_paused = true)]
    async fn three_returns_do_not_need_a_window_change_to_get_the_first_metal_observation() {
        use tokio::time::{Instant, advance};
        struct Sharp;
        impl Renderer<()> for Sharp {
            fn enqueue(
                &mut self,
                _: VideoScope,
                _: AuMeta,
                _: &(),
                _: PictureStamp,
            ) -> Result<EnqueueStatus, String> {
                Ok(EnqueueStatus::Enqueued(2))
            }
            fn flush(&mut self) -> Result<bool, String> {
                Ok(true)
            }
        }
        let scope = VideoScope {
            session_id: [1; 16],
            control_generation: 1,
            video_generation: 1,
        };
        let owner = test_support::TestAuthority::new(scope);
        let source = owner.source(scope);
        let (mut output, mut p) = Presenter::pair(owner.clone());
        output.bind(&source).unwrap();
        for sequence in 0..=3 {
            let through = 100 + sequence;
            p.desktop_cut = Some(DesktopCut::Waiting {
                through,
                after: Instant::now(),
            });
            assert!(!p.desktop_preview());
            advance(std::time::Duration::from_millis(2688)).await;
            let now = Instant::now();
            let meta = AuMeta {
                generation: 1,
                config_id: 1,
                sequence,
                capture_us: through + 1,
                duration_us: 16667,
                keyframe: sequence == 0,
            };
            output.complete(&source, meta, (), now, now).unwrap();
            p.service(&owner, &mut Sharp).unwrap();
            if sequence != 0 {
                assert!(!p.desktop_preview());
                p.service(&owner, &mut Sharp).unwrap();
            }
            assert!(p.image_deadline().is_none());
            // Model an occluding compositor: no callback until the new
            // drawable can be seen above the previous pause cover.
            assert!(p.desktop_preview());
            assert!(p.observe(p.last_submission()));
            assert!(p.image_deadline().is_some());
        }
        owner.set(None);
        assert!(!p.desktop_preview() && p.image_deadline().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn both_renderers_require_the_actual_picture_even_after_three_new_submissions() {
        use std::time::Duration;
        use tokio::time::{Instant, advance};
        struct Display(u8);
        impl Renderer<()> for Display {
            fn enqueue(
                &mut self,
                _: VideoScope,
                _: AuMeta,
                _: &(),
                _: PictureStamp,
            ) -> Result<EnqueueStatus, String> {
                Ok(EnqueueStatus::Enqueued(self.0))
            }
            fn flush(&mut self) -> Result<bool, String> {
                Ok(true)
            }
        }
        for mode in 0..=2 {
            let scope = VideoScope {
                session_id: [1; 16],
                control_generation: 1,
                video_generation: 1,
            };
            let owner = test_support::TestAuthority::new(scope);
            let source = owner.source(scope);
            let (mut output, mut p) = Presenter::pair(owner.clone());
            output.bind(&source).unwrap();
            let mut display = Display(mode);
            let first = Instant::now();
            let mut shown = ImageObservation::Missing;
            for sequence in 0..4 {
                let meta = AuMeta {
                    generation: 1,
                    config_id: 1,
                    sequence,
                    capture_us: sequence * 80_000,
                    duration_us: 33_333,
                    keyframe: sequence == 0,
                };
                let now = Instant::now();
                output.complete(&source, meta, (), now, now).unwrap();
                p.service(&owner, &mut display).unwrap();
                if sequence == 0 {
                    assert!(p.image_deadline().is_none());
                    shown = p.last_submission();
                    if mode == 0 {
                        // Fit and Pixel Perfect share an AV renderer. The Fit
                        // image first appears after the Pixel Perfect enqueue.
                        display.0 = 1;
                        advance(Duration::from_millis(80)).await;
                        continue;
                    }
                }
                assert!(p.observe(shown));
                assert_eq!(p.image_deadline(), Some(first + Duration::from_millis(250)));
                advance(Duration::from_millis(80)).await;
            }
            assert!(p.image_deadline().is_none());
            assert_eq!(
                p.timing().by_display_mode[mode as usize]
                    .receive_to_observation
                    .samples,
                1
            );
            assert!(p.observe(p.last_submission()));
            assert_eq!(p.image_deadline(), Some(first + Duration::from_millis(490)));
            assert_eq!(p.report().observed_picture, 4);
            if mode == 0 {
                assert_eq!(
                    p.timing().by_display_mode[1].receive_to_observation.samples,
                    1
                );
            }
            assert!(!p.observe(shown));
            assert!(p.image_deadline().is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn enqueue_cadence_excludes_backpressure_and_partial_final_second() {
        use std::time::Duration;
        use tokio::time::{Instant, advance};

        struct Display {
            ready: bool,
        }
        impl Renderer<()> for Display {
            fn enqueue(
                &mut self,
                _: VideoScope,
                _: AuMeta,
                _: &(),
                _: PictureStamp,
            ) -> Result<EnqueueStatus, String> {
                Ok(if self.ready {
                    EnqueueStatus::Enqueued(0)
                } else {
                    EnqueueStatus::Busy
                })
            }

            fn flush(&mut self) -> Result<bool, String> {
                unreachable!("no ownership change")
            }
        }

        let scope = VideoScope {
            session_id: [1; 16],
            control_generation: 1,
            video_generation: 1,
        };
        let owner = test_support::TestAuthority::new(scope);
        let source = owner.source(scope);
        let (mut output, mut presenter) = Presenter::pair(owner.clone());
        output.bind(&source).unwrap();
        let mut display = Display { ready: false };
        // 59 successes in the first second, then 57 in an incomplete second.
        for sequence in 0..116 {
            let meta = AuMeta {
                generation: 1,
                config_id: 1,
                sequence,
                capture_us: sequence * 33_333,
                duration_us: 33_333,
                keyframe: sequence == 0,
            };
            let now = Instant::now();
            output.complete(&source, meta, (), now, now).unwrap();
            if sequence == 0 {
                presenter.service(&owner, &mut display).unwrap();
                display.ready = true;
            }
            presenter.service(&owner, &mut display).unwrap();
            advance(Duration::from_millis(17)).await;
        }
        let cadence = presenter.timing().enqueue_cadence;
        assert_eq!(cadence.completed_seconds, 1);
        assert_eq!(cadence.peak_frames_in_one_second, 59);
        assert_eq!(cadence.longest_run_ge_55_fps_seconds, 1);
    }

    struct Owned(Arc<AtomicUsize>);
    impl Drop for Owned {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn stop_releases_across_threads_and_rejects_late_completion() {
        let scope = VideoScope {
            session_id: [1; 16],
            control_generation: 1,
            video_generation: 1,
        };
        let meta = AuMeta {
            generation: 1,
            config_id: 1,
            sequence: 0,
            capture_us: 0,
            duration_us: 33_333,
            keyframe: true,
        };
        let owner = test_support::TestAuthority::new(scope);
        let source = owner.source(scope);
        let (mut output, mut presenter) = Presenter::<Owned, _>::pair(owner);
        let releases = Arc::new(AtomicUsize::new(0));
        let worker_releases = releases.clone();
        let (published, ready) = std::sync::mpsc::sync_channel(0);
        let (stopped, shutdown) = std::sync::mpsc::sync_channel(0);
        std::thread::scope(|threads| {
            let worker = threads.spawn(move || {
                output.bind(&source).unwrap();
                assert!(
                    !output
                        .complete(
                            &source,
                            meta,
                            Owned(worker_releases.clone()),
                            tokio::time::Instant::now(),
                            tokio::time::Instant::now()
                        )
                        .unwrap()
                );
                published.send(()).unwrap();
                shutdown.recv().unwrap();
                assert_eq!(
                    output
                        .complete(
                            &source,
                            meta,
                            Owned(worker_releases),
                            tokio::time::Instant::now(),
                            tokio::time::Instant::now()
                        )
                        .unwrap_err(),
                    "presentation handoff stopped"
                );
            });
            ready.recv().unwrap();
            let before_stop = releases.load(Ordering::SeqCst);
            presenter.stop();
            let after_stop = releases.load(Ordering::SeqCst);
            stopped.send(()).unwrap();
            worker.join().unwrap();
            assert_eq!(
                (before_stop, after_stop, releases.load(Ordering::SeqCst)),
                (0, 1, 2)
            );
        });
    }
}
