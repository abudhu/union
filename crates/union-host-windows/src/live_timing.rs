//! Host monotonic measurements only. Publication ends at the local QUIC write,
//! not at remote receipt, presentation, or a physical display update.
use serde::{Deserialize, Serialize};
#[cfg(any(windows, test))]
use std::time::{Duration, Instant};
#[cfg(any(test, windows))]
use union_core::{cadence::DelayBands, video::FRAME_AGE_LIMIT_US};

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Samples {
    count: u64,
    total_us: u64,
    max_us: u64,
    over_33ms: u64,
}

#[cfg(any(windows, test))]
impl Samples {
    fn record(&mut self, elapsed: Duration) {
        // All intervals are bounded by the supervised worker lifetime.
        let us = elapsed.as_micros() as u64;
        self.count += 1;
        self.total_us += us;
        self.max_us = self.max_us.max(us);
        self.over_33ms += u64::from(us > 33_000);
    }
}

/// Successful frame timings omit abandoned inputs. Keep a separate record
/// per typed age refusal (at most two retirements, two replacements and a
/// terminal failure). Waiting includes scheduling and speculative capture.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct SubmittedExpiry {
    pub generation: u64,
    pub sequence: u64,
    pub process_input_us: u64,
    pub after_input_us: u64,
    pub prefetch_copied: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct LiveTiming {
    pub capture_gap: Samples,
    /// Dequeue gaps without an intervening quiet refresh.
    #[serde(default)]
    pub capture_gap_without_refresh: Samples,
    /// From starting the latest successful quiet replacement through the
    /// next verified copy, including WGC setup. Not a publication time.
    #[serde(default)]
    pub quiet_refresh_to_copy: Samples,
    pub source_to_dequeue: Samples,
    pub dequeue_to_copy: Samples,
    pub prepare_input: Samples,
    pub encode: Samples,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) submitted_expiries: Vec<SubmittedExpiry>,
    pub publish: Samples,
    #[serde(default)]
    pub publish_cadence: union_core::cadence::Cadence,
    pub source_to_publish: Samples,
    #[serde(default)]
    pub source_to_publish_p95_upper_ms: Option<u64>,
    #[serde(default)]
    pub encode_p95_upper_ms: Option<u64>,
    #[serde(default)]
    pub publish_p95_upper_ms: Option<u64>,
    #[cfg(any(test, windows))]
    #[serde(skip)]
    source_delays: DelayBands,
    #[cfg(any(test, windows))]
    #[serde(skip)]
    encode_delays: DelayBands,
    #[cfg(any(test, windows))]
    #[serde(skip)]
    publish_delays: DelayBands,
    pub quiet_refreshes: u64,
    /// Subset requested while waiting for a successor's first real picture.
    #[serde(default)]
    pub recovery_refreshes: u64,
    pub idle_health_checks: u64,
    pub last_capture_age_us: Option<u64>,
}

#[cfg(any(test, windows))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum QuietAction {
    Wait,
    Refresh,
}

/// Deadlines apply only on an empty poll. A rejected response earns one
/// immediate retry per real copy; silence alone never shortens the backoff.
#[cfg(any(test, windows))]
#[derive(Clone, Copy)]
enum QuietRefresh {
    Initial(Instant),
    AwaitingResponse(Instant),
    Retry,
    Backoff(Instant),
}

#[cfg(any(test, windows))]
pub(crate) struct CapturePlan {
    pub stall: Instant,
    pub established_control: bool,
    bootstrap: bool,
}

#[cfg(any(test, windows))]
impl CapturePlan {
    /// A replacement encoder must start with an IDR. Spend at most the
    /// capture third of its original lifetime acquiring and preparing it.
    /// Once reserved the normal age limit applies; no new clock or retry.
    pub(crate) fn prepare_until(&self, frame_end: Instant) -> Instant {
        if self.bootstrap {
            frame_end - Duration::from_micros(FRAME_AGE_LIMIT_US) + CapturePace::REFRESH
        } else {
            frame_end
        }
    }

