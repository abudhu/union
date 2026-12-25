use super::{
    DesktopCancellation, EncoderRecoveryStage, LiveRecovery, LiveView, PublishFailure,
    PublishFailureStage, RecoveryStage, RecoveryTrigger,
};
use crate::cli::Access;
use std::{
    fmt::Display,
    future::{Future, poll_fn},
    pin::pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use union_core::{
    geometry::PixelBounds,
    session::{INITIAL_GENERATION, can_rearm_view},
    video::{FRAME_AGE_LIMIT_US, VideoScope},
    wire::SessionId,
};
use union_host_windows::{
    stream::{Event, Produced},
    writer::{ProducerWriter, WriterError},
};
use union_net::{SessionFailure, StreamFailure, VideoFailure};

#[path = "live_input.rs"]
pub(crate) mod live_input;

const WAITING: u8 = 0;
const OPEN: u8 = 1;
const HELD: u8 = 2;
const REVOKED: u8 = 3;
// A revoked gate alone says nothing about why production ended. Only a
// rejected native operation or a closed transport can record cancellation.
const PRODUCTION_REFUSED: u8 = 4;
const TRANSPORT_CLOSED: u8 = 5;
const ITEM_CLOSED: u8 = 6;
const SHORT_LEAD_WINDOW: Duration = Duration::from_millis(12);
const SHORT_LEAD_POLL: Duration = Duration::from_millis(1);

/// One native worker. The reservation and revocation linearize on one atomic;
/// control never waits for a permit, a GPU operation, or native cleanup.
pub(crate) struct Admission {
    state: Arc<AtomicU8>,
    // Published by the capture thread only after a complete first frame.
    // Restarts must use this same selected display and fixed pixel dimensions.
    monitor: OnceLock<CapturedMonitor>,
    input_epoch: Instant,
    input_stop: OnceLock<Instant>,
    desktop: bool,
    #[cfg(all(windows, target_arch = "aarch64"))]
    sleep_epoch: Option<u64>,
    control_until_us: AtomicU64,
    // Zero before bootstrap and during explicit lane retirement.
    input_until_us: AtomicU64,
    picture_expirations: AtomicU64,
    // Unlike a pointer lease, sharing survives a quiet picture. It still
    // requires a published desktop and stops on lane retirement or a switch.
    clipboard_active: Option<AtomicBool>,
    // Odd while the ordinary desktop is unavailable. Even after reopening,
    // a pre-switch lease must never be revived by a newer picture.
    desktop_epoch: AtomicU64,
    // The even epoch that shows a Windows consent prompt, not the ordinary
    // desktop. Zero for none. Only the capture owner writes it.
    prompt_epoch: AtomicU64,
    // Highest source stamp that could still be emitted by the encoder.
    capture_fence_us: AtomicU64,
    #[cfg(all(windows, target_arch = "aarch64"))]
    pub(crate) prompt: crate::prompt::Prompt,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CapturedMonitor {
    pub(crate) bounds: PixelBounds,
    // Identity comparison only. Never dereference or reconstruct an HMONITOR.
    pub(crate) handle: usize,
}

impl Admission {
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::new(AtomicU8::new(WAITING)),
            monitor: OnceLock::new(),
            input_epoch: Instant::now(),
            input_stop: OnceLock::new(),
            desktop: false,
            #[cfg(all(windows, target_arch = "aarch64"))]
            sleep_epoch: None,
            control_until_us: AtomicU64::new(0),
            input_until_us: AtomicU64::new(0),
            picture_expirations: AtomicU64::new(0),
            clipboard_active: None,
            desktop_epoch: AtomicU64::new(0),
            prompt_epoch: AtomicU64::new(0),
            capture_fence_us: AtomicU64::new(0),
            #[cfg(all(windows, target_arch = "aarch64"))]
            prompt: Default::default(),
        }
    }

    pub(crate) fn desktop() -> Self {
        Self {
            desktop: true,
            #[cfg(all(windows, target_arch = "aarch64"))]
            sleep_epoch: (*crate::desktop_pipe::MANAGED)
                .then(|| crate::desktop_pipe::sleep_epoch(true)),
            ..Self::new()
        }
    }

    // Only the control owner can attest that its event loop is running.
    // This is a worker watchdog fence, never a picture or input renewal.
    pub(crate) fn control_progress(&self, now: Instant) {
        let until = now + Duration::from_secs(5);
        self.control_until_us.store(
            until.duration_since(self.input_epoch).as_micros() as u64,
            Ordering::Release,
        );
    }

    pub(crate) fn control_responsive(&self, now: Instant) -> bool {
        now.duration_since(self.input_epoch).as_micros()
            < u128::from(self.control_until_us.load(Ordering::Acquire))
    }

    pub(crate) fn publish_monitor(
        &self,
        monitor: &super::MonitorInfo,
        handle: usize,
        size: (i32, i32),
    ) -> Result<(), String> {
        let bounds = PixelBounds {
            left: monitor.left,
            top: monitor.top,
            right: monitor.right,
            bottom: monitor.bottom,
        };
        let target = CapturedMonitor { bounds, handle };
        if handle == 0
            || size.0 <= 0
            || size.1 <= 0
            || bounds.right.checked_sub(bounds.left) != Some(size.0)
            || bounds.bottom.checked_sub(bounds.top) != Some(size.1)
            || self.monitor.get_or_init(|| target) != &target
        {
            return Err("captured pixels do not match the selected input display".into());
        }
        Ok(())
    }

    pub(crate) fn published_picture(&self, frame_end: Instant, stop: Instant) {
        self.publish_at(Instant::now(), frame_end, stop);
    }

    fn publish_at(&self, now: Instant, frame_end: Instant, stop: Instant) {
        let stop = if self.desktop {
            stop
        } else {
            *self.input_stop.get_or_init(|| stop)
        };
        if now < stop {
            // Even a gap entirely between two guard samples breaks continuity.
            self.expire_picture(self.input_until_us.load(Ordering::Acquire), now);
            if let Some(active) = &self.clipboard_active {
                active.store(true, Ordering::Release);
            }
        }
        let until = frame_end
            .min(stop)
            .saturating_duration_since(self.input_epoch);
        self.input_until_us
            .store(until.as_micros() as u64, Ordering::Release);
    }

    pub(crate) fn enable_clipboard(&mut self) {
        self.clipboard_active = Some(AtomicBool::new(false));
    }

    #[cfg(any(test, all(windows, target_arch = "aarch64")))]
    pub(crate) fn clipboard_epoch(&self, now: Instant) -> Option<u64> {
        let epoch = self.desktop_epoch();
        let within_session = if self.desktop {
            self.control_responsive(now)
        } else {
            self.input_stop.get().is_some_and(|stop| now < *stop)
        };
        (within_session
            && self.clipboard_active.as_ref()?.load(Ordering::Acquire)
            && self.monitor.get().is_some()
            && !self.desktop_blocked(Some(epoch))
            && !self.is_prompt(epoch)
            && self.is_live())
        .then_some(epoch)
    }

    pub(crate) fn desktop_epoch(&self) -> u64 {
        self.desktop_epoch.load(Ordering::Acquire)
    }

    pub(crate) fn desktop_blocked(&self, prior: Option<u64>) -> bool {
        let current = self.desktop_epoch();
        current & 1 != 0 || prior.is_some_and(|epoch| epoch != current)
    }

    // Both capture and input can observe loss. Only the capture owner can
    // complete a transition, after closing WGC and checking the same desktop.
    pub(crate) fn pause_desktop(&self) {
        self.desktop_epoch.fetch_or(1, Ordering::SeqCst);
        self.suspend_input();
    }

    /// The input owner's lease lost its desktop. If the capture owner has
    /// already moved on to a newer one, that one is not lost.
    #[cfg(any(test, all(windows, target_arch = "aarch64")))]
    pub(crate) fn pause_lease(&self, lease: Option<u64>) {
        if let Some(epoch) = lease
            && self
                .desktop_epoch
                .compare_exchange(epoch, epoch | 1, Ordering::SeqCst, Ordering::Acquire)
                .is_ok()
        {
            self.suspend_input();
        }
    }

    // Order the last possible reservation against the pause and its notice.
    // Either this sample is included in the fence or it cannot be submitted.
    pub(crate) fn reserve_picture(&self, capture_us: u64) -> bool {
        self.capture_fence_us.store(capture_us, Ordering::SeqCst);
        self.desktop_epoch.load(Ordering::SeqCst) & 1 == 0
    }

    pub(crate) fn capture_fence_us(&self) -> u64 {
        self.capture_fence_us.load(Ordering::SeqCst)
    }

    pub(crate) fn is_prompt(&self, epoch: u64) -> bool {
        epoch != 0 && self.prompt_epoch.load(Ordering::Acquire) == epoch
    }

    pub(crate) fn prompt_open(&self) -> bool {
        self.is_prompt(self.desktop_epoch())
    }

    pub(crate) fn reopen_desktop(&self, paused: u64) -> bool {
        self.reopen(paused, 0)
    }

    /// Continue with a consent prompt instead. It is a new desktop to every
    /// lease: earlier input never reaches it, and its own never outlives it.
    #[cfg(any(test, all(windows, target_arch = "aarch64")))]
    pub(crate) fn reopen_prompt(&self, paused: u64) -> bool {
        self.reopen(paused, paused + 1)
    }

    fn reopen(&self, paused: u64, prompt: u64) -> bool {
        self.suspend_input();
        // Before the epoch opens, so no reader can mistake one for the other.
        self.prompt_epoch.store(prompt, Ordering::Release);
        paused & 1 != 0
            && self.production_open()
            && self
                .desktop_epoch
                .compare_exchange(paused, paused + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }

    pub(crate) fn suspend_input(&self) {
        self.input_until_us.store(0, Ordering::Release);
        if let Some(active) = &self.clipboard_active {
            active.store(false, Ordering::Release);
        }
    }

    pub(crate) fn captured_monitor(&self) -> Option<CapturedMonitor> {
        self.monitor.get().copied()
    }

    pub(crate) fn picture_expirations(&self) -> u64 {
        self.picture_expirations.load(Ordering::Relaxed)
    }

    pub(crate) fn input_enabled(&self, episode: Option<u64>) -> bool {
        self.input_enabled_at(Instant::now())
            && episode.is_none_or(|prior| prior == self.picture_expirations())
    }

    fn input_enabled_at(&self, now: Instant) -> bool {
        let until = self.input_until_us.load(Ordering::Acquire);
        if until == 0
            || self.desktop_blocked(None)
            || self.monitor.get().is_none()
            || (!self.desktop && self.input_stop.get().is_none_or(|stop| now >= *stop))
        {
            return false;
        }
        !self.expire_picture(until, now) && self.is_live()
    }

    fn expire_picture(&self, until: u64, now: Instant) -> bool {
        if until != 0
            && now.saturating_duration_since(self.input_epoch).as_micros() >= u128::from(until)
        {
            // Only retire this picture. A concurrent publication must not be
            // overwritten. The control owner separately fences the old lease.
            if self
                .input_until_us
                .compare_exchange(until, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                self.picture_expirations.fetch_add(1, Ordering::Relaxed);
            }
            return true;
        }
        false
    }

    pub(crate) fn activate(&self) -> bool {
        self.transition(WAITING, OPEN)
    }

    pub(crate) fn start_media_after_handoff<T, U>(
        &self,
        wait_ready: impl FnOnce() -> Result<T, String>,
        setup: impl FnOnce(T, Permit<'_>) -> Result<U, String>,
    ) -> Result<U, String> {
        // The control owner opens admission before handing off the lane. Do
        // not reserve native work while waiting, or after a failed handoff.
        let lane = wait_ready()?;
        let permit = self
            .admit()
            .ok_or("authenticated control authority ended before native media setup")?;
        setup(lane, permit)
    }

    pub(crate) fn admit(&self) -> Option<Permit<'_>> {
        #[cfg(windows)]
        if self.resumed() {
            self.revoke();
        }
        match self
            .state
            .compare_exchange(OPEN, HELD, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => Some(Permit(self)),
            Err(REVOKED) => {
                self.transition(REVOKED, PRODUCTION_REFUSED);
                None
            }
            Err(_) => None,
        }
    }

    /// Only for a production fence whose refusal terminates the operation.
    /// Input guards, optional prefetch and recovery eligibility use is_live:
    /// observing revocation there must not reclassify an independent failure.
    pub(crate) fn production_open(&self) -> bool {
        #[cfg(windows)]
        if self.resumed() {
            self.revoke();
        }
        match self.state.load(Ordering::Acquire) {
            OPEN | HELD => true,
            REVOKED => {
                self.transition(REVOKED, PRODUCTION_REFUSED);
                false
            }
            _ => false,
        }
    }

    pub(crate) fn transport_closed(&self) {
        // A pending video write can see the connection close before the
        // control owner has released held input and called revoke().
        self.state.fetch_max(TRANSPORT_CLOSED, Ordering::AcqRel);
    }

    pub(crate) fn stream_error(&self, error: &StreamFailure) {
        let closed = match error {
            StreamFailure::Closed => true,
            StreamFailure::Connection(error) => {
                let failure = SessionFailure::from(error.clone());
                failure.is_peer_normal_close() || failure.is_transport_timeout()
            }
            StreamFailure::Write(write) => {
                let failure = SessionFailure::from(write.clone());
                error.is_retired_write_stop()
                    || failure.is_peer_normal_close()
                    || failure.is_transport_timeout()
            }
            _ => false,
        };
        if closed {
            self.transport_closed();
        }
    }

    pub(crate) fn writer_error(&self, error: &WriterError) {
        if let WriterError::Transport(VideoFailure::Stream(error)) = error {
            self.stream_error(error);
        }
    }

    pub(crate) fn desktop_cancellation(&self) -> Option<DesktopCancellation> {
        if !self.desktop {
            return None;
        }
        match self.state.load(Ordering::Acquire) {
            PRODUCTION_REFUSED => Some(DesktopCancellation::AuthorityRevoked),
            TRANSPORT_CLOSED => Some(DesktopCancellation::TransportClosed),
            _ => None,
        }
    }

    pub(crate) fn revoke(&self) {
        self.state.fetch_max(REVOKED, Ordering::AcqRel);
    }

    /// WGC can close the selected item between any two native calls. Retire
    /// the same atomic gate as control, without borrowing the native owner.
    pub(crate) fn close_signal(&self) -> impl Fn() + Send + 'static {
        let state = Arc::clone(&self.state);
        move || state.store(ITEM_CLOSED, Ordering::Release)
    }

    pub(crate) fn item_closed(&self) -> bool {
        self.state.load(Ordering::Acquire) == ITEM_CLOSED
    }

    #[cfg(windows)]
    pub(crate) fn resumed(&self) -> bool {
        #[cfg(target_arch = "aarch64")]
        if let Some(epoch) = self.sleep_epoch {
            return union_core::availability::resumed(
                epoch,
                crate::desktop_pipe::sleep_epoch(false),
            );
        }
        false
    }

    pub(crate) fn is_live(&self) -> bool {
        #[cfg(windows)]
        if self.resumed() {
            self.revoke();
            return false;
        }
        matches!(self.state.load(Ordering::Acquire), OPEN | HELD)
    }

    fn transition(&self, from: u8, to: u8) -> bool {
        self.state
            .compare_exchange(from, to, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

pub(crate) struct Permit<'a>(&'a Admission);
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.0.transition(HELD, OPEN); // Never reopen a revoked gate.
    }
}

