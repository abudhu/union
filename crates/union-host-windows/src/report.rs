use crate::cli::{Args, Invocation, Mode};
use crate::fixture;
use serde::{Deserialize, Serialize};
use union_core::video::VideoCodec;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    NotRun,
    Succeeded,
    Failed,
    Unsupported,
    NotImplemented,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Stage {
    pub status: Status,
    pub detail: String,
}

#[allow(dead_code)] // Windows-only constructors are still checked by portable tests.
impl Stage {
    pub fn not_run(detail: impl Into<String>) -> Self {
        Self {
            status: Status::NotRun,
            detail: detail.into(),
        }
    }
    pub fn succeeded(detail: impl Into<String>) -> Self {
        Self {
            status: Status::Succeeded,
            detail: detail.into(),
        }
    }
    pub fn failed(detail: impl Into<String>) -> Self {
        Self {
            status: Status::Failed,
            detail: detail.into(),
        }
    }
    pub fn unsupported(detail: impl Into<String>) -> Self {
        Self {
            status: Status::Unsupported,
            detail: detail.into(),
        }
    }
    pub fn not_implemented(detail: impl Into<String>) -> Self {
        Self {
            status: Status::NotImplemented,
            detail: detail.into(),
        }
    }
    fn ok(&self) -> bool {
        self.status == Status::Succeeded
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MftInfo {
    pub clsid: Option<String>,
    pub friendly_name: Option<String>,
    pub hardware_url: Option<String>,
    pub async_transform: Option<bool>,
    pub attribute_errors: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub index: usize,
    pub primary: bool,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FixtureOutput {
    #[serde(flatten)]
    pub stage: Stage,
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
}

pub const STREAM_FRAMES: u64 = 3;
pub const STREAM_GENERATIONS: u64 = 2;
pub const STREAM_SOURCE: &str = "synthetic_nv12_stream";

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct StreamProbe {
    pub width: u16,
    pub height: u16,
    pub generated_frames: u64,
    pub bootstraps: u64,
    pub retired_generations: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LoopbackProbe {
    pub received_aus: u64,
    pub received_avcc_bytes: u64,
}

pub const LIVE_SOURCE: &str = "live_selected_monitor";
pub const GPU_CONVERSION: &str = "D3D11_VIDEO_PROCESSOR_BGRA8_TO_NV12_BT709_LIMITED_DXGI_INPUT";

#[cfg(any(test, windows))]
#[path = "live_prefetch.rs"]
pub(crate) mod live_prefetch;
#[path = "live_timing.rs"]
pub(crate) mod live_timing;

#[cfg(any(test, windows))]
#[path = "live_boundary.rs"]
pub(crate) mod live_boundary;

#[cfg(any(test, windows))]
#[path = "capture_queue.rs"]
pub(crate) mod capture_queue;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct SourceTimeRejections {
    pub invalid_or_non_increasing: u64,
    /// The frame cannot be proved no later than the dequeue QPC sample.
    pub future_vs_qpc: u64,
    /// Minimum representable `relative - floor(dequeued_qpc * 10_000_000 / frequency)`
    /// among released `future_vs_qpc` rejections, in signed 100 ns units.
    #[serde(default)]
    pub future_vs_qpc_delta_min_100ns: Option<i64>,
    /// Maximum of the same deltas.
    #[serde(default)]
    pub future_vs_qpc_delta_max_100ns: Option<i64>,
    /// QPC frequency of the source epoch, recorded with a released rejection.
    #[serde(default)]
    pub future_vs_qpc_frequency_hz: Option<i64>,
    /// The conservative capture stamp would precede the writer epoch.
    pub before_writer_epoch: u64,
    pub expired_age: u64,
    pub expired_after_mapping: u64,
    /// Valid source timestamp but too little lifetime for a replacement IDR.
    #[serde(default)]
    pub insufficient_bootstrap_time: u64,
}

/// Metadata only, for any AU canceled while a fragment was
/// pending. Whole local fragments exclude any partial final write and
/// establish neither bytes on the wire nor peer consumption.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct PendingAu {
    pub generation: u64,
    pub sequence: u64,
    pub keyframe: bool,
    pub avcc_bytes: usize,
    pub completed_fragments: usize,
    pub pending_polls: u64,
}

/// A single failed publish. All times are signed nanoseconds remaining to
/// that frame's original deadline: zero is expired, negative is late, and
/// null means unsampled or unrepresentable. No absolute times are retained.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct PublishFailure {
    pub stage: PublishFailureStage,
    /// Present only on a lane's sequence-zero typed frame-age rejection.
    /// Does not describe payload progress or why the frame aged out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_edge: Option<union_host_windows::writer::FirstAuPublishAgeEdge>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_au: Option<PendingAu>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_config_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_dequeue_slack_ns: Option<i64>,
    /// Existing age check after a successful copy and lease Close.
    pub after_copy_slack_ns: Option<i64>,
    /// After conversion into the prepared MF sample, before reference reservation.
    pub after_conversion_slack_ns: Option<i64>,
    /// Existing wrapper age check inside the writer runtime, not before entering it.
    pub publish_entry_slack_ns: Option<i64>,
    pub ready_late_slack_ns: Option<i64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublishFailureStage {
    ExpiredAtEntry,
    TimerBeforeFirstPoll,
    /// The high-level publish returned Pending. This does not identify a
    /// particular QUIC write, byte progress, or why the timer won.
    TimerAfterPending,
    /// The established writer's own age check won the deadline race.
    WriterFrameAge,
    WriterFrameAgeAfterPending,
    /// The observed inner error is preserved in `live_view.transfer.detail`.
    WorkError,
    ReadyLate,
}

#[derive(Default, Debug, Serialize, Deserialize)]
pub struct PreInputExpiry {
    pub waiting_for_credit: u64,
    pub preparing_sample: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BootstrapTiming {
    /// A compositor timestamp leading dequeue has no nonnegative interval.
    pub source_to_dequeue_us: Option<u64>,
    pub source_to_reservation_us: u64,
    pub source_to_output_us: Option<u64>,
    pub avcc_bytes: Option<usize>,
}

impl PublishFailure {
    /// Only the sequence-zero AU write, never a config, reservation,
    /// completed write, generic transport error or adjacent generation.
    fn expired_bootstrap_write(&self, bytes: usize) -> bool {
        use union_host_windows::writer::FirstAuPublishAgeEdge::AuPollWrite;
        self.pending_config_generation.is_none()
            && match self.stage {
                PublishFailureStage::WorkError => matches!(self.work_edge, Some(AuPollWrite)),
                PublishFailureStage::TimerAfterPending => self.pending_au.is_some_and(|au| {
                    au.generation == union_core::session::INITIAL_GENERATION + 1
                        && au.sequence == 0
                        && au.keyframe
                        && au.pending_polls > 0
                        && au.avcc_bytes == bytes
                }),
                _ => false,
            }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LiveRecovery {
    /// Local commits only. The abandoned lane has no clean EOF or peer count.
    pub old_frames_published: u64,
    pub successor_frames_published: u64,
    /// Latest reservation, never a pre-reservation rejection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bootstrap: Option<BootstrapTiming>,
    /// One expired sequence-zero input, discarded without output or config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discarded_bootstrap: Option<BootstrapTiming>,
    /// Freshness drops before the successor's first encoder reservation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_input_expiry: Option<PreInputExpiry>,
    pub trigger: RecoveryTrigger,
    pub stage: RecoveryStage,
}

impl LiveRecovery {
    fn interrupted_by(&self, failure: &PublishFailure) -> bool {
        self.stage == RecoveryStage::GenerationPublished
            && self.successor_frames_published == 0
            && self.bootstrap.as_ref().is_some_and(|b| {
                b.source_to_output_us.is_some()
                    && b.avcc_bytes
                        .is_some_and(|bytes| failure.expired_bootstrap_write(bytes))
            })
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RecoveryTrigger {
    Publish(PublishFailure),
    Encoder { stage: EncoderRecoveryStage },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncoderRecoveryStage {
    FrameAgeAfterSubmitBeforeHaveOutput,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryStage {
    Triggered,
    Retired,
    GenerationPublished,
    Restarted,
}

/// Aggregate observations for the last ordinary desktop return. No
/// coordinates, input contents or foreground identities leave the host.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct ReturnEffects {
    pub moves: u64,
    pub button_downs: u64,
    pub keyboard_downs: u64,
    pub cursor_near: u64,
    pub cursor_elsewhere: u64,
    pub cursor_unavailable: u64,
}

/// Native insertion counts, not proof of delivery to a particular application.
#[derive(Debug, Serialize, Deserialize)]
pub struct InputReport {
    pub inserted: u64,
    pub cleanup_inserted: u64,
    pub unresolved: usize,
    #[serde(default)]
    pub picture_expirations: u64,
    #[serde(default)]
    pub desktop_pauses: u64,
    #[serde(default)]
    pub desktop_returns: u64,
    #[serde(default)]
    pub inserted_after_return: u64,
    /// Control-Escape requests for Start, not proof that it opened.
    #[serde(default)]
    pub start_requests: u64,
    /// Key or button ups sent again after Windows dropped the first.
    #[serde(default)]
    pub repeated_releases: u64,
    /// Ups never confirmed, usually because an elevated window had focus.
    /// Windows can still hold these inputs down.
    #[serde(default)]
    pub unconfirmed_releases: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_effects: Option<ReturnEffects>,
    /// Present once Windows switched to its secure desktop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consent: Option<ConsentReport>,
    /// Present only when control of administrator windows was turned on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elevated: Option<ElevatedReport>,
}

impl InputReport {
    fn releases_clear(&self) -> bool {
        self.unresolved == 0 && self.unconfirmed_releases == 0
    }
}

/// The optional elevated input helper. Its insertions are also in the totals.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElevatedReport {
    pub connections: u64,
    pub inserted: u64,
    /// The latest reason that it was missing or left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The optional consent helper. Never a window title, program or answer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsentReport {
    pub prompts_shown: u64,
    pub inserted: u64,
    /// The latest reason that a prompt could not be shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ClipboardReport {
    pub paired: bool,
    pub failed: bool,
    pub sent: u64,
    pub received: u64,
    pub rejected: u64,
}

impl From<union_net::text::TextStats> for ClipboardReport {
    fn from(stats: union_net::text::TextStats) -> Self {
        Self {
            paired: stats.paired,
            failed: stats.failed,
            sent: stats.sent,
            received: stats.received,
            rejected: stats.rejected,
        }
    }
}

/// Which native operation observed cancellation. Neither outcome proves an
/// orderly disconnect without the joined, authenticated control result.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopCancellation {
    AuthorityRevoked,
    TransportClosed,
}

// Transport timeout and resume are not successful trials or orderly closes.
// A typed reason is required before the controller can consider rearming.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DesktopBoundary {
    IdleTimeout,
    TransportTimeout,
    SystemResumed,
    AddressUnavailable,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct PictureStats {
    count: u64,
    total_bytes: u64,
    max_bytes: usize,
    max_encode_us: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct LivePictures {
    bootstrap: PictureStats,
    recurring_idr: PictureStats,
    inter: PictureStats,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LiveView {
    #[serde(default)]
    pub codec: VideoCodec,
    #[serde(default)]
    pub pictures: LivePictures,
    #[serde(default)]
    pub pipeline_prefetches: u64,
    #[serde(default)]
    pub target_mbps: crate::cli::Bitrate,
    #[serde(default)]
    pub verified_bitrate_bps: Option<u32>,
    #[serde(default)]
    pub until_disconnect: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_cancellation: Option<DesktopCancellation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) desktop_boundary: Option<DesktopBoundary>,
    #[serde(default)]
    pub(crate) awaiting_transport_timeout: bool,
    #[serde(default)]
    pub local_cursor: bool,
    #[serde(default)]
    pub requested_fps: union_core::session::ViewRate,
    #[serde(default)]
    pub verified_encoder_fps: Option<union_core::session::ViewRate>,
    #[serde(default)]
    pub gpu_input_requested: bool,
    #[serde(default)]
    pub timing: live_timing::LiveTiming,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<InputReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clipboard: Option<ClipboardReport>,
    #[serde(default)]
    pub image_clipboard_requested: bool,
    #[serde(default)]
    pub file_clipboard_requested: bool,
    #[serde(default)]
    pub playback_audio_requested: bool,
    pub session: Stage,
    pub transfer: Stage,
    pub video_lane_opened: bool,
    /// CameraRecord was read back as VT_UI4 5 on the exact live Qualcomm MFT.
    #[serde(default)]
    pub encoder_camera_record_verified: bool,
    pub first_frame_published: bool,
    pub capture_deadline_reached: bool,
    pub capture_elapsed_us: Option<u64>,
    /// Aggregate local publications. The wire receipt counts only the final lane.
    pub frames_published: u64,
    pub first_capture_us: Option<u64>,
    pub last_capture_us: Option<u64>,
    pub dropped_unsubmitted: u64,
    /// Successful WGC polls with no frame lease.
    #[serde(default)]
    pub capture_empty_polls: u64,
    /// Successfully released queued leases skipped in favor of another frame.
    #[serde(default)]
    pub superseded_queued_frames: u64,
    /// Unreserved drops outside successor bootstrap (reported per recovery).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_input_expiry: Option<PreInputExpiry>,
    /// Released leases rejected by source-time mapping or pre-copy freshness.
    #[serde(default)]
    pub capture_source_time_rejected: SourceTimeRejections,
    /// Short positive leads that passed the unchanged recheck, copy and Close.
    #[serde(default)]
    pub capture_short_lead_recovered: u64,
    /// Present only on a terminal publish failure, not on other live failures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publish_failure: Option<PublishFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<LiveRecovery>,
    /// Separate 2 -> 3 evidence. Never overwrite the first transition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub second_recovery: Option<LiveRecovery>,
    pub video_fin_acknowledged: bool,
    pub viewer_closed_orderly: bool,
}

impl LiveView {
    /// Validated encoder output, including pictures that later expire during publication.
    #[cfg(any(test, windows))]
    pub(crate) fn record_picture(
        &mut self,
        keyframe: bool,
        bytes: usize,
        encode_us: u64,
        sequence: u64,
    ) {
        let stats = if sequence == 0 {
            &mut self.pictures.bootstrap
        } else if keyframe {
            &mut self.pictures.recurring_idr
        } else {
            &mut self.pictures.inter
        };
        stats.count += 1;
        stats.total_bytes += bytes as u64;
        stats.max_bytes = stats.max_bytes.max(bytes);
        stats.max_encode_us = stats.max_encode_us.max(encode_us);
    }

    #[cfg(any(test, windows))]
    pub(crate) fn terminal_receipt(
        &self,
        session: union_core::wire::SessionId,
        requested_seconds: u64,
    ) -> Option<union_core::wire::ViewFinished> {
        if self.until_disconnect {
            return None;
        }
        Some(union_core::wire::ViewFinished {
            session,
            requested_seconds,
            capture_elapsed_us: self.capture_elapsed_us?,
            frames_published: self.final_frames_published(),
        })
    }

    pub(crate) fn final_frames_published(&self) -> u64 {
        self.second_recovery
            .as_ref()
            .or(self.recovery.as_ref())
            .map_or(self.frames_published, |r| r.successor_frames_published)
    }

    #[cfg(test)]
    fn complete_output_count(&self) -> Option<u64> {
        self.complete_counts().map(|(_, outputs)| outputs)
    }

    // Each restart abandons one accepted input and may discard one more
    // private bootstrap input. Only publish failures have native output.
    fn complete_counts(&self) -> Option<(u64, u64)> {
        use union_core::session::{INITIAL_GENERATION, can_rearm_view};

        if self.publish_failure.is_some() {
            return None;
        }
        let Some(first) = &self.recovery else {
            return self
                .second_recovery
                .is_none()
                .then_some((self.frames_published, self.frames_published));
        };
        let interrupted = self.second_recovery.as_ref().is_some_and(|second| {
            matches!(second.trigger, RecoveryTrigger::Publish(failure) if first.interrupted_by(&failure))
        });
        if (!interrupted && first.stage != RecoveryStage::Restarted)
            || first.old_frames_published == 0
        {
            return None;
        }
        let mut total = first
            .old_frames_published
            .checked_add(first.successor_frames_published)?;
        let mut inputs = self.frames_published.checked_add(1)?;
        let mut outputs = match first.trigger {
            RecoveryTrigger::Publish(failure)
                if matches!(
                    failure.stage,
                    PublishFailureStage::ExpiredAtEntry
                        | PublishFailureStage::TimerAfterPending
                        | PublishFailureStage::WriterFrameAge
                        | PublishFailureStage::WriterFrameAgeAfterPending
                ) =>
            {
                inputs
            }
            RecoveryTrigger::Encoder { .. } => self.frames_published,
            _ => return None,
        };
        if let Some(second) = &self.second_recovery {
            if second.stage != RecoveryStage::Restarted
                || second.old_frames_published != first.successor_frames_published
                || (!interrupted
                    && !can_rearm_view(
                        INITIAL_GENERATION + 1,
                        second.old_frames_published,
                        self.requested_fps,
                    ))
            {
                return None;
            }
            total = total.checked_add(second.successor_frames_published)?;
            inputs = inputs.checked_add(1)?;
            match second.trigger {
                RecoveryTrigger::Publish(_) if interrupted => outputs = outputs.checked_add(1)?,
                RecoveryTrigger::Encoder { .. } => {}
                RecoveryTrigger::Publish(PublishFailure {
                    stage:
                        PublishFailureStage::TimerAfterPending
                        | PublishFailureStage::WriterFrameAgeAfterPending,
                    ..
                }) => outputs = outputs.checked_add(1)?,
                _ => return None,
            }
        }
        for lane in [Some(first), self.second_recovery.as_ref()]
            .into_iter()
            .flatten()
        {
            if let Some(expired) = &lane.discarded_bootstrap {
                if expired.source_to_output_us.is_some()
                    || expired.avcc_bytes.is_some()
                    || !lane
                        .bootstrap
                        .as_ref()
                        .is_some_and(|b| b.source_to_output_us.is_some() && b.avcc_bytes.is_some())
                {
                    return None;
                }
                inputs = inputs.checked_add(1)?;
            }
        }
        (total == self.frames_published).then_some((inputs, outputs))
    }

    fn new() -> Self {
        Self {
            input: None,
            clipboard: None,
            image_clipboard_requested: false,
            file_clipboard_requested: false,
            playback_audio_requested: false,
            pipeline_prefetches: 0,
            codec: VideoCodec::H264,
            pictures: LivePictures::default(),
            target_mbps: crate::cli::Bitrate::BASELINE,
            verified_bitrate_bps: None,
            until_disconnect: false,
            desktop_cancellation: None,
            desktop_boundary: None,
            awaiting_transport_timeout: false,
            local_cursor: false,
            gpu_input_requested: false,
            requested_fps: union_core::session::ViewRate::Hz30,
            verified_encoder_fps: None,
            timing: live_timing::LiveTiming::default(),
            session: Stage::not_run("no authenticated viewer session"),
            transfer: Stage::not_run("no live video publication"),
            video_lane_opened: false,
            encoder_camera_record_verified: false,
            first_frame_published: false,
            capture_deadline_reached: false,
            capture_elapsed_us: None,
            frames_published: 0,
            first_capture_us: None,
            last_capture_us: None,
            dropped_unsubmitted: 0,
            capture_empty_polls: 0,
            superseded_queued_frames: 0,
            pre_input_expiry: None,
            capture_source_time_rejected: SourceTimeRejections::default(),
            capture_short_lead_recovered: 0,
            publish_failure: None,
            recovery: None,
            second_recovery: None,
            video_fin_acknowledged: false,
            viewer_closed_orderly: false,
        }
    }
}

#[cfg(any(test, windows))]
pub(crate) enum LiveCandidate<T> {
    SourceTimeRejected(live_boundary::SourceTimeRejection),
    /// Both slots already polled; the queue accounted for released rejections.
    QueueExhausted,
    PastCaptureWindow,
    Copied(T),
    RecoveredShortLead(T),
}

#[cfg(any(test, windows))]
pub(crate) enum LivePoll<T> {
    Stopped,
    Pending,
    Copied(T),
}

#[cfg(any(test, windows))]
impl SourceTimeRejections {
    fn record(&mut self, reason: live_boundary::SourceTimeRejection) {
        use live_boundary::SourceTimeRejection::*;
        let count = match reason {
            InvalidOrNonIncreasing => &mut self.invalid_or_non_increasing,
            FutureVsQpc {
                delta_100ns,
                frequency_hz,
            } => {
                self.future_vs_qpc_frequency_hz = Some(frequency_hz);
                if let Some(delta) = delta_100ns {
                    self.future_vs_qpc_delta_min_100ns = Some(
                        self.future_vs_qpc_delta_min_100ns
                            .map_or(delta, |min| min.min(delta)),
                    );
                    self.future_vs_qpc_delta_max_100ns = Some(
                        self.future_vs_qpc_delta_max_100ns
                            .map_or(delta, |max| max.max(delta)),
                    );
                }
                &mut self.future_vs_qpc
            }
            BeforeWriterEpoch => &mut self.before_writer_epoch,
            ExpiredAge => &mut self.expired_age,
            ExpiredAfterMapping => &mut self.expired_after_mapping,
            InsufficientBootstrapTime => &mut self.insufficient_bootstrap_time,
        };
        *count = count.saturating_add(1);
    }
}

#[cfg(any(test, windows))]
impl Report {
    /// Single-lease intake retries once on expiry. Latest-frame intake has
    /// already checked the second slot and must never trigger another poll.
    pub(crate) fn poll_live_frame<T, E>(
        &mut self,
        mut before_stop: impl FnMut() -> bool,
        mut poll: impl FnMut(&mut Self) -> Result<Option<LiveCandidate<T>>, E>,
    ) -> Result<LivePoll<T>, E> {
        let mut retried = false;
        loop {
            if !before_stop() {
                return Ok(LivePoll::Stopped);
            }
            let candidate = poll(self)?;
            let live = self.live_view.as_mut().expect("live mode report");
            return Ok(match candidate {
                None => {
                    live.capture_empty_polls = live.capture_empty_polls.saturating_add(1);
                    LivePoll::Pending
                }
                Some(LiveCandidate::QueueExhausted) => LivePoll::Pending,
                Some(LiveCandidate::SourceTimeRejected(reason)) => {
                    use live_boundary::SourceTimeRejection::*;
                    live.capture_source_time_rejected.record(reason);
                    if !retried && matches!(reason, ExpiredAge | ExpiredAfterMapping) {
                        retried = true;
                        continue;
                    }
                    LivePoll::Pending
                }
                Some(LiveCandidate::PastCaptureWindow) => LivePoll::Stopped,
                Some(LiveCandidate::Copied(sample)) => LivePoll::Copied(sample),
                Some(LiveCandidate::RecoveredShortLead(sample)) => {
                    live.capture_short_lead_recovered =
                        live.capture_short_lead_recovered.saturating_add(1);
                    LivePoll::Copied(sample)
                }
            });
        }
    }
}

#[path = "hevc_inventory.rs"]
pub(crate) mod hevc_inventory;

#[derive(Debug, Serialize, Deserialize)]
pub struct Report {
    pub schema_version: u32,
    pub mode: Mode,
    pub os: String,
    pub process_arch: String,
    pub native_arch: Option<String>,
    pub requested_seconds: u64,
    pub requested_monitor_index: Option<usize>,
    pub selected_monitor_index: Option<usize>,
    pub architecture: Stage,
    pub runtime: Stage,
    pub inventory: Stage,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hardware_nv12_hevc_inventory: Option<hevc_inventory::Inventory>,
    pub capture: Stage,
    pub encoding: Stage,
    pub shutdown: Stage,
    pub hardware_mfts: Vec<MftInfo>,
    pub monitors: Vec<MonitorInfo>,
    pub capture_frames_received: u64,
    pub capture_frames_copied: u64,
    pub capture_frames_released: u64,
    pub copy_gpu_completions: u64,
    pub last_frame_width: Option<u32>,
    pub last_frame_height: Option<u32>,
    pub capture_pixel_format: Option<String>,
    pub encoded_samples: u64,
    pub selected_encoder_clsid: Option<String>,
    pub encoder_async_runtime: Option<bool>,
    pub encode_input_source: Option<String>,
    pub conversion_path: Option<String>,
    pub converted_frames: u64,
    pub encoder_input_samples: u64,
    pub need_input_events: u64,
    pub have_output_events: u64,
    pub encoded_bytes: u64,
    pub validated_h264_samples: u64,
    #[serde(default)]
    pub validated_hevc_samples: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hevc_sample_layout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hevc_parameter_set_bytes: Option<[usize; 3]>,
    pub h264_sample_layout: Option<String>,
    pub h264_nal_types: Vec<u8>,
    pub h264_sps_bytes: Vec<usize>,
    pub h264_pps_bytes: Vec<usize>,
    pub encoder_drained: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synthetic_fixture: Option<FixtureOutput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synthetic_stream: Option<StreamProbe>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typed_loopback: Option<LoopbackProbe>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_view: Option<LiveView>,
    pub elapsed_ms: u64,
    pub stop_reason: Option<String>,
    pub cleanup_errors: Vec<String>,
}

/// A copied frame can proceed only after both close calls succeed. Cleanup
/// evidence never replaces a capture error; the caller owns the native lifetimes.
#[cfg(any(windows, test))]
pub fn after_capture_close<T, E>(
    capture: Result<T, E>,
    errors: &mut Vec<String>,
    close_session: impl FnOnce() -> Result<(), String>,
    close_pool: impl FnOnce() -> Result<(), String>,
) -> Result<Option<T>, E> {
    let session = close_session();
    let pool = close_pool();
    let closed = session.is_ok() && pool.is_ok();
    errors.extend([session, pool].into_iter().filter_map(Result::err));
    capture.map(|texture| closed.then_some(texture))
}

impl Report {
    pub fn new(args: &Args) -> Self {
        let synthetic = args.mode() == Mode::SyntheticFixture;
        let live = args.mode().live();
        let stream = matches!(
            args.mode(),
            Mode::SyntheticStream | Mode::SyntheticVideoLoopback
        );
        let (seconds, monitor_index) = match &args.invocation {
            Invocation::Probe(capture) => (capture.seconds, capture.monitor_index),
            Invocation::InventoryOnly => (10, None),
            Invocation::ServeView(view) => (view.seconds.unwrap_or(0), Some(view.monitor_index)),
            Invocation::SyntheticFixture(_)
            | Invocation::SyntheticStream
            | Invocation::SyntheticVideoLoopback => (0, None),
        };
        Self {
            schema_version: 1,
            mode: args.mode(),
            os: std::env::consts::OS.into(),
            process_arch: std::env::consts::ARCH.into(),
            native_arch: None,
            requested_seconds: seconds,
            requested_monitor_index: monitor_index,
            selected_monitor_index: None,
            architecture: Stage::not_run("native Windows ARM64 check has not run"),
            runtime: Stage::not_run("COM/MF not initialized"),
            inventory: Stage::not_run("no hardware transforms enumerated"),
            hardware_nv12_hevc_inventory: None,
            capture: Stage::not_run(if stream {
                "synthetic stream uses only generated NV12; no capture APIs invoked"
            } else if synthetic {
                "WGC, monitor enumeration and D3D11 capture are not used in synthetic fixture mode"
            } else if live {
                "live monitor capture waits for an authenticated video lane"
            } else {
                "capture requires explicit --probe; inventory does not capture"
            }),
            encoding: Stage::not_run("no hardware transform activated; inventory does not encode"),
            shutdown: Stage::not_run("no native resources acquired"),
            hardware_mfts: Vec::new(),
            monitors: Vec::new(),
            capture_frames_received: 0,
            capture_frames_copied: 0,
            capture_frames_released: 0,
            copy_gpu_completions: 0,
            last_frame_width: None,
            last_frame_height: None,
            capture_pixel_format: None,
            encoded_samples: 0,
            selected_encoder_clsid: None,
            encoder_async_runtime: None,
            encode_input_source: if stream {
                Some(STREAM_SOURCE.into())
            } else if live {
                Some(LIVE_SOURCE.into())
            } else {
                synthetic.then(|| fixture::SOURCE.into())
            },
            conversion_path: None,
            converted_frames: 0,
            encoder_input_samples: 0,
            need_input_events: 0,
            have_output_events: 0,
            encoded_bytes: 0,
            validated_h264_samples: 0,
            validated_hevc_samples: 0,
            hevc_sample_layout: None,
            hevc_parameter_set_bytes: None,
            h264_sample_layout: None,
            h264_nal_types: Vec::new(),
            h264_sps_bytes: Vec::new(),
            h264_pps_bytes: Vec::new(),
            encoder_drained: false,
            synthetic_fixture: synthetic.then(|| FixtureOutput {
                stage: Stage::not_run(
                    "no file published; requires verified single-frame encode and native shutdown",
                ),
                width: fixture::WIDTH,
                height: fixture::HEIGHT,
                bytes: 0,
            }),
            synthetic_stream: None,
            typed_loopback: None,
            live_view: match &args.invocation {
                Invocation::ServeView(view) => Some(LiveView {
                    requested_fps: view.rate,
                    codec: view.codec,
                    target_mbps: view.bitrate,
                    until_disconnect: view.seconds.is_none(),
                    local_cursor: view.local_cursor,
                    clipboard: view.clipboard.enabled().then(ClipboardReport::default),
                    image_clipboard_requested: view.images.enabled(),
                    file_clipboard_requested: view.files.enabled(),
                    playback_audio_requested: view.playback_audio,
                    gpu_input_requested: view.gpu_input,
                    ..LiveView::new()
                }),
                _ => None,
            },
            elapsed_ms: 0,
            stop_reason: None,
            cleanup_errors: Vec::new(),
        }
    }

    #[cfg(any(windows, test))]
    pub fn capture_failed(&mut self, detail: String) {
        self.capture = Stage::failed(detail);
        self.stop_reason
            .get_or_insert_with(|| "capture_error".into());
    }

    #[cfg(any(windows, test))]
    pub fn finish_shutdown(&mut self) {
        self.shutdown = if self.cleanup_errors.is_empty() {
            Stage::succeeded(
                "acquired frame/session/pool resources closed; activated encoder shutdown verified when applicable; MFShutdown and CoUninitialize completed",
            )
        } else if self.mode == Mode::SyntheticVideoLoopback {
            Stage::failed("loopback probe cleanup unverified; see cleanup_errors")
        } else {
            Stage::failed("native cleanup unverified; see cleanup_errors")
        };
    }

    fn clean_runtime(&self) -> bool {
        self.architecture.ok()
            && self.runtime.ok()
            && self.inventory.ok()
            && self.shutdown.ok()
            && self.cleanup_errors.is_empty()
    }

    pub fn synthetic_ready(&self) -> bool {
        self.mode == Mode::SyntheticFixture
            && self.clean_runtime()
            && self.capture.status == Status::NotRun
            && self.monitors.is_empty()
            && self.selected_monitor_index.is_none()
            && self.capture_frames_received == 0
            && self.capture_frames_copied == 0
            && self.capture_frames_released == 0
            && self.copy_gpu_completions == 0
            && self.last_frame_width.is_none()
            && self.last_frame_height.is_none()
            && self.capture_pixel_format.is_none()
            && self.encoding.ok()
            && self.selected_encoder_clsid.as_ref().is_some_and(|id| {
                self.hardware_mfts
                    .iter()
                    .any(|entry| entry.clsid.as_ref() == Some(id))
            })
            && self.encoder_async_runtime == Some(true)
            && self.encode_input_source.as_deref() == Some(fixture::SOURCE)
            && self.converted_frames == 1
            && self.encoder_input_samples == 1
            && self.need_input_events >= 1
            && self.have_output_events == 1
            && self.encoded_samples == 1
            && (1..=fixture::MAX_BYTES as u64).contains(&self.encoded_bytes)
            && self.validated_h264_samples == 1
            && self.h264_sample_layout.as_deref() == Some("annex_b")
            && matches!(self.h264_sps_bytes.as_slice(), [bytes] if (5..=4096).contains(bytes))
            && matches!(self.h264_pps_bytes.as_slice(), [bytes] if (2..=4096).contains(bytes))
            && fixture::canonical_nal_order(&self.h264_nal_types)
            && self.encoder_drained
            && self.synthetic_fixture.as_ref().is_some_and(|output| {
                output.width == fixture::WIDTH && output.height == fixture::HEIGHT
            })
    }

    fn stream_ready(&self, generations: u64) -> bool {
        let frames = STREAM_FRAMES * generations;
        self.capture.status == Status::NotRun
            && self.monitors.is_empty()
            && self.selected_monitor_index.is_none()
            && self.capture_frames_received == 0
            && self.capture_frames_copied == 0
            && self.capture_frames_released == 0
            && self.copy_gpu_completions == 0
            && self.last_frame_width.is_none()
            && self.last_frame_height.is_none()
            && self.capture_pixel_format.is_none()
            && self.synthetic_fixture.is_none()
            && self.encoding.ok()
            && self.encoder_async_runtime == Some(true)
            && self
                .hardware_mfts
                .iter()
                .all(|entry| entry.hardware_url.is_none())
            && self.selected_encoder_clsid.as_ref().is_some_and(|id| {
                self.hardware_mfts
                    .iter()
                    .any(|entry| entry.clsid.as_ref() == Some(id))
            })
            && self.encode_input_source.as_deref() == Some(STREAM_SOURCE)
            && self.converted_frames == 1
            && self.encoder_input_samples == frames
            && self.need_input_events >= frames
            && self.have_output_events == frames
            && self.encoded_samples == frames
            && self.validated_h264_samples == frames
            && (frames..=frames * union_core::video::MAX_AU_BYTES as u64)
                .contains(&self.encoded_bytes)
            && self.h264_sample_layout.as_deref() == Some("avcc")
            && matches!(self.h264_sps_bytes.as_slice(), [bytes] if (4..=union_core::video::MAX_PARAMETER_SET_BYTES).contains(bytes))
            && matches!(self.h264_pps_bytes.as_slice(), [bytes] if (2..=union_core::video::MAX_PARAMETER_SET_BYTES).contains(bytes))
            && self.encoder_drained
            && self.synthetic_stream.as_ref().is_some_and(|stream| {
                u32::from(stream.width) == fixture::WIDTH
                    && u32::from(stream.height) == fixture::HEIGHT
                    && stream.generated_frames == frames
                    && stream.bootstraps == generations
                    && stream.retired_generations == generations
            })
    }

    pub(crate) fn live_encoder_counts_match(
        &self,
        submitted: u64,
        need_input: u64,
        have_output: u64,
    ) -> bool {
        let Some(live) = &self.live_view else {
            return false;
        };
        live.complete_counts().is_some_and(|(inputs, outputs)| {
            submitted == inputs
                && self.converted_frames >= inputs
                && need_input >= inputs
                && have_output == outputs
                && self.encoded_samples == outputs
                && match live.codec {
                    VideoCodec::H264 => {
                        self.validated_h264_samples == outputs && self.validated_hevc_samples == 0
                    }
                    VideoCodec::Hevc => {
                        self.validated_hevc_samples == outputs && self.validated_h264_samples == 0
                    }
                }
        })
    }

    fn live_format_matches(&self, live: &LiveView) -> bool {
        use union_core::video::MAX_PARAMETER_SET_BYTES;
        match live.codec {
            VideoCodec::H264 => {
                self.h264_sample_layout.as_deref() == Some("avcc")
                    && matches!(self.h264_sps_bytes.as_slice(), [bytes] if (4..=MAX_PARAMETER_SET_BYTES).contains(bytes))
                    && matches!(self.h264_pps_bytes.as_slice(), [bytes] if (2..=MAX_PARAMETER_SET_BYTES).contains(bytes))
                    && self.hevc_sample_layout.is_none()
                    && self.hevc_parameter_set_bytes.is_none()
            }
            VideoCodec::Hevc => {
                self.mode == Mode::ServeControl
                    && live.gpu_input_requested
                    && self.conversion_path.as_deref() == Some(GPU_CONVERSION)
                    && live.verified_encoder_fps == Some(live.requested_fps)
                    && live.verified_bitrate_bps == Some(live.target_mbps.bits_per_second())
                    && self.hevc_sample_layout.as_deref() == Some("hvcc")
                    && self.hevc_parameter_set_bytes.is_some_and(|sizes| {
                        sizes
                            .into_iter()
                            .all(|size| (3..=MAX_PARAMETER_SET_BYTES).contains(&size))
                    })
                    && self.h264_sample_layout.is_none()
                    && self.h264_sps_bytes.is_empty()
                    && self.h264_pps_bytes.is_empty()
            }
        }
    }

    fn live_ready(&self) -> bool {
        let Some(live) = &self.live_view else {
            return false;
        };
        let Some((inputs, _)) = live.complete_counts() else {
            return false;
        };
        use union_core::wire::{FULL_VIEW_SECONDS, MAX_CONTROL_SECONDS};
        let maximum = if self.mode == Mode::ServeControl {
            MAX_CONTROL_SECONDS
        } else {
            FULL_VIEW_SECONDS
        };
        let input_ok = match self.mode {
            Mode::ServeControl => live
                .input
                .as_ref()
                .is_some_and(|input| input.unresolved == 0),
            Mode::ServeView => live.input.is_none() && live.superseded_queued_frames == 0,
            _ => false,
        };
        let rate_ok = match live.requested_fps {
            union_core::session::ViewRate::Hz30 => live
                .verified_encoder_fps
                .is_none_or(|rate| rate == live.requested_fps),
            union_core::session::ViewRate::Hz60 => {
                self.mode == Mode::ServeControl
                    && live.gpu_input_requested
                    && live.verified_encoder_fps == Some(live.requested_fps)
            }
        };
        let bitrate_ok = match live.verified_bitrate_bps {
            Some(value) => live.gpu_input_requested && value == live.target_mbps.bits_per_second(),
            None => live.target_mbps == crate::cli::Bitrate::BASELINE,
        };
        input_ok
            && rate_ok
            && bitrate_ok
            && !live.until_disconnect
            && live.desktop_cancellation.is_none()
            && live.pipeline_prefetches <= self.capture_frames_copied
            && (self.conversion_path.as_deref() == Some(GPU_CONVERSION)) == live.gpu_input_requested
            && live.session.ok()
            && live.transfer.ok()
            && live.video_lane_opened
            && live.first_frame_published
            && live.capture_deadline_reached
            && (FULL_VIEW_SECONDS..=maximum).contains(&self.requested_seconds)
            && live
                .capture_elapsed_us
                .is_some_and(|us| us >= self.requested_seconds * 1_000_000)
            && live.final_frames_published() >= 2
            && matches!((live.first_capture_us, live.last_capture_us), (Some(first), Some(last)) if last > first)
            && live.video_fin_acknowledged
            && live.viewer_closed_orderly
            && self.capture.ok()
            && self.requested_monitor_index.is_some()
            && self.requested_monitor_index == self.selected_monitor_index
            && self.capture_pixel_format.as_deref() == Some("BGRA8")
            && [self.last_frame_width, self.last_frame_height]
                .into_iter()
                .all(|dimension| dimension.is_some_and(|n| n > 0 && n.is_multiple_of(2)))
            && self.capture_frames_received == self.capture_frames_released
            && self
                .capture_frames_received
                .checked_sub(live.dropped_unsubmitted)
                == Some(inputs)
            && self
                .capture_frames_copied
                .checked_add(live.superseded_queued_frames)
                .is_some_and(|accounted| accounted <= self.capture_frames_received)
            && self.capture_frames_copied == self.copy_gpu_completions
            && self.converted_frames <= self.capture_frames_copied
            && self.encoding.ok()
            && self.selected_encoder_clsid.as_ref().is_some_and(|id| {
                self.hardware_mfts
                    .iter()
                    .any(|entry| entry.clsid.as_ref() == Some(id))
            })
            && self.encoder_async_runtime == Some(true)
            && self.encode_input_source.as_deref() == Some(LIVE_SOURCE)
            && self.live_encoder_counts_match(
                self.encoder_input_samples,
                self.need_input_events,
                self.have_output_events,
            )
            && self.encoded_bytes > 0
            && self.live_format_matches(live)
            && self.encoder_drained
    }

    fn desktop_teardown_ready(&self) -> bool {
        self.desktop_cleanup_ready()
            && self.live_view.as_ref().is_some_and(|view| {
                view.viewer_closed_orderly && view.session.ok() && view.desktop_boundary.is_none()
            })
    }

    fn desktop_cleanup_ready(&self) -> bool {
        self.capture.ok()
            && self.encoding.ok()
            && self.capture_frames_received == self.capture_frames_released
            && self.live_view.as_ref().is_some_and(|view| {
                view.until_disconnect
                    && (view.desktop_cancellation.is_some()
                        || view.awaiting_transport_timeout
                            && view.desktop_boundary == Some(DesktopBoundary::TransportTimeout))
                    && view.video_lane_opened
                    && view.first_frame_published
                    && view.frames_published > 0
                    && !view.capture_deadline_reached
                    && !view.video_fin_acknowledged
                    && view.input.as_ref().is_some_and(InputReport::releases_clear)
                    && view.publish_failure.is_none_or(|failure| {
                        (view.desktop_cancellation == Some(DesktopCancellation::TransportClosed)
                            && failure.stage == PublishFailureStage::WorkError)
                            || (view.awaiting_transport_timeout
                                && view.desktop_boundary == Some(DesktopBoundary::TransportTimeout)
                                && matches!(
                                    failure.stage,
                                    PublishFailureStage::TimerAfterPending
                                        | PublishFailureStage::WriterFrameAgeAfterPending
                                ))
                    })
            })
    }

    #[cfg(any(test, windows))]
    pub(crate) fn finish_desktop(
        &mut self,
        live: &live_boundary::Admission,
        native: Result<union_core::wire::ViewFinished, String>,
    ) -> Result<(), String> {
        let Err(detail) = native else {
            return Err("unexpected timed receipt for desktop session".into());
        };
        let view = self.live_view.as_mut().expect("desktop report");
        view.desktop_cancellation = live.desktop_cancellation();
        if !self.clean_runtime() || !self.desktop_teardown_ready() {
            return Err(detail);
        }
        self.live_view.as_mut().expect("desktop report").transfer = Stage::succeeded(format!(
            "desktop peer disconnected; no timed video receipt; {detail}"
        ));
        Ok(())
    }

    pub(crate) fn verified_desktop_boundary(&self) -> Option<DesktopBoundary> {
        let view = self.live_view.as_ref()?;
        if !view.until_disconnect
            || !self.architecture.ok()
            || !self.cleanup_errors.is_empty()
            || view.viewer_closed_orderly
        {
            return None;
        }
        let boundary = view.desktop_boundary?;
        let input = view
            .input
            .as_ref()
            .filter(|input| input.releases_clear() && input.desktop_pauses == 0);
        if view.video_lane_opened || input.as_ref().is_some_and(|input| input.inserted != 0) {
            return (matches!(
                boundary,
                DesktopBoundary::TransportTimeout | DesktopBoundary::SystemResumed
            ) && input.is_some()
                && self.clean_runtime()
                && self.desktop_cleanup_ready())
            .then_some(boundary);
        }
        // Idle/failed bind never activated native media. In particular do not
        // confuse an admitted connection that failed before handoff with idle.
        (self.runtime.status == Status::NotRun
            && self.shutdown.status == Status::NotRun
            && self.capture_frames_received == 0
            && match boundary {
                DesktopBoundary::AddressUnavailable => view.input.is_none(),
                DesktopBoundary::IdleTimeout | DesktopBoundary::SystemResumed => {
                    input.is_some_and(|input| input.inserted == 0)
                }
                DesktopBoundary::TransportTimeout => false,
            })
        .then_some(boundary)
    }

    pub fn exit_code(&self) -> u8 {
        if self.architecture.status == Status::Unsupported {
            return 2;
        }
        if !self.clean_runtime() {
            return 1;
        }
        match self.mode {
            // Disconnect deliberately abandons the current lane. This is
            // successful local teardown, not a duration/FIN assertion.
            Mode::ServeControl if self.requested_seconds == 0 => u8::from(
                !(self.stop_reason.as_deref() == Some("desktop_disconnected")
                    && self.desktop_teardown_ready()
                    && self.live_view.as_ref().is_some_and(|view| {
                        // Encoder measurements are joined after finish_desktop.
                        view.transfer.ok()
                            && match view.codec {
                                VideoCodec::H264 => self.validated_hevc_samples == 0,
                                VideoCodec::Hevc => {
                                    self.live_format_matches(view)
                                        && self.validated_h264_samples == 0
                                        && self.validated_hevc_samples >= view.frames_published
                                }
                            }
                    })),
            ),
            Mode::InventoryOnly => 0,
            Mode::ServeView | Mode::ServeControl => u8::from(!self.live_ready()),
            Mode::SyntheticStream => u8::from(!self.stream_ready(STREAM_GENERATIONS)),
            Mode::SyntheticVideoLoopback => u8::from(
                !(self.stream_ready(1)
                    && self.typed_loopback.as_ref().is_some_and(|receipt| {
                        receipt.received_aus == STREAM_FRAMES
                            && receipt.received_avcc_bytes == self.encoded_bytes
                    })),
            ),
            Mode::SyntheticFixture => u8::from(
                !(self.synthetic_ready()
                    && self.synthetic_fixture.as_ref().is_some_and(|output| {
                        output.stage.ok() && output.bytes == self.encoded_bytes
                    })),
            ),
            Mode::Probe
                if self.capture.ok()
                    && self.capture_frames_copied > 0
                    && self.copy_gpu_completions == self.capture_frames_copied
                    && self.capture_frames_received == self.capture_frames_copied
                    && self.capture_frames_received == self.capture_frames_released
                    && self.encoding.ok()
                    && self.selected_encoder_clsid.is_some()
                    && self.encoder_async_runtime == Some(true)
                    && self.encode_input_source.as_deref() == Some("captured_monitor")
                    && self.converted_frames == 1
                    && self.encoder_input_samples == self.converted_frames
                    && self.converted_frames <= self.capture_frames_copied
                    && self.need_input_events >= self.encoder_input_samples
                    && self.have_output_events >= self.encoded_samples
                    && self.encoded_samples > 0
                    && self.encoded_bytes > 0
                    && self.validated_h264_samples == self.encoded_samples
                    && matches!(self.h264_sample_layout.as_deref(), Some("annex_b" | "avcc"))
                    && !self.h264_sps_bytes.is_empty()
                    && !self.h264_pps_bytes.is_empty()
                    && self
                        .h264_nal_types
                        .iter()
                        .any(|kind| (1..=5).contains(kind))
                    && self.encoder_drained =>
            {
                0
            }
            Mode::Probe => 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::CaptureArgs;

    #[test]
    fn camera_record_report_defaults_to_unverified_for_older_json() {
        let mut json = serde_json::to_value(report(Mode::ServeView)).unwrap();
        let field = "encoder_camera_record_verified";
        assert_eq!(json["live_view"][field], false);
        json["live_view"][field] = true.into();
        let verified: Report = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(verified).unwrap()["live_view"][field],
            true
        );
        json["live_view"].as_object_mut().unwrap().remove(field);
        let older: Report = serde_json::from_value(json).unwrap();
        assert_eq!(
            serde_json::to_value(older).unwrap()["live_view"][field],
            false
        );
    }

    fn desktop_after_first_publication() -> Report {
        let mut r = report(Mode::ServeControl);
        r.requested_seconds = 0;
        r.architecture = Stage::succeeded("ARM64");
        r.runtime = Stage::succeeded("COM/MF");
        r.inventory = Stage::succeeded("hardware MFT");
        r.shutdown = Stage::succeeded("joined");
        r.capture = Stage::succeeded("copied and released");
        r.encoding = Stage::succeeded("first verified hardware output");
        r.capture_frames_received = 1;
        r.capture_frames_released = 1;
        let view = r.live_view.as_mut().unwrap();
        view.until_disconnect = true;
        view.session = Stage::succeeded("authenticated peer closed");
        view.viewer_closed_orderly = true;
        view.video_lane_opened = true;
        view.published(1_000, false);
        view.input = Some(InputReport {
            inserted: 1,
            cleanup_inserted: 1,
            unresolved: 0,
            picture_expirations: 0,
            desktop_pauses: 0,
            desktop_returns: 0,
            inserted_after_return: 0,
            start_requests: 0,
            repeated_releases: 0,
            unconfirmed_releases: 0,
            return_effects: None,
            consent: None,
            elevated: None,
        });
        r
    }

    #[test]
    fn desktop_disconnect_needs_a_refused_operation_not_just_revoked_authority() {
        let live = live_boundary::Admission::desktop();
        assert!(live.activate());
        let permit = live.admit().unwrap();
        assert!(live.admit().is_none(), "already held, not revoked");
        live.revoke();
        drop(permit);
        let mut r = desktop_after_first_publication();
        // The native fault already happened. A subsequent close observed
        // while deciding about recovery cannot turn it into cancellation.
        let failure = live_boundary::FrameFailure::Terminal("GPU copy failed".into());
        let now = std::time::Instant::now();
        assert!(
            failure
                .arm_recovery(r.live_view.as_mut().unwrap(), &live, 1, || now, now)
                .is_none()
        );
        assert_eq!(
            r.finish_desktop(&live, Err(failure.detail())),
            Err("GPU copy failed".into())
        );
        assert_eq!(r.live_view.as_ref().unwrap().desktop_cancellation, None);
        r.stop_reason = Some("desktop_disconnected".into());
        r.live_view.as_mut().unwrap().transfer = Stage::succeeded("peer closed");
        assert_eq!(r.exit_code(), 1);
    }

    #[test]
    fn pending_video_write_requires_exact_transport_timeout_to_retry() {
        let mut r = desktop_after_first_publication();
        let RecoveryTrigger::Publish(mut diagnostic) = test_recovery(1, 0).trigger else {
            unreachable!()
        };
        diagnostic.stage = PublishFailureStage::TimerAfterPending;
        let view = r.live_view.as_mut().unwrap();
        view.publish_failure = Some(diagnostic);
        view.viewer_closed_orderly = false;
        view.desktop_boundary = Some(DesktopBoundary::TransportTimeout);
        assert_eq!(r.verified_desktop_boundary(), None);
        r.live_view.as_mut().unwrap().awaiting_transport_timeout = true;
        assert_eq!(
            r.verified_desktop_boundary(),
            Some(DesktopBoundary::TransportTimeout)
        );
        let view = r.live_view.as_mut().unwrap();
        view.desktop_boundary = None;
        view.viewer_closed_orderly = true;
        assert!(!r.desktop_teardown_ready());
    }

    #[test]
    fn transport_retry_never_certifies_a_clean_close_or_overrides_cleanup_and_desktop_loss() {
        for boundary in [
            DesktopBoundary::TransportTimeout,
            DesktopBoundary::SystemResumed,
        ] {
            let mut r = desktop_after_first_publication();
            let view = r.live_view.as_mut().unwrap();
            view.viewer_closed_orderly = false;
            view.session = Stage::failed("interrupted");
            view.desktop_boundary = Some(boundary);
            view.desktop_cancellation = Some(DesktopCancellation::AuthorityRevoked);
            assert_eq!(r.verified_desktop_boundary(), Some(boundary));
            r.stop_reason = Some("desktop_disconnected".into());
            assert_eq!(r.exit_code(), 1);
            let view = r.live_view.as_mut().unwrap();
            view.input.as_mut().unwrap().unresolved = 1;
            assert_eq!(r.verified_desktop_boundary(), None);
            let view = r.live_view.as_mut().unwrap();
            view.input.as_mut().unwrap().unresolved = 0;
            view.input.as_mut().unwrap().unconfirmed_releases = 1;
            assert_eq!(r.verified_desktop_boundary(), None);
            let view = r.live_view.as_mut().unwrap();
            view.input.as_mut().unwrap().unconfirmed_releases = 0;
            view.input.as_mut().unwrap().desktop_pauses = 1;
            assert_eq!(r.verified_desktop_boundary(), None);
            r.live_view
                .as_mut()
                .unwrap()
                .input
                .as_mut()
                .unwrap()
                .desktop_pauses = 0;
            r.cleanup_errors.push("MFT shutdown failed".into());
            assert_eq!(r.verified_desktop_boundary(), None);
        }
    }

    #[test]
    fn hevc_desktop_distinguishes_teardown_from_joined_encoder_proof() {
        let live = live_boundary::Admission::desktop();
        assert!(live.activate());
        live.revoke();
        assert!(live.admit().is_none());
        let mut r = desktop_after_first_publication();
        let view = r.live_view.as_mut().unwrap();
        view.codec = VideoCodec::Hevc;
        view.gpu_input_requested = true;
        r.validated_hevc_samples = 1;
        r.conversion_path = Some(GPU_CONVERSION.into());
        r.hevc_sample_layout = Some("hvcc".into());
        r.hevc_parameter_set_bytes = Some([24, 42, 5]);
        r.finish_desktop(&live, Err("admission refused".into()))
            .unwrap();
        r.stop_reason = Some("desktop_disconnected".into());
        assert_eq!(r.exit_code(), 1);
        let view = r.live_view.as_mut().unwrap();
        view.verified_encoder_fps = Some(view.requested_fps);
        view.verified_bitrate_bps = Some(view.target_mbps.bits_per_second());
        assert_eq!(r.exit_code(), 0);
        r.validated_h264_samples = 1;
        assert_eq!(r.exit_code(), 1);
    }

    #[test]
    fn desktop_disconnect_after_one_frame_requires_orderly_close_and_clean_input() {
        let live = live_boundary::Admission::desktop();
        assert!(live.activate());
        live.revoke();
        assert!(live.admit().is_none());
        let mut r = desktop_after_first_publication();
        r.finish_desktop(&live, Err("capture admission refused".into()))
            .unwrap();
        r.stop_reason = Some("desktop_disconnected".into());
        let bytes = serde_json::to_vec(&r).unwrap();
        let mut r: Report = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(r.exit_code(), 0);
        let view = r.live_view.as_mut().unwrap();
        assert_eq!(
            view.desktop_cancellation,
            Some(DesktopCancellation::AuthorityRevoked)
        );
        assert!(!view.capture_deadline_reached && !view.video_fin_acknowledged);
        view.input.as_mut().unwrap().unresolved = 1;
        assert_eq!(r.exit_code(), 1, "held input at disconnect");
        let view = r.live_view.as_mut().unwrap();
        view.input.as_mut().unwrap().unresolved = 0;
        view.input.as_mut().unwrap().unconfirmed_releases = 1;
        assert_eq!(r.exit_code(), 1, "unconfirmed release at disconnect");
        let view = r.live_view.as_mut().unwrap();
        view.input.as_mut().unwrap().unconfirmed_releases = 0;
        view.viewer_closed_orderly = false;
        assert_eq!(r.exit_code(), 1, "control failure is not a disconnect");
        let view = r.live_view.as_mut().unwrap();
        view.viewer_closed_orderly = true;
        view.first_frame_published = false;
        view.frames_published = 0;
        assert_eq!(r.exit_code(), 1, "closed before publication");
        let mut failed = desktop_after_first_publication();
        failed.cleanup_errors.push("encoder close failed".into());
        assert!(
            failed
                .finish_desktop(&live, Err("cancelled".into()))
                .is_err()
        );
        live.close_signal()();
        let mut closed = desktop_after_first_publication();
        assert!(
            closed
                .finish_desktop(&live, Err("item closed".into()))
                .is_err()
        );
    }

    #[test]
    fn desktop_disconnect_allows_video_close_to_win_but_not_other_publish_errors() {
        use union_host_windows::writer::WriterError;
        use union_net::{StreamFailure, VideoFailure};
        for (error, cancelled) in [
            (
                WriterError::from(VideoFailure::Stream(StreamFailure::Closed)),
                true,
            ),
            (
                WriterError::from(VideoFailure::Stream(StreamFailure::Timeout)),
                false,
            ),
            (WriterError::from(VideoFailure::FrameAge), false),
            (WriterError::State("invalid bootstrap"), false),
        ] {
            let live = live_boundary::Admission::desktop();
            assert!(live.activate());
            let mut r = desktop_after_first_publication();
            let RecoveryTrigger::Publish(mut diagnostic) = test_recovery(1, 0).trigger else {
                unreachable!()
            };
            diagnostic.stage = PublishFailureStage::WorkError;
            r.live_view.as_mut().unwrap().publish_failure = Some(diagnostic);
            live.writer_error(&error);
            live.revoke(); // Control observed the normal peer close second.
            let detail = error.to_string();
            let result = r.finish_desktop(&live, Err(detail.clone()));
            if cancelled {
                result.unwrap();
                r.stop_reason = Some("desktop_disconnected".into());
                assert_eq!(r.exit_code(), 0);
                r.encoding = Stage::failed("independent encoder failure");
                assert_eq!(r.exit_code(), 1);
            } else {
                assert_eq!(result, Err(detail));
            }
        }
    }

    #[test]
    fn restart_bootstraps_do_not_inflate_periodic_idr_spikes() {
        let mut live = LiveView::new();
        for (key, bytes, us, seq) in [
            (true, 240, 50, 0),
            (false, 30, 4, 1),
            (true, 180, 10, 60),
            (true, 320, 75, 0),
            (true, 120, 20, 60),
        ] {
            live.record_picture(key, bytes, us, seq);
        }
        let pics = live.pictures;
        assert_eq!((pics.bootstrap.count, pics.bootstrap.max_bytes), (2, 320));
        assert_eq!(
            (
                pics.recurring_idr.count,
                pics.recurring_idr.total_bytes,
                pics.recurring_idr.max_bytes,
                pics.recurring_idr.max_encode_us
            ),
            (2, 300, 180, 20)
        );
        assert_eq!(pics.inter.total_bytes, 30);
    }

    #[test]
    fn live_report_distinguishes_first_frame_from_completed_run() {
        let mut r = report(Mode::ServeView);
        r.architecture = Stage::succeeded("ARM64");
        r.runtime = Stage::succeeded("COM/MF");
        r.inventory = Stage::succeeded("hardware MFT");
        r.shutdown = Stage::succeeded("joined");
        assert_eq!(r.exit_code(), 1);
        let json = serde_json::to_value(r).unwrap();
        assert_eq!(json["mode"], "serve_view");
        assert_eq!(json["live_view"]["first_frame_published"], false);
        assert_eq!(json["live_view"]["capture_deadline_reached"], false);
        let mut r: Report = serde_json::from_value(json).unwrap();
        r.capture = Stage::succeeded("released frames");
        r.encoding = Stage::succeeded("drained hardware");
        r.encoder_drained = true;
        r.selected_monitor_index = r.requested_monitor_index;
        r.capture_pixel_format = Some("BGRA8".into());
        r.last_frame_width = Some(1920);
        r.last_frame_height = Some(1080);
        r.selected_encoder_clsid = Some("hardware".into());
        r.hardware_mfts.push(MftInfo {
            clsid: r.selected_encoder_clsid.clone(),
            friendly_name: None,
            hardware_url: None,
            async_transform: None,
            attribute_errors: vec![],
        });
        r.encoder_async_runtime = Some(true);
        r.encoded_bytes = 900;
        r.h264_sample_layout = Some("avcc".into());
        r.h264_sps_bytes = vec![12];
        r.h264_pps_bytes = vec![5];
        let frames = |r: &mut Report, n| {
            let live = r.live_view.as_mut().unwrap();
            live.frames_published = n;
            r.capture_frames_received = n + 1;
            r.capture_frames_released = n + 1;
            r.copy_gpu_completions = n;
            r.capture_frames_copied = n;
            r.converted_frames = n;
            r.encoder_input_samples = n;
            r.need_input_events = n;
            r.have_output_events = n;
            r.encoded_samples = n;
            r.validated_h264_samples = n;
        };
        let live = r.live_view.as_mut().unwrap();
        live.session = Stage::succeeded("viewer closed");
        live.transfer = Stage::succeeded("FIN acknowledged");
        live.video_lane_opened = true;
        live.first_frame_published = true;
        live.first_capture_us = Some(1_000);
        live.last_capture_us = live.first_capture_us;
        live.dropped_unsubmitted = 1;
        live.video_fin_acknowledged = true;
        live.viewer_closed_orderly = true;
        frames(&mut r, 1);
        assert_eq!(r.exit_code(), 1, "even a clean one-frame run is incomplete");
        frames(&mut r, 2);
        r.live_view.as_mut().unwrap().last_capture_us = Some(80_000);
        assert_eq!(r.exit_code(), 1, "early close is not a full run");
        r.live_view.as_mut().unwrap().capture_deadline_reached = true;
        r.live_view.as_mut().unwrap().capture_elapsed_us = Some(60_000_000);
        assert_eq!(
            r.exit_code(),
            1,
            "even a 60-second observation cannot satisfy a shorter request"
        );
        r.requested_seconds = 60;
        r.live_view.as_mut().unwrap().capture_elapsed_us = None;
        assert_eq!(
            r.exit_code(),
            1,
            "a deadline flag is not an interval measurement"
        );
        r.live_view.as_mut().unwrap().capture_elapsed_us = Some(59_999_999);
        assert_eq!(r.exit_code(), 1, "a genuinely short interval cannot pass");
        r.live_view.as_mut().unwrap().capture_elapsed_us = Some(60_000_000);
        assert_eq!(r.exit_code(), 0);
        r.live_view.as_mut().unwrap().superseded_queued_frames = 1;
        assert_eq!(
            r.exit_code(),
            1,
            "view-only intake cannot skip queued frames"
        );
        r.mode = Mode::ServeControl;
        assert_eq!(r.exit_code(), 1, "missing input accounting");
        r.live_view.as_mut().unwrap().input = Some(InputReport {
            inserted: 2,
            cleanup_inserted: 1,
            unresolved: 1,
            picture_expirations: 1,
            desktop_pauses: 0,
            desktop_returns: 0,
            inserted_after_return: 0,
            start_requests: 0,
            repeated_releases: 0,
            unconfirmed_releases: 0,
            return_effects: None,
            consent: None,
            elevated: None,
        });
        assert_eq!(r.exit_code(), 1, "video success cannot hide a stuck key");
        r.live_view
            .as_mut()
            .unwrap()
            .input
            .as_mut()
            .unwrap()
            .unresolved = 0;
        assert_eq!(r.exit_code(), 0);
        r.live_view.as_mut().unwrap().superseded_queued_frames = 2;
        assert_eq!(r.exit_code(), 1, "a copied lease cannot also be superseded");
        r.live_view.as_mut().unwrap().superseded_queued_frames = 0;
        r.live_view.as_mut().unwrap().gpu_input_requested = true;
        assert_eq!(r.exit_code(), 1, "a staging run cannot pass the GPU gate");
        r.conversion_path = Some(GPU_CONVERSION.into());
        assert_eq!(r.exit_code(), 0);
        use union_core::session::ViewRate;
        r.live_view.as_mut().unwrap().requested_fps = ViewRate::Hz60;
        assert_eq!(r.exit_code(), 1, "missing rate evidence");
        r.live_view.as_mut().unwrap().verified_encoder_fps = Some(ViewRate::Hz30);
        assert_eq!(r.exit_code(), 1, "silent rate change");
        r.live_view.as_mut().unwrap().verified_encoder_fps = Some(ViewRate::Hz60);
        assert_eq!(r.exit_code(), 0);
        r.live_view.as_mut().unwrap().target_mbps = crate::cli::Bitrate::try_from(24).unwrap();
        for verified in [None, Some(8_000_000), Some(24_000_000)] {
            r.live_view.as_mut().unwrap().verified_bitrate_bps = verified;
            assert_eq!(r.exit_code(), u8::from(verified != Some(24_000_000)));
        }
        {
            let mut hevc: Report =
                serde_json::from_value(serde_json::to_value(&r).unwrap()).unwrap();
            hevc.live_view.as_mut().unwrap().codec = VideoCodec::Hevc;
            assert_eq!(hevc.exit_code(), 1, "AVC evidence cannot qualify HEVC");
            hevc.validated_hevc_samples = hevc.encoded_samples;
            hevc.validated_h264_samples = 0;
            hevc.h264_sample_layout = None;
            hevc.h264_sps_bytes.clear();
            hevc.h264_pps_bytes.clear();
            hevc.hevc_sample_layout = Some("hvcc".into());
            hevc.hevc_parameter_set_bytes = Some([24, 42, 5]);
            assert_eq!(hevc.exit_code(), 0);
            hevc.hevc_parameter_set_bytes = Some([0, 42, 5]);
            assert_eq!(hevc.exit_code(), 1, "missing VPS");
        }
        r.live_view.as_mut().unwrap().until_disconnect = true;
        assert_eq!(r.exit_code(), 1, "desktop is not timed trial proof");
        let saved = r.requested_seconds;
        r.requested_seconds = 0;
        assert_eq!(r.exit_code(), 1, "no peer disconnect evidence");
        r.stop_reason = Some("desktop_disconnected".into());
        assert_eq!(r.exit_code(), 1, "a stop label is not native cancellation");
        let live = r.live_view.as_mut().unwrap();
        live.desktop_cancellation = Some(DesktopCancellation::AuthorityRevoked);
        assert!(live.terminal_receipt([7; 16], 60).is_none());
        assert_eq!(r.exit_code(), 1, "desktop cannot claim timed completion");
        r.live_view.as_mut().unwrap().desktop_cancellation = None;
        r.stop_reason = None;
        r.requested_seconds = saved;
        r.live_view.as_mut().unwrap().until_disconnect = false;
        r.live_view.as_mut().unwrap().verified_bitrate_bps = None;
        r.live_view.as_mut().unwrap().target_mbps = crate::cli::Bitrate::BASELINE;
        r.live_view.as_mut().unwrap().verified_encoder_fps = None;
        r.live_view.as_mut().unwrap().requested_fps = ViewRate::Hz30;
        r.live_view.as_mut().unwrap().gpu_input_requested = false;
        r.conversion_path = None;
        for (seconds, elapsed, expected) in [
            (300, 299_999_999, 1),
            (300, 300_000_000, 0),
            (720, 719_999_999, 1),
            (720, 720_000_000, 0),
            (721, 721_000_000, 1),
        ] {
            r.requested_seconds = seconds;
            r.live_view.as_mut().unwrap().capture_elapsed_us = Some(elapsed);
            assert_eq!(r.exit_code(), expected);
        }
        r.requested_seconds = 60;
        r.mode = Mode::ServeView;
        assert_eq!(r.exit_code(), 1, "view-only cannot report input effects");
        r.live_view.as_mut().unwrap().input = None;
        r.requested_seconds = 300;
        assert_eq!(r.exit_code(), 1, "view-only remains capped at 60 seconds");
        r.requested_seconds = 60;
        r.live_view.as_mut().unwrap().capture_elapsed_us = Some(60_000_000);
        r.live_view.as_mut().unwrap().video_fin_acknowledged = false;
        assert_eq!(r.exit_code(), 1, "unverified FIN cannot pass");
        r.live_view.as_mut().unwrap().video_fin_acknowledged = true;
        r.cleanup_errors
            .push("worker resource did not close".into());
        assert_eq!(r.exit_code(), 1, "native cleanup failure cannot pass");
        r.cleanup_errors.clear();

        // The abandoned frame is validated native output, not a local publish.
        frames(&mut r, 63);
        let live = r.live_view.as_mut().unwrap();
        live.frames_published = 62;
        live.recovery = Some(test_recovery(60, 2));
        assert_eq!(
            r.exit_code(),
            0,
            "full capture and final-lane clean completion"
        );
        r.live_view.as_mut().unwrap().video_fin_acknowledged = false;
        assert_eq!(
            r.exit_code(),
            1,
            "recovery cannot substitute for final FIN ACK"
        );
        r.live_view.as_mut().unwrap().video_fin_acknowledged = true;
        r.live_view.as_mut().unwrap().recovery = Some(test_recovery(61, 1));
        assert_eq!(
            r.exit_code(),
            1,
            "old-lane frames cannot satisfy final-lane progression"
        );
        r.live_view.as_mut().unwrap().recovery = Some(test_recovery(60, 3));
        assert_eq!(r.exit_code(), 1, "local counts must reconcile exactly");
        let mut recovery = test_recovery(60, 2);
        recovery.stage = RecoveryStage::GenerationPublished;
        r.live_view.as_mut().unwrap().recovery = Some(recovery);
        assert_eq!(
            r.exit_code(),
            1,
            "notified restart is not a successful bootstrap"
        );

        let mut recovery = test_recovery(60, 2);
        recovery.trigger = RecoveryTrigger::Encoder {
            stage: EncoderRecoveryStage::FrameAgeAfterSubmitBeforeHaveOutput,
        };
        r.live_view.as_mut().unwrap().recovery = Some(recovery);
        // 63 accepted = 60 old + 1 discarded + 2 final. The discarded
        // sample has no observed HaveOutput, encoded or validated AU.
        r.have_output_events = 62;
        r.encoded_samples = 62;
        r.validated_h264_samples = 62;
        assert_eq!(r.exit_code(), 0);
        let live = r.live_view.as_ref().unwrap();
        assert_eq!(
            live.terminal_receipt([7; 16], 60).unwrap().frames_published,
            2
        );
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(
            json["live_view"]["recovery"]["trigger"],
            serde_json::json!({
                "stage": "frame_age_after_submit_before_have_output",
            })
        );
        assert_eq!(
            serde_json::from_value::<Report>(json).unwrap().exit_code(),
            0
        );
        assert!(!r.live_encoder_counts_match(62, 63, 62));
        assert!(!r.live_encoder_counts_match(63, 63, 63));
        r.validated_h264_samples = 63;
        assert_eq!(r.exit_code(), 1, "claimed validation of dropped input");
        r.validated_h264_samples = 62;
        r.encoder_drained = false;
        assert_eq!(r.exit_code(), 1, "discard is not final encoder drain");

        // 1 + 60 + 2 commits; one discarded input and one unpublished AU.
        frames(&mut r, 65);
        r.encoder_drained = true;
        r.have_output_events = 64;
        r.encoded_samples = 64;
        r.validated_h264_samples = 64;
        let live = r.live_view.as_mut().unwrap();
        live.frames_published = 63;
        let first = live.recovery.as_mut().unwrap();
        first.old_frames_published = 1;
        first.successor_frames_published = 60;
        live.second_recovery = Some(test_recovery(60, 2));
        assert_eq!(
            live.terminal_receipt([7; 16], 60).unwrap().frames_published,
            2
        );
        assert_eq!(r.exit_code(), 0);
        // A completed publish timeout followed by a submitted age has
        // the same totals, but the second generation has no final output.
        let live = r.live_view.as_mut().unwrap();
        std::mem::swap(
            &mut live.recovery.as_mut().unwrap().trigger,
            &mut live.second_recovery.as_mut().unwrap().trigger,
        );
        assert_eq!(r.exit_code(), 0);
        assert_eq!(
            serde_json::from_value::<Report>(serde_json::to_value(&r).unwrap())
                .unwrap()
                .exit_code(),
            0
        );
        r.have_output_events = 65;
        assert_eq!(
            r.exit_code(),
            1,
            "cannot count output for discarded second input"
        );
        r.have_output_events = 64;
        let live = r.live_view.as_mut().unwrap();
        live.recovery.as_mut().unwrap().trigger = live.second_recovery.as_ref().unwrap().trigger;
        let mut invalid = test_recovery(60, 2);
        invalid.stage = RecoveryStage::GenerationPublished;
        r.live_view.as_mut().unwrap().second_recovery = Some(invalid);
        assert_eq!(r.exit_code(), 1);
        r.live_view.as_mut().unwrap().second_recovery = Some(test_recovery(61, 2));
        assert_eq!(
            r.exit_code(),
            1,
            "generation 2 must reconcile on both transitions"
        );
    }

    #[test]
    fn recovery_terminal_counts_only_final_lane() {
        let mut live = LiveView::new();
        live.frames_published = 62;
        live.capture_elapsed_us = Some(60_000_008);
        live.recovery = Some(test_recovery(60, 2));
        assert_eq!(
            live.terminal_receipt([7; 16], 60).unwrap(),
            union_core::wire::ViewFinished {
                session: [7; 16],
                requested_seconds: 60,
                capture_elapsed_us: 60_000_008,
                frames_published: 2,
            }
        );
        assert_eq!(serde_json::to_value(&live).unwrap()["frames_published"], 62);
    }

    #[test]
    fn completed_entry_recovery_counts_one_abandoned_output_and_only_final_lane_in_receipt() {
        let mut live = LiveView::new();
        live.frames_published = 62;
        live.capture_elapsed_us = Some(60_000_008);
        for (stage, output_count) in [
            (PublishFailureStage::ExpiredAtEntry, Some(63)),
            (PublishFailureStage::TimerAfterPending, Some(63)),
            (PublishFailureStage::WriterFrameAge, Some(63)),
            (PublishFailureStage::WriterFrameAgeAfterPending, Some(63)),
            (PublishFailureStage::TimerBeforeFirstPoll, None),
            (PublishFailureStage::WorkError, None),
            (PublishFailureStage::ReadyLate, None),
        ] {
            let mut recovery = test_recovery(60, 2);
            let RecoveryTrigger::Publish(trigger) = &mut recovery.trigger else {
                unreachable!()
            };
            trigger.stage = stage;
            trigger.publish_entry_slack_ns =
                Some(if stage == PublishFailureStage::ExpiredAtEntry {
                    -1
                } else {
                    17
                });
            live.recovery = Some(recovery);
            assert_eq!(
                live.complete_output_count(),
                output_count,
                "reconcile exactly one abandoned output for {stage:?}"
            );
            if output_count.is_some() {
                assert_eq!(
                    live.terminal_receipt([7; 16], 60).unwrap().frames_published,
                    2
                );
            }
        }
    }

    fn test_recovery(old: u64, successor: u64) -> LiveRecovery {
        LiveRecovery {
            old_frames_published: old,
            successor_frames_published: successor,
            bootstrap: None,
            discarded_bootstrap: None,
            pre_input_expiry: None,
            trigger: RecoveryTrigger::Publish(PublishFailure {
                stage: PublishFailureStage::TimerAfterPending,
                work_edge: None,
                pending_au: None,
                pending_config_generation: None,
                at_dequeue_slack_ns: None,
                after_copy_slack_ns: Some(19),
                after_conversion_slack_ns: Some(18),
                publish_entry_slack_ns: Some(17),
                ready_late_slack_ns: None,
            }),
            stage: RecoveryStage::Restarted,
        }
    }

    pub(super) fn report(mode: Mode) -> Report {
        Report::new(&Args {
            invocation: match mode {
                Mode::InventoryOnly => Invocation::InventoryOnly,
                Mode::Probe => Invocation::Probe(CaptureArgs {
                    seconds: 1,
                    monitor_index: None,
                }),
                Mode::SyntheticFixture => {
                    Invocation::SyntheticFixture(fixture::FixturePath::parse("new.h264").unwrap())
                }
                Mode::SyntheticStream => Invocation::SyntheticStream,
                Mode::SyntheticVideoLoopback => Invocation::SyntheticVideoLoopback,
                Mode::ServeView | Mode::ServeControl => {
                    Invocation::ServeView(crate::cli::ViewArgs {
                        access: if mode == Mode::ServeControl {
                            crate::cli::Access::Control
                        } else {
                            crate::cli::Access::View
                        },
                        bind: "192.168.1.10:4433".parse().unwrap(),
                        client_ip: "192.168.1.11".parse().unwrap(),
                        client_cert: "mac public.der".into(),
                        gpu_input: false,
                        codec: VideoCodec::H264,
                        rate: union_core::session::ViewRate::Hz30,
                        bitrate: crate::cli::Bitrate::BASELINE,
                        local_cursor: false,
                        clipboard: Default::default(),
                        administrator_windows: false,
                        files: Default::default(),
                        images: Default::default(),
                        playback_audio: false,
                        client_pin: "0".repeat(64).parse().unwrap(),
                        seconds: Some(1),
                        monitor_index: 0,
                    })
                }
            },
            json: true,
        })
    }

    #[test]
    fn live_intake_recovers_the_next_fresh_lease_without_sleeping_or_draining_it() {
        use live_boundary::SourceTimeRejection::ExpiredAge;
        use std::cell::Cell;
        let mut r = report(Mode::ServeView);
        let polls = Cell::new(0);
        let sample = r.poll_live_frame(
            || true,
            |_| {
                let index = polls.replace(polls.get() + 1);
                Ok::<_, ()>(Some(match index {
                    0 => LiveCandidate::SourceTimeRejected(ExpiredAge),
                    1 => LiveCandidate::Copied(42),
                    _ => panic!("read past first eligible frame"),
                }))
            },
        );
        assert!(matches!(sample, Ok(LivePoll::Copied(42))));
        assert_eq!(polls.get(), 2);
        let live = r.live_view.as_ref().unwrap();
        assert_eq!(live.capture_source_time_rejected.expired_age, 1);
        assert_eq!(live.capture_empty_polls, 0);
    }

    #[test]
    fn live_intake_rechecks_stop_and_bounds_an_expired_burst() {
        use live_boundary::SourceTimeRejection::ExpiredAfterMapping;
        use std::cell::Cell;
        for stop in [true, false] {
            let mut r = report(Mode::ServeView);
            let polls = Cell::new(0);
            let sample = r.poll_live_frame(
                || !stop || polls.get() == 0,
                |_| {
                    let previous = polls.replace(polls.get() + 1);
                    assert!(previous < 2);
                    Ok::<_, ()>(Some(LiveCandidate::<()>::SourceTimeRejected(
                        ExpiredAfterMapping,
                    )))
                },
            );
            if stop {
                assert!(matches!(sample, Ok(LivePoll::Stopped)));
                assert_eq!(polls.get(), 1);
            } else {
                assert!(matches!(sample, Ok(LivePoll::Pending)));
                assert_eq!(polls.get(), 2);
            }
        }
    }

    #[test]
    fn live_intake_examines_the_only_eligible_queued_update() {
        use live_boundary::SourceEpoch;
        use std::{cell::Cell, time::Duration};

        let mut r = report(Mode::ServeView);
        let epoch = SourceEpoch::new(10_000_000, 10_000_000).unwrap();
        let queued = Cell::new(Some(10_020_005));
        let polls = Cell::new(0);
        let copies = Cell::new(0);
        let poll = |_: &mut Report| {
            polls.set(polls.get() + 1);
            Ok::<_, ()>(queued.take().map(|relative| {
                let sample =
                    match epoch.map(relative, 10_021_000, Duration::from_micros(2_100), None) {
                        Ok(sample) => sample,
                        Err(reason) => return LiveCandidate::SourceTimeRejected(reason),
                    };
                copies.set(copies.get() + 1);
                LiveCandidate::Copied(sample)
            }))
        };

        let result = r.poll_live_frame(|| true, poll).unwrap();
        let LivePoll::Copied(sample) = result else {
            panic!(
                "queued fresh update never reached the copy attempt; polls={}, copies={}",
                polls.get(),
                copies.get()
            );
        };
        assert_eq!(sample.capture_us, 1_999);
        assert_eq!((polls.get(), copies.get()), (1, 1));
        assert!(matches!(
            r.poll_live_frame(|| true, poll),
            Ok(LivePoll::Pending)
        ));
        assert_eq!((polls.get(), copies.get()), (2, 1));
        assert_eq!(r.live_view.as_ref().unwrap().capture_empty_polls, 1);
    }

    #[test]
    fn live_intake_reports_signed_future_qpc_deltas_only_after_close() {
        use live_boundary::SourceEpoch;
        use std::time::Duration;
        let mut r = report(Mode::ServeView);
        let epoch = SourceEpoch::new(3, 3_000_000).unwrap();
        // Nominal floor is 10_000_006; the shifted QPC floor is 10_000_003.
        let map = |relative| epoch.map(relative, 3_000_002, Duration::ZERO, None);
        let rejections = |r: &Report| {
            serde_json::to_value(&r.live_view.as_ref().unwrap().capture_source_time_rejected)
                .unwrap()
        };
        // At the old comparator's equality boundary, the frame is still eligible.
        assert!(map(10_000_002).is_ok());
        for relative in [10_000_006, 10_005_006, 10_000_003] {
            let result = r.poll_live_frame(
                || true,
                |_| {
                    Ok::<_, ()>(Some(LiveCandidate::<()>::SourceTimeRejected(
                        map(relative).unwrap_err(),
                    )))
                },
            );
            assert!(matches!(result, Ok(LivePoll::Pending)));
        }
        let released = rejections(&r);
        assert_eq!(released["future_vs_qpc"], 3);
        assert_eq!(released["future_vs_qpc_delta_min_100ns"], -3);
        assert_eq!(released["future_vs_qpc_delta_max_100ns"], 5_000);
        assert_eq!(released["future_vs_qpc_frequency_hz"], 3_000_000);

        let result = r.poll_live_frame::<(), _>(
            || true,
            |_| {
                // Model with_frame: if Close fails, it returns an error, not
                // the candidate the callback already classified.
                assert!(map(10_010_006).is_err());
                Err("CaptureFrame.Close failed")
            },
        );
        assert!(matches!(result, Err("CaptureFrame.Close failed")));
        assert_eq!(rejections(&r), released);
    }

    #[test]
    fn live_intake_reports_wide_future_qpc_delta() {
        use live_boundary::SourceEpoch;
        use std::time::Duration;
        let mut r = report(Mode::ServeView);
        let epoch = SourceEpoch::new(0, 1).unwrap();
        let result = r.poll_live_frame(
            || true,
            |_| {
                // The unshifted QPC floor exceeds i64::MAX but the signed
                // difference is representable. Do not narrow before subtracting.
                let reason = epoch
                    .map(i64::MAX - 1, 922_337_203_686, Duration::ZERO, None)
                    .unwrap_err();
                Ok::<_, ()>(Some(LiveCandidate::<()>::SourceTimeRejected(reason)))
            },
        );
        assert!(matches!(result, Ok(LivePoll::Pending)));
        let json = serde_json::to_value(&r).unwrap();
        let rejections = &json["live_view"]["capture_source_time_rejected"];
        assert_eq!(rejections["future_vs_qpc"], 1);
        assert_eq!(rejections["future_vs_qpc_delta_min_100ns"], -5_224_194);
        assert_eq!(rejections["future_vs_qpc_delta_max_100ns"], -5_224_194);
    }

    #[test]
    fn live_intake_distinguishes_rejected_leases_from_empty_polls_and_stop() {
        use live_boundary::SourceEpoch;
        use std::time::{Duration, Instant};
        use union_core::video::FRAME_AGE_LIMIT_US;

        let mut r = report(Mode::ServeView);
        let epoch = SourceEpoch::new(10_000_000, 10_000_000).unwrap();
        let relative = 10_020_005;
        let before_epoch = Instant::now();
        let cutoff = 2_000 + FRAME_AGE_LIMIT_US;
        for (frame, elapsed_us, qpc, prior) in [
            (relative, cutoff, 30_000_000, None), // expired at dequeue
            (relative, 2_100, 10_021_000, Some(relative)), // non-progressing
            (relative, 2_100, relative, None),    // future vs QPC
            (10_000_001, 2_100, 10_021_000, None), // before epoch
            (relative, cutoff - 1, 30_000_000, None), // expires before copy
        ] {
            let mut eligible = true;
            let result = r.poll_live_frame(
                || std::mem::take(&mut eligible),
                |_| {
                    Ok::<_, ()>(Some(
                        epoch
                            .map(frame, qpc, Duration::from_micros(elapsed_us), prior)
                            .and_then(|sample| {
                                sample.copy_deadline(before_epoch, || {
                                    before_epoch + Duration::from_micros(cutoff)
                                })
                            })
                            .map_or_else(LiveCandidate::SourceTimeRejected, LiveCandidate::Copied),
                    ))
                },
            );
            if elapsed_us >= cutoff - 1 {
                assert!(matches!(result, Ok(LivePoll::Stopped)));
            } else {
                assert!(matches!(result, Ok(LivePoll::Pending)));
            }
        }
        assert!(matches!(
            r.poll_live_frame(
                || true,
                |_| Ok::<_, ()>(Some(LiveCandidate::<()>::PastCaptureWindow))
            ),
            Ok(LivePoll::Stopped)
        ));
        assert!(matches!(
            r.poll_live_frame::<(), ()>(|| false, |_| panic!("polled after capture stop")),
            Ok(LivePoll::Stopped)
        ));
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["live_view"]["capture_empty_polls"], 0);
        assert_eq!(
            json["live_view"]["capture_source_time_rejected"],
            serde_json::json!({
                "invalid_or_non_increasing": 1,
                "future_vs_qpc": 1,
                "future_vs_qpc_delta_min_100ns": 0,
                "future_vs_qpc_delta_max_100ns": 0,
                "future_vs_qpc_frequency_hz": 10_000_000,
                "before_writer_epoch": 1,
                "expired_age": 1,
                "expired_after_mapping": 1,
                "insufficient_bootstrap_time": 0,
            })
        );
    }

    #[test]
    fn live_intake_counts_short_lead_recovery_only_from_a_successfully_closed_copy() {
        let mut r = report(Mode::ServeView);
        for error in ["copy failed", "CaptureFrame.Close failed"] {
            let result = r.poll_live_frame::<u64, _>(|| true, |_| Err(error));
            assert!(matches!(result, Err(reason) if reason == error));
            assert_eq!(
                r.live_view.as_ref().unwrap().capture_short_lead_recovered,
                0
            );
        }
        assert!(matches!(
            r.poll_live_frame(|| true, |_| Ok::<_, ()>(Some(LiveCandidate::Copied(7)))),
            Ok(LivePoll::Copied(7))
        ));
        assert_eq!(
            r.live_view.as_ref().unwrap().capture_short_lead_recovered,
            0
        );
        assert!(matches!(
            r.poll_live_frame(
                || true,
                |_| Ok::<_, ()>(Some(LiveCandidate::RecoveredShortLead(8)))
            ),
            Ok(LivePoll::Copied(8))
        ));
        let mut json = serde_json::to_value(r.live_view.unwrap()).unwrap();
        assert_eq!(json["capture_short_lead_recovered"], 1);
        assert_eq!(json["capture_source_time_rejected"]["future_vs_qpc"], 0);
        json.as_object_mut()
            .unwrap()
            .remove("capture_short_lead_recovered");
        assert_eq!(
            serde_json::from_value::<LiveView>(json)
                .unwrap()
                .capture_short_lead_recovered,
            0
        );
    }

    #[test]
    fn legacy_source_time_rejection_diagnostics_default_to_null() {
        let legacy = serde_json::json!({
            "invalid_or_non_increasing": 0,
            "future_vs_qpc": 4,
            "before_writer_epoch": 0,
            "expired_age": 0,
            "expired_after_mapping": 0,
        });
        let report: SourceTimeRejections = serde_json::from_value(legacy).unwrap();
        assert_eq!(report.future_vs_qpc, 4);
        let json = serde_json::to_value(report).unwrap();
        for field in [
            "future_vs_qpc_delta_min_100ns",
            "future_vs_qpc_delta_max_100ns",
            "future_vs_qpc_frequency_hz",
        ] {
            assert_eq!(json.get(field), Some(&serde_json::Value::Null));
        }
    }

    fn initialized(report: &mut Report) {
        report.architecture = Stage::succeeded("unit fixture, not a native observation");
        report.runtime = Stage::succeeded("unit fixture");
        report.inventory = Stage::succeeded("unit fixture enumeration (zero entries)");
        report.shutdown = Stage::succeeded("unit fixture");
    }

    #[test]
    fn capture_close_requires_both_and_preserves_a_separate_capture_error() {
        use std::cell::RefCell;

        let failure = |name| Some(String::from(name));
        for (capture, session, pool, expected) in [
            (Ok(42), None, None, Ok(Some(42))),
            (Ok(42), failure("session"), None, Ok(None)),
            (Ok(42), None, failure("pool"), Ok(None)),
            (Ok(42), failure("session"), failure("pool"), Ok(None)),
            (
                Err("capture"),
                failure("session"),
                failure("pool"),
                Err("capture"),
            ),
        ] {
            let calls = RefCell::new(Vec::new());
            let mut errors = Vec::new();
            let result = after_capture_close(
                capture,
                &mut errors,
                || {
                    calls.borrow_mut().push("session");
                    session.clone().map_or(Ok(()), Err)
                },
                || {
                    calls.borrow_mut().push("pool");
                    pool.clone().map_or(Ok(()), Err)
                },
            );
            assert_eq!(calls.into_inner(), ["session", "pool"]);
            assert_eq!(
                errors,
                [session, pool].into_iter().flatten().collect::<Vec<_>>()
            );
            assert_eq!(result, expected);
        }
    }

    #[test]
    fn capture_failed_preserves_deadline_stop_reason_in_json() {
        let mut r = report(Mode::Probe);
        r.stop_reason = Some("capture_deadline_without_frame".into());
        r.capture_failed("no real frames copied before capture deadline".into());
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["stop_reason"], "capture_deadline_without_frame");
        assert_eq!(json["capture"]["status"], "failed");
        assert_eq!(
            json["capture"]["detail"],
            "no real frames copied before capture deadline"
        );
        assert_eq!(json["capture_frames_copied"], 0);

        let mut r = report(Mode::Probe);
        r.capture_failed("capture API error".into());
        assert_eq!(r.stop_reason.as_deref(), Some("capture_error"));
    }

    #[test]
    fn unrun_is_failure() {
        assert_eq!(report(Mode::Probe).exit_code(), 1);
    }

    #[test]
    fn stream_requires_bootstrap_and_verified_retirement_in_both_generations() {
        let mut r = report(Mode::SyntheticStream);
        initialized(&mut r);
        r.encoding = Stage::succeeded("unit fixture, not hardware evidence");
        r.hardware_mfts.push(MftInfo {
            clsid: Some("fixture-clsid".into()),
            friendly_name: None,
            hardware_url: None,
            async_transform: None,
            attribute_errors: Vec::new(),
        });
        r.selected_encoder_clsid = Some("fixture-clsid".into());
        r.encoder_async_runtime = Some(true);
        let frames = STREAM_FRAMES * STREAM_GENERATIONS;
        r.converted_frames = 1;
        r.encoder_input_samples = frames;
        r.need_input_events = frames;
        r.have_output_events = frames;
        r.encoded_samples = frames;
        r.validated_h264_samples = frames;
        r.encoded_bytes = frames * 6;
        r.h264_sample_layout = Some("avcc".into());
        r.h264_sps_bytes = vec![4];
        r.h264_pps_bytes = vec![2];
        r.encoder_drained = true;
        let mut stream = StreamProbe {
            width: fixture::WIDTH as u16,
            height: fixture::HEIGHT as u16,
            generated_frames: frames,
            bootstraps: 1,
            retired_generations: 1,
        };
        r.synthetic_stream = Some(stream);
        assert_eq!(r.exit_code(), 1);
        stream = r.synthetic_stream.take().unwrap();
        stream.bootstraps = STREAM_GENERATIONS;
        r.synthetic_stream = Some(stream);
        assert_eq!(r.exit_code(), 1);
        r.synthetic_stream.as_mut().unwrap().retired_generations = STREAM_GENERATIONS;
        assert_eq!(r.exit_code(), 0);

        // The loopback gate needs its own joined receiver receipt, not just
        // the independently useful hardware-only streaming counters.
        r.mode = Mode::SyntheticVideoLoopback;
        r.encoder_input_samples = STREAM_FRAMES;
        r.have_output_events = STREAM_FRAMES;
        r.encoded_samples = STREAM_FRAMES;
        r.validated_h264_samples = STREAM_FRAMES;
        r.encoded_bytes = STREAM_FRAMES * 6;
        let stream = r.synthetic_stream.as_mut().unwrap();
        stream.generated_frames = STREAM_FRAMES;
        stream.bootstraps = 1;
        stream.retired_generations = 1;
        assert_eq!(r.exit_code(), 1);
        r.typed_loopback = Some(LoopbackProbe {
            received_aus: STREAM_FRAMES,
            received_avcc_bytes: r.encoded_bytes - 1,
        });
        assert_eq!(r.exit_code(), 1);
        r.typed_loopback.as_mut().unwrap().received_avcc_bytes = r.encoded_bytes;
        assert_eq!(r.exit_code(), 0);
        r.cleanup_errors
            .push("listener shutdown: fixture failure".into());
        r.finish_shutdown();
        assert_eq!(
            r.shutdown.detail,
            "loopback probe cleanup unverified; see cleanup_errors"
        );
        assert_eq!(r.exit_code(), 1);
    }

    #[test]
    fn unsupported_platform_is_exit_two() {
        let mut r = report(Mode::Probe);
        r.architecture = Stage::unsupported("unit fixture");
        assert_eq!(r.exit_code(), 2);
    }

    #[test]
    fn inventory_success_does_not_claim_hardware_support() {
        let mut r = report(Mode::InventoryOnly);
        initialized(&mut r);
        assert_eq!(r.exit_code(), 0);
        assert_eq!(r.capture.status, Status::NotRun);
        assert_eq!(r.encoding.status, Status::NotRun);
        assert_eq!(r.encoded_samples, 0);
    }

    #[test]
    fn capture_and_enumeration_cannot_pass_full_probe() {
        let mut r = report(Mode::Probe);
        initialized(&mut r);
        r.capture = Stage::succeeded("unit fixture");
        r.capture_frames_received = 1;
        r.capture_frames_copied = 1;
        r.capture_frames_released = 1;
        r.copy_gpu_completions = 1;
        assert_eq!(r.exit_code(), 1);
        r.encoding = Stage::succeeded("unit fixture");
        assert_eq!(r.exit_code(), 1, "zero output samples must fail");
        r.encoded_samples = 1;
        assert_eq!(
            r.exit_code(),
            1,
            "raw sample count alone is not encode proof"
        );
        complete_encoding_fixture(&mut r);
        assert_eq!(r.exit_code(), 0);
        r.encode_input_source = Some("SYNTHETIC_PROBE_ONLY".into());
        assert_eq!(
            r.exit_code(),
            1,
            "synthetic input cannot pass captured-frame proof"
        );
        r.encode_input_source = Some("captured_monitor".into());
        r.capture_frames_released = 0;
        assert_eq!(r.exit_code(), 1, "unreleased frame must fail");
    }

    fn complete_encoding_fixture(r: &mut Report) {
        r.encoding = Stage::succeeded("synthetic unit state");
        r.encoded_samples = 1;
        r.selected_encoder_clsid = Some("synthetic unit fixture CLSID".into());
        r.encoder_async_runtime = Some(true);
        r.encode_input_source = Some("captured_monitor".into());
        r.converted_frames = 1;
        r.encoder_input_samples = 1;
        r.need_input_events = 1;
        r.have_output_events = 1;
        r.encoded_bytes = 12;
        r.validated_h264_samples = 1;
        r.h264_sample_layout = Some("annex_b".into());
        r.h264_nal_types = vec![5];
        r.h264_sps_bytes = vec![4];
        r.h264_pps_bytes = vec![2];
        r.encoder_drained = true;
    }

    fn complete_probe_fixture() -> Report {
        let mut r = report(Mode::Probe);
        initialized(&mut r);
        r.capture = Stage::succeeded("synthetic unit state");
        r.capture_frames_received = 1;
        r.capture_frames_released = 1;
        r.capture_frames_copied = 1;
        r.copy_gpu_completions = 1;
        complete_encoding_fixture(&mut r);
        assert_eq!(r.exit_code(), 0);
        r
    }

    #[test]
    fn inconsistent_capture_counters_cannot_pass_even_with_output() {
        let mut r = complete_probe_fixture();
        r.copy_gpu_completions = 0;
        assert_eq!(r.exit_code(), 1, "missing GPU completion");
        r.copy_gpu_completions = 1;
        r.capture_frames_received = 2;
        r.capture_frames_released = 2;
        assert_eq!(
            r.exit_code(),
            1,
            "received/released exceeds copied/completed"
        );
    }

    #[test]
    fn cleanup_failure_is_never_success() {
        let mut r = complete_probe_fixture();
        r.cleanup_errors
            .push("unit fixture: encoder shutdown timeout".into());
        assert_eq!(r.exit_code(), 1);
        r.finish_shutdown();
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["encoding"]["status"], "succeeded");
        assert_eq!(json["shutdown"]["status"], "failed");
        assert_eq!(
            json["cleanup_errors"][0],
            "unit fixture: encoder shutdown timeout"
        );
        assert_eq!(r.exit_code(), 1);
    }

    #[test]
    fn json_is_explicit_about_missing_encoding() {
        let r = report(Mode::Probe);
        let value = serde_json::to_value(r).unwrap();
        assert_eq!(value["encoding"]["status"], "not_run");
        assert_eq!(value["encoded_samples"], 0);
        assert_eq!(value["capture_frames_copied"], 0);
    }
}