    pub(crate) fn skip_queued(&self, frame_end: Instant, now: impl FnOnce() -> Instant) -> bool {
        self.bootstrap && now() >= self.prepare_until(frame_end)
    }
}

/// An empty WGC pool is not a failure signal. Only a real copy made under
/// the original time/authority checks resets the progress watermark.
#[cfg(any(test, windows))]
pub(crate) struct CapturePace {
    last_dequeue: Instant,
    refresh: Option<QuietRefresh>,
    quiet_started: Option<Instant>,
    desktop_interrupted: bool,
    rejected: Option<(Instant, Instant)>,
}

#[cfg(any(test, windows))]
impl CapturePace {
    const STALL: Duration = Duration::from_secs(1);
    // Leave two thirds of the picture budget for WGC replacement, capture,
    // encode and publication. This does not shorten the bad-stream window.
    const REFRESH: Duration = Duration::from_micros(FRAME_AGE_LIMIT_US / 3);
    const REJECTION_IDLE: Duration = Duration::from_micros(FRAME_AGE_LIMIT_US / 2);

    pub(crate) fn new(start: Instant) -> Self {
        Self {
            last_dequeue: start,
            refresh: None,
            quiet_started: None,
            desktop_interrupted: false,
            rejected: None,
        }
    }

    pub(crate) fn plan(
        &self,
        access: crate::cli::Access,
        published: bool,
        recovering: bool,
        stop: Instant,
    ) -> CapturePlan {
        // The same WGC item survives a lane restart. Its empty pool still
        // needs solicitation even if the interrupted frame was the last
        // desktop change. Only the new encoder loses its established state.
        let established_control = access == crate::cli::Access::Control && published;
        CapturePlan {
            stall: self.stall_deadline(established_control, stop),
            established_control,
            bootstrap: established_control && recovering,
        }
    }

    pub(crate) fn stall_deadline(&self, established_control: bool, stop: Instant) -> Instant {
        if established_control {
            stop
        } else {
            self.last_dequeue + Self::STALL
        }
    }

    pub(crate) fn desktop_returned(&mut self) {
        // No leases were observable while the pool was closed. Keep the
        // real last frame time (including bootstrap and trial cutoffs).
        self.quiet_started = None;
        self.desktop_interrupted = true;
        self.rejected = None;
    }

    /// A bad replacement after minutes of silence gets a new observation
    /// window. Repeated unusable leases at capture cadence must still fail.
    pub(crate) fn invalid_stream(&mut self, now: Instant) -> bool {
        let first = self.rejected.map_or(now, |(first, _)| first);
        self.rejected = Some((first, now));
        if now >= first + Self::STALL {
            return true;
        }
        if matches!(self.refresh, Some(QuietRefresh::AwaitingResponse(_))) {
            self.refresh = Some(QuietRefresh::Retry);
        }
        false
    }

    pub(crate) fn empty(&mut self, now: Instant, stop: Instant) -> QuietAction {
        // A slow stream of invalid leases is not idleness. Require actual
        // empty-pool evidence before starting a new rejection window.
        if self
            .rejected
            .is_some_and(|(_, last)| now >= last + Self::REJECTION_IDLE)
        {
            self.rejected = None;
        }
        if now >= stop {
            return QuietAction::Wait;
        }
        self.refresh = Some(match self.refresh {
            Some(QuietRefresh::Initial(due) | QuietRefresh::AwaitingResponse(due))
                if now >= due =>
            {
                QuietRefresh::AwaitingResponse(now + Self::STALL)
            }
            Some(QuietRefresh::Retry) => QuietRefresh::Backoff(now + Self::STALL),
            Some(QuietRefresh::Backoff(due)) if now >= due => {
                QuietRefresh::Backoff(now + Self::STALL)
            }
            _ => return QuietAction::Wait,
        });
        QuietAction::Refresh
    }

    pub(crate) fn has_refresh_window(now: Instant, stop: Instant) -> bool {
        now + Self::REFRESH < stop
    }

    pub(crate) fn refreshed(
        &mut self,
        started: Instant,
        recovering: bool,
        timing: &mut LiveTiming,
    ) {
        // A retry replaces the pool; only the latest one can supply a copy.
        self.quiet_started = Some(started);
        timing.quiet_refreshes += 1;
        timing.recovery_refreshes += u64::from(recovering);
    }