type InitialMedia<Source, Encoder> = (Source, (u16, u16), Encoder);

impl Admission {
    pub(crate) fn start_initial_media<Report, Source, Encoder, Error: std::fmt::Display>(
        &self,
        report: &mut Report,
        authority_ended: impl Fn() -> Error,
        prepare: impl FnOnce(&mut Report) -> Result<(Source, (u16, u16)), String>,
        start_mft: impl FnOnce(&Source, (u16, u16)) -> Result<Encoder, Error>,
        mft_failed: impl FnOnce(&mut Source, &mut Report, Error) -> String,
    ) -> Result<InitialMedia<Source, Encoder>, String> {
        let (mut source, size) = {
            #[cfg(test)]
            initial_media_tests::revoke_at_cut(self, initial_media_tests::Stage::Wgc);
            let _permit = self
                .admit()
                .ok_or_else(|| format!("before WGC activation: {}", authority_ended()))?;
            prepare(report)?
        };

        // WGC preparation and MFT startup are separate synchronous transactions.
        // Revocation cannot interrupt an admitted transaction, but it prevents
        // the next reservation, including the separate capture-start fences.
        #[cfg(test)]
        initial_media_tests::revoke_at_cut(self, initial_media_tests::Stage::Mft);
        let activated = match self.admit() {
            Some(_permit) => start_mft(&source, size),
            None => Err(authority_ended()),
        };
        match activated {
            Ok(encoder) => Ok((source, size, encoder)),
            Err(error) => Err(mft_failed(&mut source, report, error)),
        }
    }
}

#[cfg(test)]
mod initial_media_tests {
    #[test]
    fn temporary_cut_cannot_reauthorize_old_input() {
        use std::time::Duration;
        let live = super::Admission::new();
        assert!(live.activate());
        live.publish_monitor(
            &crate::report::MonitorInfo {
                index: 0,
                primary: true,
                left: 0,
                top: 0,
                right: 2496,
                bottom: 1664,
            },
            12,
            (2496, 1664),
        )
        .unwrap();
        let start = live.input_epoch;
        let stop = start + Duration::from_secs(300);
        let fresh = start + Duration::from_millis(250);
        let old = live.desktop_epoch();
        live.publish_at(start, fresh, stop);
        assert!(live.input_enabled_at(start));
        live.pause_desktop();
        let pause = live.desktop_epoch();
        live.pause_desktop();
        assert_eq!(live.desktop_epoch(), pause);
        live.publish_at(start + Duration::from_millis(1), fresh, stop);
        assert!(!live.input_enabled_at(start + Duration::from_millis(2)));
        assert!(live.is_live(), "pause must not terminate the viewer");
        assert!(live.reopen_desktop(pause));
        assert!(!live.input_enabled_at(start + Duration::from_millis(3)));
        let returned = start + Duration::from_secs(17);
        live.publish_at(returned, returned + Duration::from_millis(250), stop);
        assert!(live.input_enabled_at(returned));
        assert!(live.desktop_blocked(Some(old)));
        assert!(!live.desktop_blocked(None));
        assert_eq!(live.picture_expirations(), 0);
        live.pause_desktop();
        assert!(
            !live.reopen_desktop(pause),
            "old completion cannot clear a later pause"
        );
        live.revoke();
        assert!(!live.reopen_desktop(live.desktop_epoch()));
    }

    #[test]
    fn a_prompt_is_a_separate_desktop_and_never_shares_the_clipboard() {
        use std::time::Duration;
        let mut live = super::Admission::new();
        live.enable_clipboard();
        assert!(live.activate());
        live.publish_monitor(
            &crate::report::MonitorInfo {
                index: 0,
                primary: true,
                left: 0,
                top: 0,
                right: 2496,
                bottom: 1664,
            },
            12,
            (2496, 1664),
        )
        .unwrap();
        let start = live.input_epoch;
        let stop = start + Duration::from_secs(300);
        let fresh = start + Duration::from_millis(250);
        live.publish_at(start, fresh, stop);
        let ordinary = live.desktop_epoch();
        assert!(live.clipboard_epoch(start).is_some());
        assert!(!live.prompt_open());

        live.pause_desktop();
        assert!(!live.prompt_open());
        assert!(live.reopen_prompt(live.desktop_epoch()));
        let prompt = live.desktop_epoch();
        assert!(live.prompt_open() && live.is_prompt(prompt));
        assert!(live.desktop_blocked(Some(ordinary)), "old lease");
        assert!(!live.input_enabled_at(start), "needs its own picture");
        live.publish_at(start, fresh, stop);
        assert!(live.input_enabled_at(start));
        assert_eq!(live.clipboard_epoch(start), None);

        live.pause_desktop();
        assert!(!live.prompt_open());
        assert!(live.reopen_desktop(live.desktop_epoch()));
        assert!(!live.prompt_open());
        assert!(!live.is_prompt(live.desktop_epoch()));
        assert!(live.desktop_blocked(Some(prompt)), "answered prompt");
        live.publish_at(start, fresh, stop);
        assert!(live.clipboard_epoch(start).is_some());

        let current = live.desktop_epoch();
        live.pause_lease(Some(prompt));
        assert_eq!(live.desktop_epoch(), current, "a late answer");
        assert!(live.input_enabled_at(start));
        live.pause_lease(Some(current));
        assert!(live.desktop_blocked(None) && !live.input_enabled_at(start));
    }

    #[test]
    fn interruption_watermark_covers_in_flight_video_before_any_new_reservation() {
        let live = super::Admission::new();
        assert!(live.activate());
        assert!(live.reserve_picture(100));
        live.pause_desktop();
        assert_eq!(live.capture_fence_us(), 100);
        assert!(!live.reserve_picture(101));
        assert!(live.reopen_desktop(live.desktop_epoch()));
        assert!(live.reserve_picture(201));
        live.pause_desktop();
        assert_eq!(live.capture_fence_us(), 201);
    }

    #[test]
    fn revoked_reopen_is_a_production_refusal_unless_the_item_closed() {
        let live = super::Admission::desktop();
        assert!(live.activate());
        live.pause_desktop();
        let paused = live.desktop_epoch();
        live.revoke();
        assert!(!live.reopen_desktop(paused));
        assert_eq!(
            live.desktop_cancellation(),
            Some(super::DesktopCancellation::AuthorityRevoked)
        );
        live.close_signal()();
        assert_eq!(live.desktop_cancellation(), None);
    }