    pub(crate) fn copied(
        &mut self,
        source: Instant,
        acquired: Instant,
        copied: Instant,
        timing: &mut LiveTiming,
    ) {
        if self.refresh.is_some() {
            let gap = acquired.duration_since(self.last_dequeue);
            timing.capture_gap.record(gap);
            if let Some(started) = self.quiet_started.take() {
                timing
                    .quiet_refresh_to_copy
                    .record(copied.duration_since(started));
            } else if !self.desktop_interrupted {
                timing.capture_gap_without_refresh.record(gap);
            }
        }
        self.desktop_interrupted = false;
        timing.copied(source, acquired, copied);
        self.last_dequeue = acquired;
        // Queueing has already spent part of the picture's age budget.
        self.refresh = Some(QuietRefresh::Initial(source + Self::REFRESH));
        self.rejected = None;
    }

    pub(crate) fn age(&self, now: Instant) -> Option<Duration> {
        self.refresh.map(|_| now.duration_since(self.last_dequeue))
    }
}

#[cfg(any(test, windows))]
impl LiveTiming {
    fn copied(&mut self, source: Instant, acquired: Instant, copied: Instant) {
        // The compositor stamp can lead the initial dequeue clock by a few
        // milliseconds. A successful QPC recheck is not a zero-delay sample.
        if let Some(age) = acquired.checked_duration_since(source) {
            self.source_to_dequeue.record(age);
        }
        self.dequeue_to_copy.record(copied.duration_since(acquired));
    }

    pub(crate) fn published(
        &mut self,
        source: Instant,
        copied: Instant,
        prepared: Instant,
        encoded: Instant,
        published: Instant,
    ) {
        self.prepare_input.record(prepared.duration_since(copied));
        let encode = encoded.duration_since(prepared);
        let publish = published.duration_since(encoded);
        let total = published.duration_since(source);
        self.encode.record(encode);
        self.publish.record(publish);
        self.publish_cadence.record(published);
        self.source_to_publish.record(total);
        self.source_delays.record(total);
        self.encode_delays.record(encode);
        self.publish_delays.record(publish);
    }

    pub(crate) fn finish(&mut self) {
        self.source_to_publish_p95_upper_ms = self.source_delays.p95_upper_ms();
        self.encode_p95_upper_ms = self.encode_delays.p95_upper_ms();
        self.publish_p95_upper_ms = self.publish_delays.p95_upper_ms();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_control_waits_minutes_then_resumes_on_actual_capture() {
        let start = Instant::now();
        let stop = start + Duration::from_secs(300);
        let mut pace = CapturePace::new(start);
        let mut timing = LiveTiming::default();
        let at = |ms| start + Duration::from_millis(ms);
        assert_eq!(pace.empty(at(500), stop), QuietAction::Wait);
        assert_eq!(pace.age(at(500)), None);
        pace.copied(at(510), at(510), at(510), &mut timing);
        assert_eq!(
            pace.stall_deadline(false, stop),
            at(1510),
            "no indefinite bootstrap or view-only wait"
        );
        assert_eq!(pace.empty(at(593), stop), QuietAction::Wait);
        assert_eq!(pace.empty(at(594), stop), QuietAction::Refresh);
        assert_eq!(pace.empty(at(1593), stop), QuietAction::Wait);
        assert_eq!(pace.empty(at(1594), stop), QuietAction::Refresh);
        assert_eq!(pace.empty(at(2593), stop), QuietAction::Wait);
        assert_eq!(pace.empty(at(180_000), stop), QuietAction::Refresh);
        assert_eq!(pace.age(at(180_000)), Some(Duration::from_millis(179_490)));
        assert_eq!(pace.stall_deadline(true, stop), stop);
        assert_eq!(timing.capture_gap.count, 0, "no synthetic heartbeat frames");
        pace.refreshed(at(180_000), false, &mut timing);
        pace.copied(at(180_010), at(180_010), at(180_011), &mut timing);
        pace.copied(at(180_050), at(180_050), at(180_051), &mut timing);
        assert_eq!(timing.capture_gap.count, 2);
        assert_eq!(timing.capture_gap.max_us, 179_500_000);
        assert_eq!(timing.capture_gap_without_refresh.count, 1);
        assert_eq!(timing.capture_gap_without_refresh.max_us, 40_000);
        assert_eq!(timing.quiet_refresh_to_copy.count, 1);
        assert_eq!(timing.quiet_refresh_to_copy.max_us, 11_000);
        assert_eq!(pace.empty(at(180_134), stop), QuietAction::Refresh);
        assert_eq!(pace.empty(stop, stop), QuietAction::Wait);
    }

    #[test]
    fn quiet_successor_solicits_a_real_picture_without_inheriting_the_old_stall() {
        use crate::cli::Access;
        use crate::report::live_boundary::Recovery;
        use union_core::session::ViewRate;

        let last = Instant::now();
        let at = |us| last + Duration::from_micros(us);
        let mut pace = CapturePace::new(last);
        let mut timing = LiveTiming::default();
        pace.copied(last, last, last, &mut timing);
        let recovery =
            Recovery::arm(1, 1065, ViewRate::Hz60, || at(236_471), at(263_000_000)).unwrap();
        let stop = recovery.deadline();
        let wait = pace.plan(Access::Control, true, true, stop);
        assert!(wait.established_control);
        assert_eq!(pace.empty(at(300_000), stop), QuietAction::Refresh);
        assert!(at(1_000_693) < wait.stall);
        assert_eq!(pace.empty(at(1_300_000), stop), QuietAction::Refresh);
        assert_eq!(pace.age(at(1_300_000)), Some(Duration::from_millis(1300)));
        assert_eq!(wait.stall, stop);
        assert_eq!(pace.empty(stop, stop), QuietAction::Wait);
        for (access, published) in [(Access::View, true), (Access::Control, false)] {
            let initial = pace.plan(access, published, false, stop);
            assert!(!initial.established_control);
            assert_eq!(initial.stall, at(1_000_000));
        }
        let streaming = pace.plan(Access::Control, true, false, stop);
        assert!(streaming.established_control);
    }

    #[test]
    fn slow_source_uses_picture_age_for_refresh_but_dequeue_for_gaps() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let stop = at(3000);
        let mut pace = CapturePace::new(start);
        let mut timing = LiveTiming::default();
        pace.copied(at(10), at(90), at(92), &mut timing);
        assert_eq!(pace.empty(at(93), stop), QuietAction::Wait);
        assert_eq!(pace.empty(at(94), stop), QuietAction::Refresh);
        assert_eq!(pace.age(at(94)), Some(Duration::from_millis(4)));
        assert_eq!(pace.stall_deadline(false, stop), at(1090));

        pace.refreshed(at(95), false, &mut timing);
        pace.copied(at(150), at(290), at(292), &mut timing);
        assert_eq!(pace.empty(at(292), stop), QuietAction::Refresh);
        assert_eq!(timing.quiet_refresh_to_copy.total_us, 197_000);
        assert_eq!(timing.capture_gap.count, 1);
        assert_eq!(timing.capture_gap.total_us, 200_000);
    }

    #[test]
    fn slow_replacement_leaves_time_to_publish_and_survives_partial_reporting() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut pace = CapturePace::new(start);
        let mut timing = LiveTiming::default();
        pace.copied(start, at(6), at(8), &mut timing);
        assert_eq!(pace.empty(at(84), at(500)), QuietAction::Refresh);
        pace.refreshed(at(85), false, &mut timing);
        pace.copied(at(200), at(210), at(215), &mut timing);
        timing.published(at(200), at(215), at(219), at(235), at(245));