    #[test]
    fn desktop_watchdog_requires_live_control_even_when_capture_continues() {
        let live = super::Admission::desktop();
        assert!(live.activate());
        let start = live.input_epoch;
        let second = std::time::Duration::from_secs(1);
        assert!(!live.control_responsive(start));
        live.control_progress(start);
        assert!(live.control_responsive(start + second));
        live.control_progress(start + second);
        let stall = start + 6 * second;
        live.publish_at(stall, stall + second, stall + second);
        assert!(!live.control_responsive(stall));
        live.suspend_input();
        live.control_progress(stall);
        assert!(live.control_responsive(stall));
        assert_eq!(live.input_until_us.load(super::Ordering::Acquire), 0);
    }

    #[test]
    fn clipboard_follows_desktop_and_lane_but_not_pointer_or_picture_expiry() {
        use std::time::Duration;
        for desktop in [false, true] {
            let mut live = if desktop {
                super::Admission::desktop()
            } else {
                super::Admission::new()
            };
            let start = live.input_epoch;
            let idle = start + Duration::from_secs(1);
            let end = start + Duration::from_secs(5);
            live.enable_clipboard();
            assert!(live.activate());
            live.control_progress(start);
            live.publish_monitor(
                &crate::report::MonitorInfo {
                    index: 0,
                    primary: true,
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 1080,
                },
                12,
                (1920, 1080),
            )
            .unwrap();
            assert_eq!(live.clipboard_epoch(start), None);
            live.publish_at(start, start + Duration::from_millis(100), end);
            let first = live.clipboard_epoch(start).unwrap();
            assert!(!live.input_enabled_at(idle));
            assert_eq!(live.clipboard_epoch(idle), Some(first));
            live.pause_desktop();
            assert_eq!(live.clipboard_epoch(idle), None);
            assert!(live.reopen_desktop(live.desktop_epoch()));
            assert_eq!(live.clipboard_epoch(idle), None);
            live.publish_at(idle, end, end);
            assert_ne!(live.clipboard_epoch(idle).unwrap(), first);
            live.suspend_input();
            assert_eq!(live.clipboard_epoch(idle), None);
            live.publish_at(idle, end, end);
            assert!(live.clipboard_epoch(idle).is_some());
            assert_eq!(live.clipboard_epoch(end), None);
            live.revoke();
            assert_eq!(live.clipboard_epoch(idle), None);
        }
    }

    #[test]
    fn input_requires_matching_published_pixels_and_live_authority() {
        let live = super::Admission::new();
        assert!(live.activate());
        let mut monitor = crate::report::MonitorInfo {
            index: 1,
            primary: false,
            left: -1920,
            top: -100,
            right: 0,
            bottom: 980,
        };
        assert!(live.publish_monitor(&monitor, 12, (1280, 720)).is_err());
        assert!(!live.input_enabled(None));
        live.publish_monitor(&monitor, 12, (1920, 1080)).unwrap();
        assert_eq!(live.captured_monitor().unwrap().bounds.left, -1920);
        let start = live.input_epoch;
        let fresh = start + std::time::Duration::from_millis(250);
        let stop = start + std::time::Duration::from_secs(1);
        assert!(!live.input_enabled_at(start));
        live.publish_at(start, fresh, stop);
        assert!(live.input_enabled_at(fresh - std::time::Duration::from_nanos(1)));
        let episode = live.picture_expirations();
        live.publish_at(fresh + std::time::Duration::from_millis(20), stop, stop);
        assert!(
            !live.input_enabled(Some(episode)),
            "a gap between samples fences the drag"
        );
        assert_eq!(live.picture_expirations(), episode + 1);
        live.published_picture(stop + std::time::Duration::from_millis(20), stop);
        assert!(live.input_enabled_at(fresh));
        assert!(!live.input_enabled_at(stop), "absolute stop wins");
        assert!(live.is_live(), "normal end still allows terminal receipt");
        live.suspend_input();
        assert!(!live.input_enabled(None));
        assert!(live.publish_monitor(&monitor, 13, (1920, 1080)).is_err());
        assert!(!live.input_enabled(None));
        monitor.left += 1;
        monitor.right += 1;
        assert!(live.publish_monitor(&monitor, 12, (1920, 1080)).is_err());
        assert!(!live.input_enabled(None));
        monitor.left -= 1;
        monitor.right -= 1;
        live.publish_monitor(&monitor, 12, (1920, 1080)).unwrap();
        live.published_picture(fresh, stop);
        assert!(live.input_enabled_at(start));
        assert!(!live.input_enabled_at(fresh), "stalled publisher");
        assert!(live.is_live(), "a stale picture must not tear down video");
        assert!(!live.input_enabled_at(fresh));
        assert_eq!(live.picture_expirations(), 2);
        live.published_picture(stop, stop);
        assert!(
            live.input_enabled_at(fresh),
            "new lease may use fresh pixels"
        );
        live.revoke();
        assert!(!live.input_enabled_at(fresh));
    }
    use super::{Admission, InitialMedia};
    use std::cell::{Cell, RefCell};

    type Trace = RefCell<Vec<&'static str>>;

    const ENDED: &str = "authenticated control authority ended";
    const BEFORE_WGC: &str = "before WGC activation: authenticated control authority ended";
    const NATIVE_WGC_ERROR: &str = "WGC prepare fault";
    const NATIVE_MFT_ERROR: &str = "MFT startup fault";
    const SIZE: (u16, u16) = (1920, 1080);

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum Stage {
        Wgc,
        Mft,
    }

    thread_local! {
        static REVOKE_AT: Cell<Option<Stage>> = const { Cell::new(None) };
    }

    pub(super) fn revoke_at_cut(live: &Admission, stage: Stage) {
        REVOKE_AT.with(|cut| {
            if cut.get() == Some(stage) {
                assert!(live.is_live(), "test cut must start with live authority");
                cut.set(None);
                live.revoke();
            }
        });
    }

    #[derive(Debug)]
    struct Prepared<'a> {
        closed: bool,
        drops: &'a Cell<u32>,
    }

    impl Drop for Prepared<'_> {
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
        }
    }

    fn opened() -> Admission {
        let live = Admission::new();
        assert!(live.activate());
        live
    }

    fn during_effect(live: &Admission, stage: Stage, during: Option<Stage>) {
        if during == Some(stage) {
            assert!(live.is_live());
            assert!(live.admit().is_none(), "effect must retain its permit");
            live.revoke();
        }
    }

    fn startup<'a>(
        live: &Admission,
        trace: &Trace,
        drops: &'a Cell<u32>,
        during: Option<Stage>,
        fails: Option<Stage>,
    ) -> Result<InitialMedia<Prepared<'a>, u8>, String> {
        // The test replaces the native effects, not the authority checks,
        // sequencing, resource ownership or decision to retire WGC.
        live.start_initial_media(
            &mut (),
            || ENDED,
            |_| {
                trace.borrow_mut().push("prepare WGC");
                during_effect(live, Stage::Wgc, during);
                trace.borrow_mut().push("WGC settled");
                if fails == Some(Stage::Wgc) {
                    return Err(NATIVE_WGC_ERROR.into());
                }
                Ok((
                    Prepared {
                        closed: false,
                        drops,
                    },
                    SIZE,
                ))
            },
            |source, size| {
                assert!(!source.closed);
                assert_eq!(size, SIZE);
                trace.borrow_mut().push("start MFT");
                during_effect(live, Stage::Mft, during);
                trace.borrow_mut().push("MFT settled");
                if fails == Some(Stage::Mft) {
                    Err(NATIVE_MFT_ERROR)
                } else {
                    Ok(7)
                }
            },
            |source, _, error| {
                assert!(!source.closed, "retirement must be attempted once");
                trace.borrow_mut().push("close prepared WGC");
                source.closed = true;
                error.to_owned()
            },
        )
    }

    #[test]
    fn revoke_after_wgc_observation_never_enters_preparation() {
        let live = opened();
        let drops = Cell::new(0);
        let trace = Trace::default();
        REVOKE_AT.set(Some(Stage::Wgc));
        let result = startup(&live, &trace, &drops, None, None);
        assert!(!live.is_live());
        assert!(
            trace.borrow().is_empty(),
            "WGC began after revocation: {trace:?}"
        );
        assert_eq!(result.unwrap_err(), BEFORE_WGC);
        assert_eq!(drops.get(), 0);
    }

    #[test]
    fn revoke_after_mft_observation_never_enters_activation() {
        let live = opened();
        let drops = Cell::new(0);
        let trace = Trace::default();
        REVOKE_AT.set(Some(Stage::Mft));
        let result = startup(&live, &trace, &drops, None, None);
        assert!(!live.is_live());
        assert!(
            !trace.borrow().contains(&"start MFT"),
            "MFT began after revocation: {trace:?}"
        );
        assert_eq!(result.unwrap_err(), ENDED);
        assert_eq!(
            *trace.borrow(),
            ["prepare WGC", "WGC settled", "close prepared WGC"]
        );
        assert_eq!(drops.get(), 1);
    }

    #[test]
    fn quiet_startup_passes_live_owners_to_the_next_fence() {
        let live = opened();
        let drops = Cell::new(0);
        let trace = Trace::default();
        let (source, size, encoder) = startup(&live, &trace, &drops, None, None).unwrap();
        assert_eq!(
            *trace.borrow(),
            ["prepare WGC", "WGC settled", "start MFT", "MFT settled"]
        );
        assert_eq!((source.closed, size, encoder), (false, SIZE, 7));
        assert_eq!(drops.get(), 0);
        // CreateCaptureSession and StartCapture independently call this CAS
        // after the existing startup-deadline check in Native::stream.
        drop(live.admit().expect("startup leaked its permit"));
        assert!(live.admit().is_some());
        drop(source);
        assert_eq!(drops.get(), 1);
    }

    #[test]
    fn already_revoked_never_enters_either_stage() {
        let live = opened();
        live.revoke();
        let drops = Cell::new(0);
        let trace = Trace::default();
        assert_eq!(
            startup(&live, &trace, &drops, None, None).unwrap_err(),
            BEFORE_WGC
        );
        assert!(trace.borrow().is_empty());
        assert_eq!(drops.get(), 0);
    }

    #[test]
    fn admitted_wgc_settles_but_mft_is_denied_and_wgc_closes_once() {
        let live = opened();
        let drops = Cell::new(0);
        let trace = Trace::default();
        assert_eq!(
            startup(&live, &trace, &drops, Some(Stage::Wgc), None).unwrap_err(),
            ENDED
        );
        assert_eq!(
            *trace.borrow(),
            ["prepare WGC", "WGC settled", "close prepared WGC"]
        );
        assert_eq!(drops.get(), 1);
        assert!(!live.is_live());
        assert!(live.admit().is_none());
        assert!(!live.activate());
    }

    #[test]
    fn admitted_mft_settles_but_later_capture_reservation_is_denied() {
        let live = opened();
        let drops = Cell::new(0);
        let trace = Trace::default();
        let (source, size, encoder) =
            startup(&live, &trace, &drops, Some(Stage::Mft), None).unwrap();
        assert_eq!(
            *trace.borrow(),
            ["prepare WGC", "WGC settled", "start MFT", "MFT settled"]
        );
        assert_eq!((source.closed, size, encoder), (false, SIZE, 7));
        assert_eq!(
            drops.get(),
            0,
            "caller still owns WGC for normal failure retirement"
        );
        // This is the same Admission used by both native capture-start
        // reservations; the first cannot pass, so no later one can begin.
        assert!(live.admit().is_none());
        assert!(!live.is_live());
        assert!(!live.activate());
        drop(source);
        assert_eq!(drops.get(), 1);
    }

    #[test]
    fn admitted_native_error_keeps_precedence_over_revocation() {
        for (stage, error, expected) in [
            (
                Stage::Wgc,
                NATIVE_WGC_ERROR,
                vec!["prepare WGC", "WGC settled"],
            ),
            (
                Stage::Mft,
                NATIVE_MFT_ERROR,
                vec![
                    "prepare WGC",
                    "WGC settled",
                    "start MFT",
                    "MFT settled",
                    "close prepared WGC",
                ],
            ),
        ] {
            let live = opened();
            let drops = Cell::new(0);
            let trace = Trace::default();
            let result = startup(&live, &trace, &drops, Some(stage), Some(stage));
            assert_eq!(result.unwrap_err(), error);
            assert_eq!(*trace.borrow(), expected);
            assert_eq!(drops.get(), u32::from(stage == Stage::Mft));
            assert!(live.admit().is_none());
        }
    }
}

pub(crate) struct SourceEpoch {
    frequency: i64,
    epoch_upper_100ns: i64,
}

pub(crate) struct CaptureWindow<'a> {
    pub(crate) live: &'a Admission,
    pub(crate) before_epoch: Instant,
    pub(crate) stop: Instant,
    pub(crate) stall: Instant,
}

pub(crate) struct DequeuedFrame {
    pub(crate) relative: i64,
    pub(crate) prior: Option<i64>,
    pub(crate) qpc: i64,
    pub(crate) at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaptureRejection {
    SourceTime(SourceTimeRejection),
    DesktopPaused,
    Stopped,
    Stalled,
    Revoked,
}

impl CaptureWindow<'_> {
    fn check(&self, now: Instant, recheck: Option<ShortLead>) -> Result<(), CaptureRejection> {
        if !self.live.production_open() {
            Err(CaptureRejection::Revoked)
        } else if now >= self.stop {
            Err(CaptureRejection::Stopped)
        } else if self.live.desktop_blocked(None) {
            Err(CaptureRejection::DesktopPaused)
        } else if now >= self.stall {
            Err(CaptureRejection::Stalled)
        } else if let Some(recheck) = recheck.filter(|recheck| now >= recheck.end) {
            // Preserve the v5 diagnostic from the dequeue sample, not the
            // smaller (or even negative) lead from an intervening retry.
            Err(CaptureRejection::SourceTime(recheck.initial_reason))
        } else {
            Ok(())
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ShortLead {
    end: Instant,
    initial_reason: SourceTimeRejection,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CopyTiming {
    pub(crate) capture_us: u64,
    pub(crate) frame_end: Instant,
    recheck: Option<ShortLead>,
}

impl CopyTiming {
    pub(crate) fn recovered_short_lead(&self) -> bool {
        self.recheck.is_some()
    }

    /// Called by the synchronous GPU boundary, not by the wait loop. Check
    /// the absolute cutoffs again after reserving to avoid late admission.
    pub(crate) fn admit_copy<'a>(
        &self,
        window: &CaptureWindow<'a>,
        now: impl FnOnce() -> Instant,
    ) -> Result<Permit<'a>, CaptureRejection> {
        let permit = window.live.admit().ok_or(CaptureRejection::Revoked)?;
        let now = now();
        window.check(now, self.recheck)?;
        if now >= self.frame_end {
            return Err(CaptureRejection::SourceTime(
                SourceTimeRejection::ExpiredAfterMapping,
            ));
        }
        Ok(permit)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceTimeRejection {
    InvalidOrNonIncreasing,
    FutureVsQpc {
        delta_100ns: Option<i64>,
        frequency_hz: i64,
    },
    BeforeWriterEpoch,
    ExpiredAge,
    ExpiredAfterMapping,
    InsufficientBootstrapTime,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SourceSample {
    pub(crate) capture_us: u64,
    deadline_us: u64,
}

impl SourceSample {
    pub(crate) fn copy_deadline(
        &self,
        before_epoch: Instant,
        now: impl FnOnce() -> Instant,
    ) -> Result<Instant, SourceTimeRejection> {
        let frame_end = before_epoch
            .checked_add(Duration::from_micros(self.deadline_us))
            .ok_or(SourceTimeRejection::InvalidOrNonIncreasing)?;
        if now() >= frame_end {
            return Err(SourceTimeRejection::ExpiredAfterMapping);
        }
        Ok(frame_end)
    }
}

impl SourceEpoch {
    /// Runs inside one already-dequeued WGC lease. It cannot read the pool,
    /// change the source timestamp or reserve native work while sleeping.
    pub(crate) fn check_dequeued<E>(
        &self,
        window: &CaptureWindow<'_>,
        frame: DequeuedFrame,
        mut qpc: impl FnMut() -> Result<i64, E>,
        now: impl Fn() -> Instant,
        mut sleep: impl FnMut(Duration),
    ) -> Result<Result<CopyTiming, CaptureRejection>, E> {
        use CaptureRejection::SourceTime;
        use SourceTimeRejection::{BeforeWriterEpoch, FutureVsQpc, InvalidOrNonIncreasing};
        let map = |counter, at: Instant, recheck| {
            window.check(at, recheck)?;
            let elapsed = at
                .checked_duration_since(window.before_epoch)
                .ok_or(SourceTime(BeforeWriterEpoch))?;
            self.map(frame.relative, counter, elapsed, frame.prior)
                .map_err(SourceTime)
        };
        let mut sample = map(frame.qpc, frame.at, None);
        let mut recheck = None;
        if let Err(SourceTime(
            initial_reason @ FutureVsQpc {
                delta_100ns: Some(lead),
                ..
            },
        )) = sample
            && lead > 0
        {
            let Some(end) = frame.at.checked_add(SHORT_LEAD_WINDOW) else {
                return Ok(Err(SourceTime(InvalidOrNonIncreasing)));
            };
            let limit = end.min(window.stop).min(window.stall);
            // The nominal lead alone must fit strictly before the first
            // cutoff. Passing this check does not relax the QPC comparison.
            if (lead as u128) * 100 >= (limit - frame.at).as_nanos() {
                return Ok(Err(SourceTime(initial_reason)));
            }
            recheck = Some(ShortLead {
                end,
                initial_reason,
            });
            loop {
                let at = now();
                if let Err(reason) = window.check(at, recheck) {
                    return Ok(Err(reason));
                }
                // A sleep request is not a precise wake time. Check before
                // another QPC read and again after that read has completed.
                sleep((limit - at).min(SHORT_LEAD_POLL));
                if let Err(reason) = window.check(now(), recheck) {
                    return Ok(Err(reason));
                }
                let counter = qpc()?;
                sample = map(counter, now(), recheck);
                if !matches!(sample, Err(SourceTime(FutureVsQpc { .. }))) {
                    break;
                }
            }
        }
        Ok(sample.and_then(|sample| {
            let at = now();
            window.check(at, recheck)?;
            let frame_end = sample
                .copy_deadline(window.before_epoch, || at)
                .map_err(SourceTime)?;
            Ok(CopyTiming {
                capture_us: sample.capture_us,
                frame_end,
                recheck,
            })
        }))
    }

    /// A counter sampled after constructing the writer epoch. Allow one QPC
    /// tick at the boundary and round the conversion of this upper bound up.
    pub(crate) fn new(epoch_upper_qpc: i64, frequency: i64) -> Option<Self> {
        if epoch_upper_qpc < 0 || frequency <= 0 {
            return None;
        }
        let upper = scale(epoch_upper_qpc.checked_add(1)?)?;
        let f = i128::from(frequency);
        let ceiling = upper.checked_add(f - 1)?.checked_div(f)?;
        Some(Self {
            frequency,
            epoch_upper_100ns: ceiling.try_into().ok()?,
        })
    }

    // The WGC pool is new but its first surface can carry an older
    // compositor timestamp. Require a real post-return source time.
    pub(crate) fn resume_watermark(&self, qpc: i64, prior: Option<i64>) -> Option<i64> {
        let upper = Self::new(qpc, self.frequency)?.epoch_upper_100ns;
        Some(prior.unwrap_or_default().max(upper))
    }

    pub(crate) fn map(
        &self,
        relative: i64,
        dequeued_qpc: i64,
        since_before_epoch: Duration,
        prior: Option<i64>,
    ) -> Result<SourceSample, SourceTimeRejection> {
        use SourceTimeRejection::{
            BeforeWriterEpoch, ExpiredAge, FutureVsQpc, InvalidOrNonIncreasing as Invalid,
        };

        if relative <= 0 || dequeued_qpc <= 0 || prior.is_some_and(|prior| relative <= prior) {
            return Err(Invalid);
        }
        // WGC supplies compositor QPC time as WinRT TimeSpan (100 ns), not
        // raw ticks. Cover rounding at each end and the documented ±1 QPC
        // tick ambiguity between the compositor and this worker thread.
        let dequeue_lower = scale(dequeued_qpc.checked_sub(1).ok_or(Invalid)?)
            .and_then(|ticks| ticks.checked_div(i128::from(self.frequency)))
            .ok_or(Invalid)?;
        if i128::from(relative.checked_add(1).ok_or(Invalid)?) > dequeue_lower {
            // Diagnostic only: use the same samples without the comparator's
            // conservative shifts. Near-equality may yield a non-positive gap.
            let delta_100ns = scale(dequeued_qpc)
                .and_then(|ticks| ticks.checked_div(i128::from(self.frequency)))
                .and_then(|nominal| i128::from(relative).checked_sub(nominal))
                .and_then(|delta| i64::try_from(delta).ok());
            return Err(FutureVsQpc {
                delta_100ns,
                frequency_hz: self.frequency,
            });
        }
        let from_epoch = relative
            .checked_sub(1)
            .and_then(|time| time.checked_sub(self.epoch_upper_100ns))
            .ok_or(Invalid)?;
        let lower_us = u64::try_from(from_epoch).map_err(|_| BeforeWriterEpoch)? / 10;
        // A strictly newer QPC tick can still duplicate the writer's
        // microsecond stamp. Refuse it before advancing the codec.
        if let Some(prior) = prior
            && prior > self.epoch_upper_100ns
            && (prior - self.epoch_upper_100ns - 1) as u64 / 10 == lower_us
        {
            return Err(Invalid);
        }
        let deadline_us = lower_us.checked_add(FRAME_AGE_LIMIT_US).ok_or(Invalid)?;
        if since_before_epoch >= Duration::from_micros(deadline_us) {
            return Err(ExpiredAge);
        }
        // Sender expiry is at capture_us + age limit + 1 us. Bias the stamp
        // back one tick too, so no inner write poll extends real source age.
        let capture_us = lower_us.checked_sub(1).ok_or(BeforeWriterEpoch)?;
        Ok(SourceSample {
            capture_us,
            deadline_us,
        })
    }
}

fn scale(ticks: i64) -> Option<i128> {
    i128::from(ticks).checked_mul(10_000_000)
}

pub(crate) struct PublishTiming {
    pub(crate) frame_end: Instant,
    pub(crate) after_copy: Instant,
    pub(crate) after_conversion: Instant,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PublishError<E> {
    EntryDeadline,
    // Timer won before any work poll, but the entry sample was still fresh.
    Deadline,
    PendingDeadline,
    Work(E),
    WorkAfterPending(E),
    ReadyLate,
}

#[derive(Debug)]
pub(crate) enum FrameFailure {
    EntryExpiry,
    PendingExpiry,
    SubmittedAge(String),
    Terminal(String),
}

impl From<String> for FrameFailure {
    fn from(error: String) -> Self {
        Self::Terminal(error)
    }
}

pub(crate) enum EncoderAdmission<E> {
    Native(E),
    Writer(WriterError),
}

#[derive(Debug)]
pub(crate) enum EncodeFailure<E> {
    Native(E),
    Writer(WriterError),
    SubmittedAge,
}

impl<E> From<E> for EncodeFailure<E> {
    fn from(error: E) -> Self {
        Self::Native(error)
    }
}

impl<E> From<EncoderAdmission<E>> for EncodeFailure<E> {
    fn from(error: EncoderAdmission<E>) -> Self {
        match error {
            EncoderAdmission::Native(error) => Self::Native(error),
            EncoderAdmission::Writer(error) => Self::Writer(error),
        }
    }
}

impl<E> EncodeFailure<E> {
    pub(crate) fn into_native(self, writer: impl FnOnce(WriterError) -> E) -> E {
        match self {
            Self::Native(error) => error,
            Self::Writer(error) => writer(error),
            Self::SubmittedAge => writer(VideoFailure::FrameAge.into()),
        }
    }
}

/// Enter only after ProcessInput returned successfully and never after the
/// first HaveOutput observation. No polling occurs on refused admission.
pub(crate) fn wait_for_submitted_output<P, E>(
    admit: impl Fn() -> Result<P, EncoderAdmission<E>>,
    mut poll: impl FnMut() -> Result<Option<Event>, E>,
    mut wait: impl FnMut() -> Result<(), E>,
) -> Result<(), EncodeFailure<E>> {
    loop {
        let event = {
            let _permit = match admit() {
                Err(EncoderAdmission::Writer(WriterError::Transport(VideoFailure::FrameAge))) => {
                    return Err(EncodeFailure::SubmittedAge);
                }
                other => other?,
            };
            poll()?
        };
        match event {
            Some(Event::HaveOutput) => return Ok(()),
            Some(_) => (),
            None => wait()?,
        }
    }
}

impl FrameFailure {
    pub(crate) fn from_encode<E>(
        error: EncodeFailure<E>,
        detail: impl FnOnce(EncodeFailure<E>) -> String,
    ) -> Self {
        let submitted_age = matches!(error, EncodeFailure::SubmittedAge);
        let detail = detail(error);
        if submitted_age {
            Self::SubmittedAge(detail)
        } else {
            Self::Terminal(detail)
        }
    }

    pub(crate) fn from_publish(error: PublishError<impl Display>) -> Self {
        match error {
            PublishError::EntryDeadline => Self::EntryExpiry,
            PublishError::PendingDeadline => Self::PendingExpiry,
            PublishError::Deadline => "publish live AU: deadline".to_owned().into(),
            PublishError::Work(error) | PublishError::WorkAfterPending(error) => {
                format!("publish live AU: {error}").into()
            }
            PublishError::ReadyLate => "publish live AU: late completion".to_owned().into(),
        }
    }

    pub(crate) fn detail(self) -> String {
        match self {
            Self::EntryExpiry | Self::PendingExpiry => "publish live AU: deadline".into(),
            Self::SubmittedAge(detail) | Self::Terminal(detail) => detail,
        }
    }

    pub(crate) fn arm_recovery(
        &self,
        view: &mut LiveView,
        live: &Admission,
        generation: u64,
        now: impl FnOnce() -> Instant,
        stop: Instant,
    ) -> Option<Recovery> {
        if !live.is_live() || matches!(self, Self::Terminal(_)) || view.second_recovery.is_some() {
            return None;
        }
        let published = match &view.recovery {
            None if generation == INITIAL_GENERATION => view.frames_published,
            Some(first)
                if generation == INITIAL_GENERATION + 1
                    && first.stage == RecoveryStage::Restarted
                    && matches!(self, Self::PendingExpiry | Self::SubmittedAge(_)) =>
            {
                first.successor_frames_published
            }
            _ => return None,
        };
        let recovery = Recovery::arm(generation, published, view.requested_fps, now, stop)?;
        let trigger = match self {
            Self::EntryExpiry | Self::PendingExpiry => RecoveryTrigger::Publish(
                view.publish_failure
                    .take()
                    .expect("publish expiry diagnostic"),
            ),
            Self::SubmittedAge(_) => RecoveryTrigger::Encoder {
                stage: EncoderRecoveryStage::FrameAgeAfterSubmitBeforeHaveOutput,
            },
            Self::Terminal(_) => unreachable!("terminal failures do not arm recovery"),
        };
        let slot = if generation == INITIAL_GENERATION {
            &mut view.recovery
        } else {
            &mut view.second_recovery
        };
        *slot = Some(LiveRecovery {
            old_frames_published: published,
            successor_frames_published: 0,
            bootstrap: None,
            discarded_bootstrap: None,
            pre_input_expiry: None,
            trigger,
            stage: RecoveryStage::Triggered,
        });
        Some(recovery)
    }
}

pub(crate) fn recovery_error(
    generation: u64,
    trigger: PublishFailureStage,
    error: String,
) -> String {
    let reason = match trigger {
        PublishFailureStage::ExpiredAtEntry => "deadline expired at entry",
        PublishFailureStage::TimerAfterPending => "deadline after Pending",
        PublishFailureStage::WriterFrameAge => "writer frame age",
        PublishFailureStage::WriterFrameAgeAfterPending => "writer frame age after Pending",
        _ => "deadline",
    };
    format!("generation {generation} publish live AU: {reason}; recovery: {error}")
}

impl RecoveryTrigger {
    pub(crate) fn recovery_error(
        &self,
        generation: u64,
        codec: union_core::video::VideoCodec,
        error: String,
    ) -> String {
        match self {
            Self::Publish(trigger) => recovery_error(generation, trigger.stage, error),
            Self::Encoder { .. } => format!(
                "generation {generation} {}: frame age after ProcessInput before HaveOutput; recovery: {error}",
                encoder_label(codec)
            ),
        }
    }
}

pub(crate) fn encoder_label(codec: union_core::video::VideoCodec) -> &'static str {
    match codec {
        union_core::video::VideoCodec::H264 => "live hardware H.264",
        union_core::video::VideoCodec::Hevc => "live hardware HEVC Main",
    }
}

impl LiveView {
    fn interrupted_bootstrap(&mut self) -> Option<LiveRecovery> {
        if self.second_recovery.is_some()
            || !self
                .recovery
                .as_ref()?
                .interrupted_by(self.publish_failure.as_ref()?)
        {
            return None;
        }
        Some(LiveRecovery {
            old_frames_published: 0,
            successor_frames_published: 0,
            bootstrap: None,
            discarded_bootstrap: None,
            pre_input_expiry: None,
            trigger: RecoveryTrigger::Publish(self.publish_failure.take()?),
            stage: RecoveryStage::Triggered,
        })
    }

    pub(crate) fn active_recovery(&mut self) -> Option<&mut LiveRecovery> {
        self.second_recovery.as_mut().or(self.recovery.as_mut())
    }

    pub(crate) fn published(&mut self, capture_us: u64, bootstrap: bool) {
        if let Some(recovery) = self.active_recovery() {
            recovery.successor_frames_published += 1;
            if bootstrap {
                recovery.stage = RecoveryStage::Restarted;
            }
        }
        self.frames_published += 1;
        self.first_frame_published = true;
        self.first_capture_us.get_or_insert(capture_us);
        self.last_capture_us = Some(capture_us);
    }
}

pub(crate) fn check_host_status(
    access: Access,
    session: SessionId,
    status: union_net::HostStatus,
    generation: u64,
) -> Result<(), String> {
    if status.info.session != session
        || status.info.generation != generation
        || status.info.capabilities != access.capabilities()
        || (access == Access::View && status.lease_id.is_some())
    {
        return Err("unexpected authenticated video recovery scope".into());
    }
    Ok(())
}

pub(crate) fn check_successor_scope(
    session: SessionId,
    scope: VideoScope,
    generation: u64,
) -> Result<(), String> {
    if scope.session_id != session
        || scope.control_generation != generation
        || scope.video_generation != generation
    {
        return Err(format!(
            "successor lane did not match authorized video generation {generation}"
        ));
    }
    Ok(())
}

/// Even terminal failure must close the codec if reset failed. Its cleanup
/// evidence is recorded by the owner; never release on an unverified close.
pub(crate) fn cancel_failed_lane<W>(
    writer: &mut W,
    reset: impl FnOnce(&mut W) -> Result<(), String>,
    close: impl FnOnce() -> bool,
    release: impl FnOnce(&mut W) -> Result<(), String>,
) -> Result<(), String> {
    let canceled = reset(writer);
    let verified = close();
    canceled?;
    if verified {
        release(writer)?;
    }
    Ok(())
}

/// Effects live on the COM owner thread. The loop owns each chain until it
/// either finishes or has surrendered its writer ticket and closed the codec.
pub(crate) trait LaneDriver<E, W>: Sized {
    type Closed;
    type Output;

    fn view(&mut self) -> &mut LiveView;
    fn frames(&mut self, encoder: &mut E, writer: &mut W) -> Result<(), FrameFailure>;
    fn reset(writer: &mut W) -> Result<(), String>;
    fn close_encoder(
        &mut self,
        encoder: E,
        discard: bool,
        deadline: Instant,
    ) -> Result<Self::Closed, String>;
    fn release(writer: &mut W) -> Result<(), String>;
    fn restart(
        &mut self,
        closed: Self::Closed,
        retired: RetiredRecovery,
        generation: u64,
    ) -> Result<(E, W), String>;
    /// Replace only the encoder; the already accepted writer remains bound.
    fn reprime(&mut self, encoder: E, writer: &mut W, limit: Recovery) -> Result<E, String>;
    fn abort(self, error: String) -> Result<Self::Output, String>;
    fn finish(
        self,
        encoder: E,
        writer: W,
        capture: Result<(), FrameFailure>,
    ) -> Result<Self::Output, String>;

    fn drive(
        mut self,
        mut encoder: E,
        mut writer: W,
        live: &Admission,
        stop: Instant,
        now: impl Fn() -> Instant,
    ) -> Result<Self::Output, String> {
        let mut generation = INITIAL_GENERATION;
        let mut bootstrap: Option<Recovery> = None;
        loop {
            let capture = self.frames(&mut encoder, &mut writer);
            // Never keep routing into a frozen picture during MFT teardown,
            // successor bootstrap or the final video FIN handshake.
            live.suspend_input();
            // A successor has already been announced, but its first sample
            // expired inside the MFT. No config or reference escaped. Spend
            // at most one local replacement within the original deadline.
            if let Some(limit) = bootstrap
                && matches!(capture, Err(FrameFailure::SubmittedAge(_)))
                && live.is_live()
                && limit.check(now()).is_ok()
                && let Some(lane) = self.view().active_recovery()
                && lane.stage == RecoveryStage::GenerationPublished
                && lane.successor_frames_published == 0
                && lane.discarded_bootstrap.is_none()
                && lane
                    .bootstrap
                    .as_ref()
                    .is_some_and(|b| b.source_to_output_us.is_none() && b.avcc_bytes.is_none())
            {
                encoder = match self.reprime(encoder, &mut writer, limit) {
                    Ok(fresh) => fresh,
                    Err(error) => {
                        drop(writer);
                        return self.abort(format!("replace expired successor bootstrap: {error}"));
                    }
                };
                let lane = self.view().active_recovery().expect("replaced successor");
                lane.discarded_bootstrap = lane.bootstrap.take();
                continue;
            }
            let armed = capture.as_ref().err().and_then(|failure| {
                // An interactive replacement may expire while writing its
                // first IDR. The config is already on the wire: retire the
                // entire lane, not just the encoder. Spend the final advance
                // inside the *same* deadline without claiming any progress.
                if generation == INITIAL_GENERATION + 1
                    && let Some(limit) = bootstrap
                    && live.is_live()
                    && live.captured_monitor().is_some()
                    && limit.check(now()).is_ok()
                    && let Some(recovery) = self.view().interrupted_bootstrap()
                {
                    self.view().second_recovery = Some(recovery);
                    return Some(limit);
                }
                let limit = if live.desktop {
                    now() + RECOVERY_BUDGET
                } else {
                    stop
                };
                failure.arm_recovery(self.view(), live, generation, &now, limit)
            });
            let Some(recovery) = armed else {
                return self.finish(encoder, writer, capture);
            };
            let discard = matches!(capture, Err(FrameFailure::SubmittedAge(_)));
            let retired = recovery.retire(
                &mut writer,
                &now,
                Self::reset,
                |deadline| self.close_encoder(encoder, discard, deadline),
                Self::release,
            );
            drop(writer);
            let (retired, closed) = match retired {
                Ok(pair) => pair,
                Err(error) => return self.abort(error),
            };
            self.view().active_recovery().expect("armed recovery").stage = RecoveryStage::Retired;
            generation += 1;
            bootstrap = Some(recovery);
            (encoder, writer) = match self.restart(closed, retired, generation) {
                Ok(lane) => lane,
                Err(error) => return self.abort(error),
            };
        }
    }
}

const RECOVERY_BUDGET: Duration = Duration::from_secs(5);

/// Per-transition deadline. The original capture stop is never rebased.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Recovery(Instant);

impl Recovery {
    pub(crate) fn arm(
        generation: u64,
        published: u64,
        rate: union_core::session::ViewRate,
        now: impl FnOnce() -> Instant,
        stop: Instant,
    ) -> Option<Self> {
        if published == 0
            || (generation != INITIAL_GENERATION && !can_rearm_view(generation, published, rate))
        {
            return None;
        }
        let trigger = now();
        if trigger >= stop {
            return None;
        }
        Some(Self(
            trigger
                .checked_add(RECOVERY_BUDGET)
                .map_or(stop, |end| end.min(stop)),
        ))
    }

    pub(crate) fn deadline(self) -> Instant {
        self.0
    }

    pub(crate) fn check(self, now: Instant) -> Result<(), String> {
        if now >= self.0 {
            Err("live video recovery deadline".into())
        } else {
            Ok(())
        }
    }

    pub(crate) fn retire<W, C>(
        self,
        writer: &mut W,
        now: impl Fn() -> Instant,
        reset: impl FnOnce(&mut W) -> Result<(), String>,
        quiesce: impl FnOnce(Instant) -> Result<C, String>,
        release: impl FnOnce(&mut W) -> Result<(), String>,
    ) -> Result<(RetiredRecovery, C), String> {
        // If reset or timing fails, still clean up native resources. Never
        // release the retired ticket or advance on unverified teardown.
        let reset = reset(writer);
        let closed = quiesce(self.deadline());
        let closed = match (reset, closed) {
            (Err(reset), Err(closed)) => return Err(format!("{reset}; {closed}")),
            (Err(error), _) | (_, Err(error)) => return Err(error),
            (Ok(()), Ok(closed)) => closed,
        };
        self.check(now())?;
        release(writer)?;
        Ok((RetiredRecovery(self), closed))
    }
}

#[derive(Debug)]
pub(crate) struct RetiredRecovery(Recovery);

impl RetiredRecovery {
    pub(crate) fn admit_restart<'a>(
        &self,
        live: &'a Admission,
        now: impl FnOnce() -> Instant,
    ) -> Result<Permit<'a>, String> {
        let permit = live
            .admit()
            .ok_or("authenticated control authority ended after retirement")?;
        self.0.check(now())?;
        Ok(permit)
    }

    pub(crate) fn request(
        self,
        now: Instant,
        advance: impl FnOnce() -> Result<(), String>,
    ) -> Result<Recovery, String> {
        self.0.check(now)?;
        advance()?;
        Ok(self.0)
    }
}

impl PublishError<WriterError> {
    // An expired, established AU is abandoned, never replayed. Only a
    // witnessed Pending can spend the second restart budget.
    fn classify_age(self, sequence: u64, failure: &mut PublishFailure) -> Self {
        if sequence == 0 {
            return self;
        }
        match self {
            Self::Work(WriterError::Transport(VideoFailure::FrameAge)) => {
                failure.stage = PublishFailureStage::WriterFrameAge;
                Self::EntryDeadline
            }
            Self::WorkAfterPending(WriterError::Transport(VideoFailure::FrameAge)) => {
                failure.stage = PublishFailureStage::WriterFrameAgeAfterPending;
                Self::PendingDeadline
            }
            other => other,
        }
    }
}

impl PublishTiming {
    #[cfg_attr(not(windows), allow(dead_code))] // Used by the Windows caller and the private fixture.
    pub(crate) async fn publish_frame<F: Future<Output = ()>>(
        self,
        view: &mut LiveView,
        now: impl Fn() -> Instant,
        make_timer: impl FnOnce(Instant) -> F,
        writer: &mut ProducerWriter,
        produced: Produced,
    ) -> Result<(), PublishError<WriterError>> {
        let (meta, avcc_bytes) = match &produced {
            Produced::Frame(au) | Produced::Bootstrap { first: au, .. } => au.description(),
        };
        let first = meta.sequence == 0;
        let mut edge = None;
        let result = self
            .publish(
                &mut view.publish_failure,
                now,
                make_timer,
                writer.publish_with_age_edge(produced, first.then_some(&mut edge)),
            )
            .await;
        // The same send future has been dropped; never poll again for evidence.
        if matches!(result, Err(PublishError::PendingDeadline)) {
            let failure = view.publish_failure.as_mut().expect("pending timeout");
            if let Some(progress) = writer.pending_au_progress() {
                failure.pending_au = Some(super::PendingAu {
                    generation: meta.generation,
                    sequence: meta.sequence,
                    keyframe: meta.keyframe,
                    avcc_bytes,
                    completed_fragments: progress.completed_fragments,
                    pending_polls: progress.pending_polls,
                });
            } else if meta.sequence == 0 {
                // Bootstrap's only awaits are config and AU. Every Pending
                // AU fragment has a witness, including its very first poll.
                failure.pending_config_generation = Some(meta.generation);
            }
        }
        // Only the matching work error selected by this wrapper may publish
        // the transient witness. A timer winner or canceled work cannot.
        if matches!(
            result,
            Err(
                PublishError::Work(WriterError::Transport(VideoFailure::FrameAge))
                    | PublishError::WorkAfterPending(WriterError::Transport(
                        VideoFailure::FrameAge
                    ))
            )
        ) && let Some(edge) = edge
        {
            view.publish_failure
                .as_mut()
                .expect("observed work failure")
                .work_edge = Some(edge);
        }
        result.map_err(|error| {
            error.classify_age(
                meta.sequence,
                view.publish_failure.as_mut().expect("publish failure"),
            )
        })
    }

    /// Keep the live publish wrapper's entry check, timer-first select, and
    /// late-success rejection. A ready work error wins unchanged when it is
    /// observed; never poll work after the timer wins just to learn its state.
    pub(crate) async fn publish<T, E, F: Future<Output = ()>>(
        self,
        failure: &mut Option<PublishFailure>,
        now: impl Fn() -> Instant,
        make_timer: impl FnOnce(Instant) -> F,
        work: impl Future<Output = Result<T, E>>,
    ) -> Result<T, PublishError<E>> {
        let frame_end = self.frame_end;
        let entry = now();
        let mut ready_late = None;
        let (stage, error) = if entry >= frame_end {
            // Native production has already advanced the reference chain. Do
            // not start the writer; the owner may retire that whole chain.
            drop(work);
            (
                PublishFailureStage::ExpiredAtEntry,
                PublishError::EntryDeadline,
            )
        } else {
            let timer = make_timer(frame_end);
            let mut observed_pending = false;
            tokio::select! {
                biased;
                _ = timer => {
                    if observed_pending {
                        (PublishFailureStage::TimerAfterPending, PublishError::PendingDeadline)
                    } else {
                        (PublishFailureStage::TimerBeforeFirstPoll, PublishError::Deadline)
                    }
                }
                result = async {
                    // This branch owns the same future until ready or dropped
                    // by select. Observe only its ordinary high-level polls.
                    let mut work = pin!(work);
                    poll_fn(|cx| {
                        let result = work.as_mut().poll(cx);
                        observed_pending |= result.is_pending();
                        result
                    }).await
                } => match result {
                    Err(error) if observed_pending => (PublishFailureStage::WorkError, PublishError::WorkAfterPending(error)),
                    Err(error) => (PublishFailureStage::WorkError, PublishError::Work(error)),
                    Ok(result) => {
                        let at = now();
                        if at < frame_end {
                            return Ok(result);
                        }
                        ready_late = Some(at);
                        (PublishFailureStage::ReadyLate, PublishError::ReadyLate)
                    }
                }
            }
        };
        // The publish future (and any I/O fence it used) is already gone.
        // No conversion, report write, or formatting on successful frames.
        let slack = |at| slack_ns(frame_end, at);
        *failure = Some(PublishFailure {
            stage,
            work_edge: None,
            pending_au: None,
            pending_config_generation: None,
            at_dequeue_slack_ns: None,
            after_copy_slack_ns: slack(self.after_copy),
            after_conversion_slack_ns: slack(self.after_conversion),
            publish_entry_slack_ns: slack(entry),
            ready_late_slack_ns: ready_late.and_then(slack),
        });
        Err(error)
    }
}

fn slack_ns(end: Instant, at: Instant) -> Option<i64> {
    let delta = if let Some(remaining) = end.checked_duration_since(at) {
        i128::try_from(remaining.as_nanos()).ok()?
    } else {
        i128::try_from(at.checked_duration_since(end)?.as_nanos())
            .ok()?
            .checked_neg()?
    };
    i64::try_from(delta).ok()
}

#[cfg(test)]
#[path = "live_publish_tests.rs"]
mod live_publish_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, convert::Infallible};

    const FIRST_QPC: i64 = 11_000_000;
    const QPC_HZ: i64 = 10_000_000;

    fn live_window(live: &Admission, before_epoch: Instant) -> CaptureWindow<'_> {
        assert!(live.activate());
        CaptureWindow {
            live,
            before_epoch,
            stop: before_epoch + Duration::from_secs(2),
            stall: before_epoch + Duration::from_secs(1),
        }
    }