        // The trial can end with a replacement outstanding. Only the first
        // request has a verified copy; neither setup nor silence is progress.
        assert_eq!(pace.empty(at(400), at(500)), QuietAction::Refresh);
        assert!(CapturePace::has_refresh_window(at(400), at(500)));
        assert!(!CapturePace::has_refresh_window(at(417), at(500)));
        pace.refreshed(at(400), false, &mut timing);
        assert_eq!(pace.empty(at(500), at(500)), QuietAction::Wait);
        let json = serde_json::to_value(&timing).unwrap();
        assert_eq!(json["quiet_refreshes"], 2);
        assert_eq!(json["quiet_refresh_to_copy"]["count"], 1);
        assert_eq!(json["quiet_refresh_to_copy"]["max_us"], 130_000);
        assert_eq!(json["capture_gap"]["max_us"], 204_000);
        assert_eq!(json["capture_gap_without_refresh"]["count"], 0);
        assert_eq!(json["source_to_publish"]["max_us"], 45_000);
    }

    #[test]
    fn earlier_refresh_does_not_mask_rejections_spaced_a_tenth_second_apart() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut pace = CapturePace::new(start);
        pace.copied(start, start, start, &mut LiveTiming::default());
        for n in 0..10 {
            assert!(!pace.invalid_stream(at(10 + n * 100)));
            pace.empty(at(109 + n * 100), at(2000));
        }
        assert!(pace.invalid_stream(at(1010)));
    }

    #[test]
    fn rejected_snapshot_retries_once_then_backs_off_without_progress() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let stop = at(3000);
        let mut pace = CapturePace::new(start);
        let mut timing = LiveTiming::default();
        pace.copied(start, start, start, &mut timing);
        assert!(!pace.invalid_stream(at(125)), "before solicitation");
        assert_eq!(pace.empty(at(125), stop), QuietAction::Refresh);
        assert_eq!(pace.empty(at(127), stop), QuietAction::Wait);
        assert!(!pace.invalid_stream(at(146)));
        assert_eq!(pace.empty(at(148), stop), QuietAction::Refresh);
        assert!(!pace.invalid_stream(at(170)));
        assert_eq!(pace.empty(at(172), stop), QuietAction::Wait);
        assert_eq!(pace.empty(at(1147), stop), QuietAction::Wait);
        assert_eq!(pace.empty(at(1148), stop), QuietAction::Refresh);
        assert!(!pace.invalid_stream(at(1170)));
        assert_eq!(pace.empty(at(1172), stop), QuietAction::Wait);
        assert_eq!(pace.age(at(1172)), Some(Duration::from_millis(1172)));
        assert_eq!(timing.capture_gap.count, 0);
    }

    #[test]
    fn desktop_pause_does_not_count_as_continuously_bad_timestamps() {
        let start = Instant::now();
        let mut pace = CapturePace::new(start);
        let mut timing = LiveTiming::default();
        pace.copied(start, start, start, &mut timing);
        pace.refreshed(start + Duration::from_millis(90), false, &mut timing);
        assert!(!pace.invalid_stream(start + Duration::from_millis(100)));
        let back = start + Duration::from_secs(12);
        pace.desktop_returned();
        assert!(!pace.invalid_stream(back));
        assert_eq!(pace.age(back), Some(Duration::from_secs(12)));
        assert!(pace.invalid_stream(back + Duration::from_secs(1)));
        let next = back + Duration::from_secs(2);
        pace.copied(next, next, next, &mut timing);
        assert_eq!(timing.quiet_refresh_to_copy.count, 0);
        assert_eq!(timing.capture_gap.count, 1);
        assert_eq!(timing.capture_gap_without_refresh.count, 0);
        let ordinary = next + Duration::from_millis(17);
        pace.copied(ordinary, ordinary, ordinary, &mut timing);
        assert_eq!(timing.capture_gap_without_refresh.max_us, 17_000);
    }

    #[test]
    fn resumed_motion_cancels_pending_retry_and_rearms_next_quiet_interval() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let stop = at(1000);
        let mut pace = CapturePace::new(start);
        let mut timing = LiveTiming::default();
        pace.copied(start, start, start, &mut timing);
        assert_eq!(pace.empty(at(125), stop), QuietAction::Refresh);
        assert!(!pace.invalid_stream(at(150)));
        pace.copied(at(151), at(154), at(156), &mut timing);
        assert_eq!(pace.empty(at(190), stop), QuietAction::Wait);
        assert_eq!(pace.empty(at(276), stop), QuietAction::Refresh);
        pace.refreshed(at(276), false, &mut timing);
        assert!(!pace.invalid_stream(at(297)));
        assert_eq!(pace.empty(at(299), stop), QuietAction::Refresh);
        pace.refreshed(at(299), false, &mut timing);
        pace.copied(at(310), at(313), at(315), &mut timing);
        assert_eq!(timing.quiet_refresh_to_copy.count, 1);
        assert_eq!(timing.quiet_refresh_to_copy.total_us, 16_000);
        assert_eq!(pace.empty(at(435), stop), QuietAction::Refresh);
        assert!(!pace.invalid_stream(at(999)));
        assert_eq!(pace.empty(stop, stop), QuietAction::Wait);
    }

    #[test]
    fn sustained_bad_frames_fail_but_isolated_post_idle_rejection_does_not() {
        let start = Instant::now();
        let mut pace = CapturePace::new(start);
        let mut timing = LiveTiming::default();
        pace.copied(start, start, start, &mut timing);
        assert!(!pace.invalid_stream(start + Duration::from_secs(1)));
        let resumed = start + Duration::from_secs(180);
        assert_eq!(
            pace.empty(resumed - Duration::from_secs(1), resumed),
            QuietAction::Refresh
        );
        for n in 0..25 {
            let now = resumed + Duration::from_millis(n * 40);
            assert!(!pace.invalid_stream(now));
            let expected = if n == 0 {
                QuietAction::Refresh
            } else {
                QuietAction::Wait
            };
            assert_eq!(pace.empty(now, resumed + Duration::from_secs(2)), expected);
        }
        assert!(pace.invalid_stream(resumed + Duration::from_secs(1)));
        let copied = resumed + Duration::from_millis(1020);
        pace.copied(copied, copied, copied, &mut timing);
        assert!(!pace.invalid_stream(resumed + Duration::from_millis(1040)));
        assert!(
            pace.invalid_stream(resumed + Duration::from_millis(2040)),
            "slow invalid leases without empty polls are still an error"
        );
    }

    #[test]
    fn publish_cadence_closes_on_local_write_not_source_or_copy() {
        let start = Instant::now();
        let mut timing = LiveTiming::default();
        for i in 0..=55 {
            let source = start + Duration::from_millis(i * 18);
            timing.copied(source, source, source);
            let write = if i == 55 {
                start + Duration::from_secs(1)
            } else {
                source
            };
            timing.published(source, source, source, source, write);
        }
        let json = serde_json::to_value(&timing).unwrap();
        assert_eq!(
            json["publish_cadence"],
            serde_json::json!({
                "completed_seconds": 1,
                "peak_frames_in_one_second": 55,
                "longest_run_ge_55_fps_seconds": 1
            })
        );
    }

    #[test]
    fn published_timing_separates_source_age_copy_and_local_write() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut timing = LiveTiming::default();
        timing.copied(start, at(6), at(9));
        timing.published(start, at(9), at(17), at(33), at(35));
        timing.copied(at(41), at(42), at(44)); // dropped before publication
        timing.copied(at(68), at(67), at(70)); // rechecked positive lead
        assert_eq!(timing.source_to_dequeue.count, 2);
        assert_eq!(timing.source_to_dequeue.total_us, 7000);
        assert_eq!(timing.dequeue_to_copy.max_us, 3000);
        assert_eq!(timing.prepare_input.total_us, 8000);
        assert_eq!(timing.encode.total_us, 16000);
        assert_eq!(timing.publish.total_us, 2000);
        assert_eq!(timing.source_to_publish.count, 1);
        assert_eq!(timing.source_to_publish.over_33ms, 1);
        assert_eq!(timing.source_to_publish.total_us, 35_000);
        timing.finish();
        let json = serde_json::to_vec(&timing).unwrap();
        let received: LiveTiming = serde_json::from_slice(&json).unwrap();
        assert_eq!(received.source_to_publish_p95_upper_ms, Some(40));
        assert_eq!(received.encode_p95_upper_ms, Some(16));
        assert_eq!(received.publish_p95_upper_ms, Some(2));
    }
}