    fn future(lead: i64) -> CaptureRejection {
        CaptureRejection::SourceTime(SourceTimeRejection::FutureVsQpc {
            delta_100ns: Some(lead),
            frequency_hz: QPC_HZ,
        })
    }

    fn gpu_attempt(
        timing: Result<CopyTiming, CaptureRejection>,
        window: &CaptureWindow<'_>,
        at: Instant,
        copies: &Cell<u32>,
    ) -> Result<CopyTiming, CaptureRejection> {
        let timing = timing?;
        let _permit = timing.admit_copy(window, || at)?;
        copies.set(copies.get() + 1);
        Ok(timing)
    }

    #[test]
    fn live_recheck_recovers_measured_leads_with_the_ordinary_source_stamp_and_deadline() {
        let live = Admission::new();
        let before_epoch = Instant::now();
        let first = before_epoch + Duration::from_millis(100);
        let window = live_window(&live, before_epoch);
        let epoch = SourceEpoch::new(QPC_HZ, QPC_HZ).unwrap();
        let mut results = Vec::new();
        let copies = Cell::new(0);
        for lead in [12_451, 95_444] {
            let relative = FIRST_QPC + lead;
            let prior = Some(FIRST_QPC - 100);
            assert_eq!(
                epoch
                    .map(relative, FIRST_QPC, first - before_epoch, prior)
                    .map_err(CaptureRejection::SourceTime),
                Err(future(lead))
            );
            // A simulated 10 MHz QPC read returns ticks for the elapsed
            // monotonic time; it does not skip to the target frame stamp.
            let clock = Cell::new(first);
            let read_qpc =
                || FIRST_QPC + i64::try_from((clock.get() - first).as_nanos() / 100).unwrap();
            let reads = Cell::new(0);
            let result = epoch
                .check_dequeued(
                    &window,
                    DequeuedFrame {
                        relative,
                        prior,
                        qpc: FIRST_QPC,
                        at: first,
                    },
                    || {
                        reads.set(reads.get() + 1);
                        Ok::<_, Infallible>(read_qpc())
                    },
                    || clock.get(),
                    |duration| clock.set(clock.get() + duration),
                )
                .unwrap();
            results.push((
                lead,
                relative,
                prior,
                result,
                reads.get(),
                read_qpc(),
                clock.get(),
            ));
        }
        for (lead, relative, prior, result, reads, qpc, now) in results {
            let copied = gpu_attempt(result, &window, now, &copies)
                .unwrap_or_else(|reason| panic!("measured {lead} did not recover: {reason:?}"));
            assert!(copied.recovered_short_lead());
            assert!(reads > 0);
            assert!(
                qpc >= relative + 2,
                "original comparator must actually pass"
            );
            let ordinary = epoch.map(relative, qpc, now - before_epoch, prior).unwrap();
            assert_eq!(copied.capture_us, ordinary.capture_us);
            assert_eq!(
                copied.frame_end,
                ordinary.copy_deadline(before_epoch, || now).unwrap()
            );
        }
        assert_eq!(copies.get(), 2);
    }

    #[test]
    fn live_recheck_only_waits_on_a_small_positive_lead() {
        use CaptureRejection::SourceTime;
        use SourceTimeRejection::{
            BeforeWriterEpoch, ExpiredAfterMapping, ExpiredAge, InvalidOrNonIncreasing,
        };
        let live = Admission::new();
        let window = live_window(&live, Instant::now());
        let first = window.before_epoch + Duration::from_millis(100);
        let epoch = SourceEpoch::new(QPC_HZ, QPC_HZ).unwrap();
        let copies = Cell::new(0);
        let classify = |frame, now| {
            epoch
                .check_dequeued(
                    &window,
                    frame,
                    || -> Result<i64, Infallible> { panic!("unexpected resample") },
                    || now,
                    |_| panic!("unexpected sleep"),
                )
                .unwrap()
        };
        let frame = |relative| DequeuedFrame {
            relative,
            prior: None,
            qpc: FIRST_QPC,
            at: first,
        };
        for lead in [-1, 0, 120_000, 120_001, i64::MAX - 1 - FIRST_QPC] {
            let timing = classify(frame(FIRST_QPC + lead), first);
            assert_eq!(
                gpu_attempt(timing, &window, first, &copies),
                Err(future(lead))
            );
        }
        let future_relative = FIRST_QPC + 12_451;
        for frame in [
            frame(0),
            frame(i64::MAX),
            DequeuedFrame {
                qpc: i64::MIN,
                ..frame(FIRST_QPC)
            },
            DequeuedFrame {
                prior: Some(future_relative),
                ..frame(future_relative)
            },
        ] {
            let timing = classify(frame, first);
            assert_eq!(
                gpu_attempt(timing, &window, first, &copies),
                Err(SourceTime(InvalidOrNonIncreasing))
            );
        }
        assert_eq!(
            classify(frame(QPC_HZ + 1), first),
            Err(SourceTime(BeforeWriterEpoch))
        );
        let eligible = || frame(FIRST_QPC - 2);
        let timing = classify(eligible(), first).unwrap();
        assert!(!timing.recovered_short_lead());
        let frame_end = timing.frame_end;
        assert_eq!(
            classify(
                DequeuedFrame {
                    at: frame_end,
                    ..eligible()
                },
                frame_end
            ),
            Err(SourceTime(ExpiredAge))
        );
        assert_eq!(
            classify(eligible(), frame_end),
            Err(SourceTime(ExpiredAfterMapping))
        );
        assert_eq!(
            gpu_attempt(Ok(timing), &window, frame_end, &copies),
            Err(SourceTime(ExpiredAfterMapping))
        );
        assert_eq!(copies.get(), 0);
    }

    #[test]
    fn live_recheck_does_not_read_or_copy_on_oversleep_or_revocation() {
        use CaptureRejection::{Revoked, Stalled, Stopped};
        for (reason, after, lateness) in [
            (Stopped, Duration::from_millis(3), Duration::ZERO),
            (Stalled, Duration::from_millis(3), Duration::from_nanos(100)),
            (future(12_451), SHORT_LEAD_WINDOW, Duration::ZERO),
            (future(12_451), SHORT_LEAD_WINDOW, Duration::from_nanos(100)),
            (Revoked, Duration::from_millis(1), Duration::ZERO),
        ] {
            let live = Admission::new();
            let mut window = live_window(&live, Instant::now());
            let first = window.before_epoch + Duration::from_millis(100);
            let cutoff = first + after;
            match reason {
                Stopped => window.stop = cutoff,
                Stalled => window.stall = cutoff,
                _ => {}
            }
            let epoch = SourceEpoch::new(QPC_HZ, QPC_HZ).unwrap();
            let clock = Cell::new(first);
            let sleeps = Cell::new(0);
            let copies = Cell::new(0);
            let timing = epoch
                .check_dequeued(
                    &window,
                    DequeuedFrame {
                        relative: FIRST_QPC + 12_451,
                        prior: None,
                        qpc: FIRST_QPC,
                        at: first,
                    },
                    || -> Result<i64, Infallible> { panic!("read QPC after {reason:?}") },
                    || clock.get(),
                    |duration| {
                        assert!(!duration.is_zero() && duration <= SHORT_LEAD_POLL);
                        // This is the actual atomic gate. Waiting must not hold its permit.
                        drop(live.admit().expect("wait held the native permit"));
                        sleeps.set(sleeps.get() + 1);
                        if reason == Revoked {
                            live.revoke();
                        }
                        clock.set(cutoff + lateness);
                    },
                )
                .unwrap();
            assert_eq!(
                gpu_attempt(timing, &window, clock.get(), &copies),
                Err(reason)
            );
            assert_eq!((sleeps.get(), copies.get()), (1, 0));
        }
    }

    #[test]
    fn live_recheck_keeps_one_absolute_window_and_checks_after_a_clock_read() {
        let live = Admission::new();
        let window = live_window(&live, Instant::now());
        let first = window.before_epoch + Duration::from_millis(100);
        let cutoff = first + SHORT_LEAD_WINDOW;
        let epoch = SourceEpoch::new(QPC_HZ, QPC_HZ).unwrap();
        let relative = FIRST_QPC + 95_444;
        let copies = Cell::new(0);
        for time_passes_in_qpc in [false, true] {
            let clock = Cell::new(first);
            let reads = Cell::new(0);
            let timing = epoch
                .check_dequeued(
                    &window,
                    DequeuedFrame {
                        relative,
                        prior: None,
                        qpc: FIRST_QPC,
                        at: first,
                    },
                    || {
                        reads.set(reads.get() + 1);
                        Ok::<_, Infallible>(if time_passes_in_qpc {
                            clock.set(cutoff);
                            relative + 2 // Would pass, but completed at the cutoff.
                        } else {
                            relative + 1 // Nominally caught up; still fails the unchanged map.
                        })
                    },
                    || clock.get(),
                    |duration| {
                        assert!(!duration.is_zero() && duration <= SHORT_LEAD_POLL);
                        assert!(clock.get() + duration <= cutoff);
                        clock.set(clock.get() + duration);
                    },
                )
                .unwrap();
            assert_eq!(clock.get(), cutoff);
            assert_eq!(reads.get(), if time_passes_in_qpc { 1 } else { 11 });
            assert_eq!(
                gpu_attempt(timing, &window, clock.get(), &copies),
                Err(future(95_444))
            );
            assert_eq!(copies.get(), 0);
        }
    }

    #[test]
    fn live_recheck_uses_fresh_age_and_does_not_retry_other_failures() {
        use CaptureRejection::SourceTime;
        use SourceTimeRejection::{ExpiredAge, InvalidOrNonIncreasing};
        let live = Admission::new();
        let window = live_window(&live, Instant::now());
        let epoch = SourceEpoch::new(QPC_HZ, QPC_HZ).unwrap();
        let relative = FIRST_QPC + 12_451;
        let mapped = epoch
            .map(relative, relative + 2, Duration::from_millis(102), None)
            .unwrap();
        let frame_end = mapped
            .copy_deadline(window.before_epoch, || window.before_epoch)
            .unwrap();
        // Model a pair of QPC/monotonic observations with a source that is
        // initially future by QPC yet passes that check at the age deadline.
        let first = frame_end - SHORT_LEAD_POLL;
        for (next_qpc, reason) in [(0, InvalidOrNonIncreasing), (relative + 2, ExpiredAge)] {
            let clock = Cell::new(first);
            let reads = Cell::new(0);
            let timing = epoch
                .check_dequeued(
                    &window,
                    DequeuedFrame {
                        relative,
                        prior: None,
                        qpc: FIRST_QPC,
                        at: first,
                    },
                    || {
                        reads.set(reads.get() + 1);
                        Ok::<_, Infallible>(next_qpc)
                    },
                    || clock.get(),
                    |duration| clock.set(clock.get() + duration),
                )
                .unwrap();
            let copies = Cell::new(0);
            assert_eq!(
                gpu_attempt(timing, &window, clock.get(), &copies),
                Err(SourceTime(reason))
            );
            assert_eq!((reads.get(), copies.get(), clock.get()), (1, 0, frame_end));
        }
    }

    #[test]
    fn live_recheck_revalidates_cutoffs_and_authority_at_gpu_admission() {
        use CaptureRejection::{Revoked, Stalled, Stopped};
        for reason in [Stopped, Stalled, future(12_451), Revoked] {
            let live = Admission::new();
            let mut window = live_window(&live, Instant::now());
            let first = window.before_epoch + Duration::from_millis(100);
            let cutoff = first + SHORT_LEAD_WINDOW;
            match reason {
                Stopped => window.stop = cutoff - Duration::from_millis(3),
                Stalled => window.stall = cutoff - Duration::from_millis(3),
                _ => {}
            }
            let epoch = SourceEpoch::new(QPC_HZ, QPC_HZ).unwrap();
            let relative = FIRST_QPC + 12_451;
            let clock = Cell::new(first);
            let timing = epoch
                .check_dequeued(
                    &window,
                    DequeuedFrame {
                        relative,
                        prior: None,
                        qpc: FIRST_QPC,
                        at: first,
                    },
                    || {
                        Ok::<_, Infallible>(
                            FIRST_QPC + (clock.get() - first).as_nanos() as i64 / 100,
                        )
                    },
                    || clock.get(),
                    |duration| clock.set(clock.get() + duration),
                )
                .unwrap()
                .unwrap();
            assert!(timing.recovered_short_lead());
            // Model a first permit for texture preparation, then lose the
            // cutoff or authority before the separate CopyResource permit.
            drop(timing.admit_copy(&window, || clock.get()).unwrap());
            let now = if reason == Revoked {
                live.revoke();
                clock.get()
            } else {
                cutoff.min(window.stop).min(window.stall)
            };
            let copies = Cell::new(0);
            assert_eq!(gpu_attempt(Ok(timing), &window, now, &copies), Err(reason));
            assert_eq!(copies.get(), 0);
        }
    }

    #[test]
    fn item_closed_during_copy_cannot_reopen_capture_or_input() {
        let live = Admission::new();
        assert!(live.activate());
        let close = live.close_signal();
        let permit = live.admit().unwrap();
        close();
        drop(permit);
        live.revoke();
        assert!(live.item_closed());
        assert!(!live.is_live());
        assert!(live.admit().is_none());
        assert!(!live.activate());
    }

    #[test]
    fn live_admission_revocation_is_sticky_and_never_waits_for_a_permit() {
        let early = Admission::new();
        assert!(early.admit().is_none());
        early.revoke();
        assert!(!early.activate());
        assert!(early.admit().is_none());

        let live = Admission::new();
        assert!(live.activate());
        assert!(!live.activate());
        drop(live.admit().unwrap());
        std::thread::scope(|scope| {
            let admitted = live.admit().unwrap();
            assert!(live.admit().is_none());
            scope.spawn(|| live.revoke()).join().unwrap();
            assert!(!live.is_live());
            assert!(live.admit().is_none());
            drop(admitted);
        });
        assert!(live.admit().is_none());
        assert!(!live.activate());
    }

    #[test]
    fn live_media_waits_for_handoff_and_rejects_revoked_authority() {
        let live = Admission::new();
        let setups = std::cell::Cell::new(0);
        let setup = |lane, permit: Permit<'_>| {
            assert!(live.admit().is_none(), "startup must reserve authority");
            setups.set(setups.get() + 1);
            drop(permit);
            Ok(lane)
        };
        assert_eq!(
            live.start_media_after_handoff(|| Err("admission failed".into()), setup),
            Err("admission failed".into())
        );
        assert_eq!(setups.get(), 0);
        let revoked = Admission::new();
        assert!(revoked.activate());
        revoked.revoke();
        assert_eq!(
            revoked.start_media_after_handoff(|| Ok(7), setup),
            Err("authenticated control authority ended before native media setup".into())
        );
        assert_eq!(setups.get(), 0);
        assert_eq!(
            live.start_media_after_handoff(
                || {
                    assert!(live.activate(), "control opens before handoff");
                    Ok(7)
                },
                setup,
            ),
            Ok(7)
        );
        assert_eq!(setups.get(), 1);
        assert!(live.admit().is_some(), "startup released its permit");
    }

    #[test]
    fn switch_between_dequeue_and_gpu_reservation_defers_capture() {
        let live = Admission::new();
        assert!(live.activate());
        let now = Instant::now();
        let stop = now + Duration::from_secs(2);
        let window = CaptureWindow {
            live: &live,
            before_epoch: now,
            stop,
            stall: stop,
        };
        let copy = CopyTiming {
            capture_us: 1,
            frame_end: stop,
            recheck: None,
        };
        assert!(matches!(
            copy.admit_copy(&window, || {
                live.pause_desktop();
                now
            }),
            Err(CaptureRejection::DesktopPaused)
        ));
        assert!(live.is_live());
        assert_eq!(window.check(stop, None), Err(CaptureRejection::Stopped));
    }

    #[test]
    fn post_switch_capture_rejects_cached_compositor_pixels() {
        let epoch = SourceEpoch::new(QPC_HZ, QPC_HZ).unwrap();
        let back = QPC_HZ * 10;
        let floor = epoch.resume_watermark(back, Some(back - 700_000)).unwrap();
        assert!(floor >= back);
        let map = |relative| {
            epoch.map(
                relative,
                back + 200_000,
                Duration::from_secs(9),
                Some(floor),
            )
        };
        assert!(map(back - 1).is_err());
        assert!(map(floor).is_err());
        assert!(map(back + 150_000).is_ok());
        assert_eq!(epoch.resume_watermark(back, Some(back + 9)), Some(back + 9));
        assert!(epoch.resume_watermark(-1, None).is_none());
    }

    #[test]
    fn live_source_clock_is_conservative_at_cutoff_and_refuses_unmappable_times() {
        use SourceTimeRejection::*;

        let epoch = SourceEpoch::new(10_000_000, 10_000_000).unwrap();
        let before = |us| Duration::from_micros(us);
        // 2,000.5 us from the upper epoch. Allow quantization at both ends
        // and round down; reserve one tick for the typed writer's +1 us.
        let sample = epoch
            .map(10_020_005, 30_000_000, before(2_001), None)
            .unwrap();
        assert_eq!(sample.capture_us, 1_999);
        assert_eq!(
            epoch.map(10_020_006, 30_000_000, before(2_001), Some(10_020_005)),
            Err(InvalidOrNonIncreasing)
        );
        assert_eq!(
            epoch
                .map(10_020_012, 30_000_000, before(2_001), Some(10_020_005))
                .unwrap()
                .capture_us,
            2_000
        );
        let cutoff = sample.deadline_us;
        assert_eq!(cutoff, 2_000 + FRAME_AGE_LIMIT_US);
        assert!(
            epoch
                .map(10_020_005, 30_000_000, before(cutoff - 1), None)
                .is_ok()
        );
        assert_eq!(
            epoch.map(10_020_005, 30_000_000, before(cutoff), None),
            Err(ExpiredAge)
        );
        for (frame, qpc, prior, reason) in [
            (
                10_020_005,
                30_000_000,
                Some(10_020_005),
                InvalidOrNonIncreasing,
            ),
            (
                10_020_005,
                30_000_000,
                Some(10_020_006),
                InvalidOrNonIncreasing,
            ),
            (
                10_020_005,
                10_020_005,
                None,
                FutureVsQpc {
                    delta_100ns: Some(0),
                    frequency_hz: 10_000_000,
                },
            ),
            (
                10_020_005,
                10_020_006,
                None,
                FutureVsQpc {
                    delta_100ns: Some(-1),
                    frequency_hz: 10_000_000,
                },
            ),
            (10_000_001, 30_000_000, None, BeforeWriterEpoch),
            (10_000_002, 30_000_000, None, BeforeWriterEpoch),
            (-1, 30_000_000, None, InvalidOrNonIncreasing),
            (i64::MAX, 30_000_000, None, InvalidOrNonIncreasing),
            (10_020_005, i64::MIN, None, InvalidOrNonIncreasing),
        ] {
            assert_eq!(
                epoch.map(frame, qpc, before(2_001), prior),
                Err(reason),
                "{frame}, {qpc}, {prior:?}"
            );
        }
        let before_epoch = Instant::now();
        assert_eq!(
            sample.copy_deadline(before_epoch, || before_epoch + before(cutoff - 1)),
            Ok(before_epoch + before(cutoff))
        );
        assert_eq!(
            sample.copy_deadline(before_epoch, || before_epoch + before(cutoff)),
            Err(ExpiredAfterMapping)
        );
        assert!(SourceEpoch::new(10_000_000, 0).is_none());
        assert!(SourceEpoch::new(i64::MAX, 1).is_none());
        assert!(SourceEpoch::new(-1, 10_000_000).is_none());
        // Noninteger QPC conversion may not round the epoch down or the
        // proven dequeue time up. Same sample maps identically as it ages.
        let fractional = SourceEpoch::new(3, 3_000_000).unwrap();
        let sample = fractional.map(102, 4_000, before(12), None).unwrap();
        assert_eq!(sample.capture_us, 7);
        assert_eq!(
            sample,
            fractional.map(102, 4_001, before(13), None).unwrap()
        );
    }
}
