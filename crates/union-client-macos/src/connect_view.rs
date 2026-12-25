//! Explicit live CLI entry points. No generated identity, fixture, listener,
//! lease, or non-video feature is reachable from the view command.
use std::{
    fmt::Write,
    path::Path,
    process::ExitCode,
    sync::{
        Arc,
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant as WallInstant},
};

use tokio::{
    sync::watch,
    time::{Instant, sleep_until},
};
use union_client_macos::{
    native::DISCONNECT,
    view_timing::{Intervals, ViewerTiming},
};
use union_core::video::VideoCodec;
use union_net::{
    ClientConnection, Fingerprint, NativeIdentityStore, Role, SessionFailure,
    view_only::{export_local_identity, load_peer},
};

use crate::{
    ConnectMode, ViewOptions, quote,
    window_probe::{self, RestartFailure, ViewReport, decoder_quiescent},
};

fn admission_limit(mode: ConnectMode) -> Duration {
    use union_core::wire::{CONTROL_ADMISSION_SECONDS, FULL_VIEW_SECONDS};
    Duration::from_secs(match mode {
        ConnectMode::View => FULL_VIEW_SECONDS + 15,
        ConnectMode::Control => CONTROL_ADMISSION_SECONDS,
    })
}

fn admitted_deadline(mode: ConnectMode, limit: Instant, now: Instant) -> Result<Instant, String> {
    if now >= limit {
        return Err("view deadline before admission".into());
    }
    Ok(match mode {
        ConnectMode::View => limit,
        ConnectMode::Control => {
            now + Duration::from_secs(union_core::wire::MAX_CONTROL_SECONDS + 15)
        }
    })
}

const DESKTOP_TICK: Duration = Duration::from_secs(5);
const DESKTOP_TIMEOUT: Duration = Duration::from_secs(30);

/// Only the packaged launcher owns this pipe. EOF (including launcher death)
/// or an unrecognized byte requests shutdown. Opted-in audio accepts only
/// local gain/mute bytes. The reader owns no AppKit/decoder state.
pub(crate) struct Desktop<'a> {
    // The monitor owns the only receiver. Both the synchronous veto and
    // pending control writes observe its loss without consuming the signal.
    close: watch::Sender<()>,
    watchdog: &'a mpsc::Sender<WallInstant>,
    next: Instant,
}

impl<'a> Desktop<'a> {
    pub(crate) fn monitor(watchdog: &'a mpsc::Sender<WallInstant>) -> (Self, watch::Receiver<()>) {
        let (close, lifetime) = watch::channel(());
        (
            Self {
                close,
                watchdog,
                next: Instant::now(),
            },
            lifetime,
        )
    }

    fn new(
        watchdog: &'a mpsc::Sender<WallInstant>,
        mut input: impl std::io::Read + Send + 'static,
        audio: Option<Arc<crate::audio::Controls>>,
    ) -> Result<Self, String> {
        let (app, lifetime) = Self::monitor(watchdog);
        thread::Builder::new()
            .name("union-launcher-lifetime".into())
            .spawn(move || {
                let mut byte = [0];
                while input.read_exact(&mut byte).is_ok()
                    && audio.as_ref().is_some_and(|audio| audio.command(byte[0]))
                {}
                drop(lifetime);
            })
            .map_err(|error| format!("start launcher lifetime monitor: {error}"))?;
        Ok(app)
    }

    pub(crate) fn lifetime(&self) -> watch::Sender<()> {
        self.close.clone()
    }

    pub(crate) fn disconnected(&self) -> bool {
        self.close.is_closed()
    }

    pub(crate) fn check(app: Option<&Self>) -> Result<(), String> {
        if app.is_some_and(Self::disconnected) {
            return Err(DISCONNECT.into());
        }
        Ok(())
    }

    pub(crate) async fn closed(app: Option<&Self>) {
        match app {
            Some(app) => app.close.closed().await,
            None => std::future::pending().await,
        }
    }

    pub(crate) fn tick(&mut self, now: Instant, deadline: &mut Instant) -> Result<bool, String> {
        Self::check(Some(self))?;
        if now >= *deadline {
            return Err("desktop progress deadline".into());
        }
        if now < self.next {
            return Ok(false);
        }
        self.next = now + DESKTOP_TICK;
        *deadline = now + DESKTOP_TIMEOUT;
        self.watchdog
            .send(deadline.into_std())
            .map_err(|_| "view watchdog stopped")?;
        Ok(true)
    }
}

const CLEANUP_GRACE: Duration = Duration::from_secs(5);
const WATCHDOG_EXIT: i32 = 124;

pub(crate) fn pair_export(path: &Path) -> Result<(), String> {
    let fingerprint = export_local_identity(Role::Client, path)
        .map_err(|error| format!("export client public certificate: {error}"))?;
    println!("{fingerprint}");
    Ok(())
}

pub(crate) fn run(options: ViewOptions) -> Result<ExitCode, String> {
    let deadline = WallInstant::now() + admission_limit(options.mode);
    // The soft deadline always attempts ordinary teardown. An independent
    // last-resort watchdog also bounds a stuck AppKit/VT or Keychain call.
    // Exit 124 has no successful teardown receipt; no signal/core dump and
    // no attempt to run native cleanup from the wrong thread.
    // Timed trials reset once. The app's main-thread pump must keep
    // advancing to renew a desktop watchdog, independently of input leases.
    // Dropping the sender is the normal completion signal in either phase.
    let (done, completion) = mpsc::channel::<WallInstant>();
    let watchdog = thread::Builder::new()
        .name("union-view-watchdog".into())
        .spawn(move || {
            let mut stop = deadline;
            loop {
                let remaining =
                    (stop + CLEANUP_GRACE).saturating_duration_since(WallInstant::now());
                match completion.recv_timeout(remaining) {
                    Ok(next) => {
                        stop = next;
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {}
                }
                unsafe extern "C" {
                    fn _exit(status: std::ffi::c_int) -> !;
                }
                // SAFETY: macOS SDK unistd.h declares _exit as terminating;
                // its integer status requires no pointers or thread affinity.
                unsafe { _exit(WATCHDOG_EXIT) };
            }
        })
        .map_err(|error| format!("start view watchdog: {error}"))?;

    let result = view(&options, Instant::from_std(deadline), &done).map(|(report, finish)| {
        if !options.json {
            let mode = match options.mode {
                ConnectMode::View => "view only",
                ConnectMode::Control => {
                    "paired control (local writes do not verify Windows delivery)"
                }
            };
            println!(
                "Union {mode} (renderer observations are not proof of distinct displayed frames):"
            );
        }
        println!(
            "{}",
            receipt(&report, finish.as_ref().err().map(String::as_str))
        );
        if finish.is_ok() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    });
    drop(done);
    watchdog.join().map_err(|_| "view watchdog panicked")?;
    result
}

// The app accepts only fixed local diagnostics. A transport error can contain
// arbitrary peer-provided text; keep that detail out of the launcher channel.
fn admission_failure(error: SessionFailure, launched: bool) -> String {
    if !launched {
        return format!("paired admission: {error}");
    }
    let cause = match error {
        SessionFailure::HandshakeTimeout => "handshake_timeout",
        SessionFailure::Handshake(_) => "handshake_failed",
        SessionFailure::Io(_) => "local_socket",
        SessionFailure::Timeout => "welcome_timeout",
        SessionFailure::Rejected(_) | SessionFailure::Authority(_) => "session_rejected",
        SessionFailure::Connection(_) | SessionFailure::EndOfControl => "control_closed",
        _ => "failed",
    };
    format!("paired admission: {cause}")
}

fn view(
    options: &ViewOptions,
    deadline: Instant,
    watchdog: &mpsc::Sender<WallInstant>,
) -> Result<(ViewReport, Result<(), String>), String> {
    let launched = std::env::var_os("UNION_DESKTOP").as_deref() == Some(std::ffi::OsStr::new("1"));
    let audio = options
        .playback
        .map(|(volume, muted)| Arc::new(crate::audio::Controls::new(volume, muted)));
    let desktop = launched
        .then(|| Desktop::new(watchdog, std::io::stdin(), audio.clone()))
        .transpose()?;
    let fingerprint = options
        .pin
        .parse::<Fingerprint>()
        .map_err(|e| e.to_string())?;
    // Confirm the public pin before touching the local credential store. The
    // live command loads an existing identity; only pair-export can create one.
    let host = load_peer(Role::Host, &options.cert, fingerprint)
        .map_err(|error| format!("load pinned host certificate: {error}"))?;
    if Instant::now() >= deadline {
        return Err("view deadline before local identity load".into());
    }
    let identity = NativeIdentityStore::load(Role::Client)
        .map_err(|error| format!("load existing client identity: {error}"))?;
    let driver = live_runtime()?;
    let result = driver.block_on(async {
        let control = tokio::select! {
            biased;
            () = sleep_until(deadline) => return Err("view deadline before admission".into()),
            () = Desktop::closed(desktop.as_ref()) => return Err(DISCONNECT.into()),
            connection = async {
                match options.mode {
                    ConnectMode::View => ClientConnection::connect_view_only(options.host, options.local, &identity, &host).await,
                    ConnectMode::Control => ClientConnection::connect_interactive_with_extensions(
                        options.host, options.local, &identity, &host,
                        union_net::InteractiveExtensions { images: options.images.enabled(), playback_audio: audio.is_some() },
                    ).await,
                }
            } => connection.map_err(|error| admission_failure(error, launched))?,
        };
        drop(identity);
        let deadline = admitted_deadline(options.mode, deadline, Instant::now())?;
        if options.mode == ConnectMode::Control {
            watchdog.send(deadline.into_std()).map_err(|_| "view watchdog stopped")?;
        }
        if launched {
            use std::io::Write;
            let mut out = std::io::stdout().lock();
            writeln!(out, "{{\"event\":\"admitted\"}}").and_then(|()| out.flush())
                .map_err(|e| format!("launcher channel: {e}"))?;
        }
        Ok(window_probe::run_live(control, deadline, options, desktop, audio).await)
    });
    // A blocked decoder cannot be interrupted. On an unsuccessful join, do
    // not let dropping the runtime wait forever; the CLI exits as failed.
    driver.shutdown_timeout(Duration::ZERO);
    result
}

fn live_runtime() -> Result<tokio::runtime::Runtime, String> {
    // Runtime::block_on keeps the !Send control/window future on the caller.
    // Quinn's driver, timers and typed intake progress on the one async worker
    // even during a synchronous AppKit turn. VT uses its own blocking worker.
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .map_err(window_probe::stringify)
}

fn append_intervals(output: &mut String, name: &str, intervals: &Intervals) {
    write!(output, ",\"{name}\":{{\"samples\":{}", intervals.samples).unwrap();
    let mean = intervals
        .total
        .as_micros()
        .checked_div(u128::from(intervals.samples));
    if let Some(mean) = mean {
        write!(
            output,
            ",\"mean_us\":{mean},\"max_us\":{}}}",
            intervals.max.as_micros(),
        )
        .unwrap();
    } else {
        output.push_str(",\"mean_us\":null,\"max_us\":null}");
    }
}

fn append_timing(output: &mut String, timing: &ViewerTiming) {
    write!(
        output,
        concat!(
            ",\"viewer_timing\":{{\"scope\":\"window_lifetime\",\"clock\":\"client_monotonic\",",
            "\"enqueue_cadence\":{{\"completed_seconds\":{},\"peak_frames_in_one_second\":{},",
            "\"longest_run_ge_55_fps_seconds\":{}}},",
            "\"inter_enqueue_over_250ms\":{},\"since_last_enqueue_us\":{},\"final_quic_rtt_us\":{}"
        ),
        timing.enqueue_cadence.completed_seconds,
        timing.enqueue_cadence.peak_frames_in_one_second,
        timing.enqueue_cadence.longest_run_ge_55_fps_seconds,
        timing.inter_enqueue_over_250ms,
        timing
            .since_last_enqueue
            .map_or_else(|| "null".into(), |age| age.as_micros().to_string()),
        timing
            .final_quic_rtt
            .map_or_else(|| "null".into(), |rtt| rtt.as_micros().to_string()),
    )
    .unwrap();
    for (name, intervals) in [
        ("inter_enqueue", &timing.inter_enqueue),
        ("receive_to_submit", &timing.receive_to_submit),
        ("submit_to_decode", &timing.submit_to_decode),
        ("decode_to_enqueue", &timing.decode_to_enqueue),
    ] {
        append_intervals(output, name, intervals);
    }
    write!(
        output,
        ",\"drawable_misses\":{},\"by_display_mode\":{{",
        timing.drawable_misses
    )
    .unwrap();
    let mut separator = "";
    for (name, mode) in ["fit", "pixel_perfect", "sharper_fit"]
        .into_iter()
        .zip(&timing.by_display_mode)
    {
        if mode.enqueued == 0 {
            continue;
        }
        write!(
            output,
            "{separator}\"{name}\":{{\"enqueued\":{},\"receive_to_enqueue_over_33ms\":{}",
            mode.enqueued, mode.receive_to_enqueue_over_33ms,
        )
        .unwrap();
        append_intervals(output, "receive_to_enqueue", &mode.receive_to_enqueue);
        if mode.receive_to_observation.samples != 0 {
            append_intervals(
                output,
                "receive_to_observation",
                &mode.receive_to_observation,
            );
        }
        append_intervals(output, "decode_to_enqueue", &mode.decode_to_enqueue);
        if let Some(limit) = mode.receipt_delays.p95_upper_ms() {
            write!(output, ",\"receive_to_enqueue_p95_upper_ms\":{limit}").unwrap();
        }
        output.push('}');
        separator = ",";
    }
    output.push_str("}}");
}

// Classify the first local observation only, never text embedded in a
// transport error. These labels identify a stage, not the remote root cause.
fn failure_stage(report: &ViewReport, error: &str) -> &'static str {
    if report.cleanup_failed {
        "shutdown"
    } else if let Some(failure) = report.restart_failure {
        match failure {
            RestartFailure::Reset => "restart_reset",
            RestartFailure::Notice => "restart_notice",
            RestartFailure::Retirement => "restart_retirement",
            RestartFailure::Flush => "restart_flush",
            RestartFailure::Accept => "restart_accept",
            RestartFailure::Handoff => "restart_handoff",
            RestartFailure::DecoderStart => "restart_decoder",
            RestartFailure::BeforeFirstEnqueue => "restart_no_picture",
            RestartFailure::Deadline => "restart_timeout",
        }
    } else if error.starts_with("decoder teardown")
        || error.starts_with("decoder: decoder teardown:")
        || error.starts_with("window shutdown:")
    {
        "shutdown"
    } else if error.starts_with("decoder: typed video receive:")
        || error.starts_with("video lane")
        || error.starts_with("unexpected final lane")
        || error.starts_with("typed lane")
    {
        "video"
    } else if error.starts_with("decoder") {
        "decoder"
    } else if error.starts_with("native image sample")
        || error.starts_with("renderer ")
        || error.starts_with("presentation ")
    {
        "renderer"
    } else if error.starts_with("paired input:")
        || error.starts_with("invalid hover")
        || error.starts_with("invalid native input")
        || error.starts_with("invalid image entry")
    {
        "input"
    } else if error.starts_with("control closed")
        || error.starts_with("client control")
        || error.starts_with("unexpected control")
    {
        "control"
    } else if error.starts_with("AppKit ")
        || error.starts_with("view window")
        || error.starts_with("input window")
    {
        "window"
    } else if matches!(
        error,
        "paired view session deadline"
            | "view deadline awaiting typed video lane"
            | "deadline awaiting host view confirmation after decode drain"
    ) {
        "timeout"
    } else {
        "other"
    }
}

fn receipt(report: &ViewReport, error: Option<&str>) -> String {
    let d = report.decode.unwrap_or_default();
    let n = d.native;
    let codec =
        |value: Option<VideoCodec>| value.map_or_else(|| "null".into(), |c| quote(c.name()));
    let host = |value: fn(union_core::wire::ViewFinished) -> u64| {
        report
            .host_finished
            .map_or_else(|| "null".into(), |finish| value(finish).to_string())
    };
    let measured = |count: usize| {
        report
            .decode
            .map_or_else(|| "null".into(), |_| count.to_string())
    };
    let mut recovery = String::new();
    append_timing(&mut recovery, &report.timing);
    let mode = if let Some(control) = report.control {
        write!(recovery, ",\"image_clipboard_requested\":{},\"file_clipboard_requested\":{},\"playback_audio_requested\":{}",
            report.image_clipboard_requested, report.file_clipboard_requested, report.playback_audio_requested).unwrap();
        if let Some(stats) = report.clipboard {
            write!(recovery,
                ",\"clipboard\":{{\"paired\":{},\"failed\":{},\"sent\":{},\"received\":{},\"rejected\":{}}}",
                stats.paired, stats.failed, stats.sent, stats.received, stats.rejected).unwrap();
        }
        write!(
            recovery,
            concat!(
                ",\"hover_entries\":{},\"entries_with_prior_app\":{},\"leases_acquired\":{},",
                "\"input_frames_written\":{},\"clean_exits\":{},\"settled_exits\":{},",
                "\"hover_resume_requests\":{},",
                "\"restart_hover_waits\":{},\"restart_hover_resumes\":{},",
                "\"desktop_pauses\":{},\"hover_wait_vetoes\":{},\"acquire_timeouts\":{},",
                "\"return_requests\":{},\"return_grants\":{},\"return_written\":{},",
                "\"desktop_reveals\":{},\"max_reveal_wait_ms\":{},",
                "\"key_window_losses\":{},\"picture_waits\":{},",
                "\"host_releases\":{},\"picture_refusals\":{},\"hover_resume_grants\":{},",
                "\"restore_attempts\":{},\"restore_requests_accepted\":{},",
                "\"foreground_verified\":false,\"windows_delivery_verified\":false"
            ),
            control.entries,
            control.with_prior,
            control.acquired,
            control.written,
            control.exits,
            control.settled,
            control.hover_resume_requests,
            control.restart_hover_waits,
            control.restart_hover_resumes,
            control.desktop_pauses,
            control.hover_wait_vetoes,
            control.acquire_timeouts,
            control.return_requests,
            control.return_grants,
            control.return_written,
            control.desktop_reveals,
            control.max_reveal_wait_ms,
            control.key_window_losses,
            control.picture_waits,
            control.host_releases,
            control.picture_refusals,
            control.hover_resume_grants,
            control.attempted,
            control.accepted,
        )
        .unwrap();
        "connect_control"
    } else {
        "connect_view"
    };
    // The final window snapshot includes an enqueue even if the same
    // AppKit turn closed before the scheduler could acknowledge it.
    let mut remaining = report.present.enqueued;
    let mut enqueued = report.recoveries.each_ref().map(|_| false);
    for (index, retired) in report.recoveries.iter().flatten().enumerate() {
        if !retired.notice_verified || !retired.successor_lane_accepted {
            break;
        }
        let Some(left) = remaining.checked_sub(retired.retired_enqueued) else {
            break;
        };
        remaining = left;
        // Once the next retirement exists, it alone knows how many images
        // belonged to this successor. A later lane cannot supply its first.
        enqueued[index] = report
            .recoveries
            .get(index + 1)
            .and_then(Option::as_ref)
            .map_or(remaining > 0, |next| next.retired_enqueued > 0);
    }
    let restarts = enqueued.iter().filter(|&&first| first).count();
    write!(recovery, ",\"video_restarts\":{restarts}").unwrap();
    for (index, r) in report.recoveries.iter().enumerate() {
        let Some(r) = r else { break };
        let generation = union_core::session::INITIAL_GENERATION + index as u64;
        let retired = |value: fn(union_client_macos::stream::StreamReport) -> usize| {
            r.retired
                .map_or_else(|| "null".into(), |d| value(d).to_string())
        };
        write!(recovery, concat!(
            ",\"{}video_recovery\":{{\"retired_generation\":{},\"verified_successor_generation\":{},",
            "\"retired_codec\":{},\"retired_reset_observed\":{},\"retired_frames_received\":{},\"retired_submitted\":{},",
            "\"retired_decoded\":{},\"retired_decoded_idrs\":{},\"retired_enqueued\":{},\"retired_replaced_completed_images\":{},",
            "\"retired_decoded_ahead_of_enqueue\":{},\"retired_decoder_quiescent\":{},\"renderer_flushed\":{},",
            "\"successor_lane_accepted\":{},\"successor_first_enqueued\":{},",
            "\"renderer_total_enqueued\":{},\"renderer_observations_scope\":\"window_lifetime\",",
            "\"gap_to_first_successor_enqueue_ms\":{},\"uninterrupted_playback\":false}}"
        ),
            if index == 0 { "" } else { "second_" },
            generation,
            if r.notice_verified { (generation + 1).to_string() } else { "null".into() },
            codec(r.retired.and_then(|lane| lane.codec)),
            r.reset_observed,
            retired(|d| d.received),
            retired(|d| d.submitted),
            retired(|d| d.native.decoded),
            retired(|d| d.keyframes),
            r.retired_enqueued,
            retired(|d| d.replaced_images),
            retired(|d| d.decoded_ahead_of_enqueue),
            r.retired_quiescent,
            r.renderer_flushed,
            r.successor_lane_accepted,
            enqueued[index],
            report.present.enqueued,
            r.gap.map_or_else(|| "null".into(), |gap| gap.as_millis().to_string()),
        ).unwrap();
    }
    format!(
        concat!(
            "{{\"ok\":{},\"mode\":\"{}\",\"error\":{},\"failure_stage\":{},\"admitted_session_elapsed_ms\":{},",
            "\"host_requested_seconds\":{},\"host_capture_elapsed_us\":{},\"host_frames_published\":{},",
            "\"frames_received\":{},\"submitted\":{},\"decoded\":{},\"replaced_completed_images\":{},\"enqueued\":{},",
            "\"window_enqueued\":{},\"decoded_idrs\":{},\"decoded_ahead_of_enqueue\":{},",
            "\"renderer_backpressure\":{},\"displayed_image_observations\":{},\"renderer_consumed_frames\":null,",
            "\"codec\":{},\"hardware_required\":true,\"hardware_verified\":{},\"software_fallback\":false,",
            "\"callbacks\":{},\"callback_errors\":{},\"callback_panics\":{},\"queue_overflow\":{},\"callback_after_close\":{},",
            "\"retained_images\":{},\"released_images\":{},\"owned_image_balance_verified\":{},",
            "\"decoder_report_available\":{},\"final_drain_ok\":{},\"invalidation_completed\":{},\"shutdown_quiescent\":{},",
            "\"typed_eof_observed\":{},\"clean_eof\":{},\"decoder_joined\":{},\"window_disposed\":{},\"local_endpoint_idle\":{},",
            "\"transport_timeout\":{},",
            "\"presentation_verified\":false,\"photons_verified\":false{}}}"
        ),
        error.is_none(),
        mode,
        error.map_or_else(|| "null".into(), quote),
        error.map_or_else(
            || "null".into(),
            |error| quote(failure_stage(report, error))
        ),
        report.elapsed.as_millis(),
        host(|v| v.requested_seconds),
        host(|v| v.capture_elapsed_us),
        host(|v| v.frames_published),
        measured(d.received),
        measured(d.submitted),
        measured(n.decoded),
        measured(d.replaced_images),
        report
            .final_enqueued()
            .map_or_else(|| "null".into(), |n| n.to_string()),
        report.present.enqueued,
        measured(d.keyframes),
        measured(d.decoded_ahead_of_enqueue),
        report.present.renderer_backpressure,
        report.present.displayed_image_observations,
        codec(d.codec),
        n.hardware_verified,
        measured(n.callbacks),
        measured(n.callback_errors),
        measured(n.callback_panics),
        measured(n.queue_overflow),
        measured(n.callback_after_close),
        measured(n.retained),
        measured(n.released),
        report.decoder_joined && n.invalidation_completed && n.retained == n.released,
        report.decode.is_some(),
        n.final_drain_ok,
        n.invalidation_completed,
        report.decoder_joined && decoder_quiescent(&d),
        report.eof_observed_at.is_some(),
        d.clean_eof,
        report.decoder_joined,
        report.window_disposed,
        report.endpoint_idle,
        report.transport_timeout && !report.cleanup_failed,
        recovery,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::window_probe::RecoveryReport;
    use union_client_macos::stream::StreamReport;

    #[test]
    fn launcher_distinguishes_first_flight_from_welcome_and_redacts_details() {
        assert_eq!(
            admission_failure(SessionFailure::HandshakeTimeout, true),
            "paired admission: handshake_timeout"
        );
        assert_eq!(
            admission_failure(SessionFailure::Timeout, true),
            "paired admission: welcome_timeout"
        );
        let error = SessionFailure::Io(std::io::Error::other("private details"));
        assert_eq!(
            admission_failure(error, true),
            "paired admission: local_socket"
        );
        assert_eq!(
            admission_failure(SessionFailure::Timeout, false),
            "paired admission: session operation deadline"
        );
    }

    #[tokio::test]
    async fn launcher_close_and_explicit_stop_are_both_terminal() {
        let (tx, _) = mpsc::channel();
        for bytes in [&b""[..], &b"x"[..]] {
            let app = Desktop::new(&tx, bytes, None).unwrap();
            tokio::time::timeout(Duration::from_secs(2), Desktop::closed(Some(&app)))
                .await
                .unwrap();
            assert!(app.disconnected(), "shutdown must stay latched");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn desktop_pump_renews_beyond_trial_but_never_past_a_stall_or_close() {
        let (tx, rx) = mpsc::channel();
        let start = Instant::now();
        let (mut desktop, lifetime) = Desktop::monitor(&tx);
        let mut deadline = start + DESKTOP_TIMEOUT;
        for n in 0..=8 * 60 * 60 / DESKTOP_TICK.as_secs() as u32 {
            let at = start + DESKTOP_TICK * n;
            assert!(desktop.tick(at, &mut deadline).unwrap());
            assert_eq!(rx.try_recv().unwrap(), (at + DESKTOP_TIMEOUT).into_std());
            assert!(!desktop.tick(at, &mut deadline).unwrap());
        }
        assert!(desktop.tick(deadline, &mut deadline).is_err());
        drop(lifetime);
        assert_eq!(
            desktop.tick(deadline, &mut deadline).unwrap_err(),
            DISCONNECT
        );
    }

    #[test]
    fn late_control_admission_preserves_the_full_capture_window() {
        let start = Instant::now();
        let mode = ConnectMode::Control;
        let limit = start + admission_limit(mode);
        let admitted = start + Duration::from_secs(119);
        let end = admitted_deadline(mode, limit, admitted).unwrap();
        assert!(end > admitted + Duration::from_secs(720));
        assert!(admitted_deadline(mode, limit, start + Duration::from_secs(120)).is_err());
        let view = start + admission_limit(ConnectMode::View);
        assert_eq!(
            admitted_deadline(ConnectMode::View, view, start + Duration::from_secs(20)).unwrap(),
            view
        );
    }

    #[test]
    fn live_driver_progresses_during_a_synchronous_main_thread_turn() {
        let driver = live_runtime().unwrap();
        let owner = thread::current().id();
        driver.block_on(async {
            let (tx, rx) = mpsc::sync_channel(1);
            let worker = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(1)).await;
                tx.send(thread::current().id()).unwrap();
            });
            let driver_thread = rx
                .recv_timeout(Duration::from_secs(2))
                .expect("runtime stalled with the main-thread scheduler");
            assert_ne!(driver_thread, owner);
            worker.await.unwrap();
            assert_eq!(thread::current().id(), owner);
        });
    }

    #[test]
    fn control_receipt_separates_local_writes_from_delivery_and_activation() {
        let mut report = ViewReport::default();
        let view = receipt(&report, None);
        assert!(view.contains("\"mode\":\"connect_view\""));
        assert!(!view.contains("input_frames_written"));
        assert!(!view.contains("\"clipboard\""));
        report.control = Some(union_client_macos::native::HandoffReport {
            acquired: 1,
            written: 4,
            accepted: 1,
            hover_resume_requests: 3,
            restart_hover_waits: 2,
            restart_hover_resumes: 1,
            desktop_pauses: 1,
            return_requests: 2,
            return_grants: 1,
            return_written: 3,
            desktop_reveals: 1,
            max_reveal_wait_ms: 18,
            hover_wait_vetoes: 2,
            acquire_timeouts: 3,
            key_window_losses: 4,
            picture_waits: 5,
            host_releases: 2,
            picture_refusals: 1,
            hover_resume_grants: 1,
            ..Default::default()
        });
        assert!(!receipt(&report, None).contains("\"clipboard\""));
        report.clipboard = Some(union_net::text::TextStats {
            paired: true,
            failed: false,
            sent: 4,
            received: 3,
            rejected: 1,
        });
        let control = receipt(&report, Some("decoder failed"));
        assert!(control.contains("\"ok\":false,\"mode\":\"connect_control\""));
        assert!(control.contains(
            r#""clipboard":{"paired":true,"failed":false,"sent":4,"received":3,"rejected":1}"#
        ));
        assert!(control.contains("\"leases_acquired\":1,\"input_frames_written\":4"));
        assert!(control.contains("\"return_requests\":2,\"return_grants\":1,\"return_written\":3"));
        assert!(control.contains("\"desktop_reveals\":1,\"max_reveal_wait_ms\":18"));
        assert!(control.contains("\"restore_requests_accepted\":1,\"foreground_verified\":false"));
        assert!(control.contains("\"windows_delivery_verified\":false"));
        assert!(control.contains("\"hover_resume_requests\":3,"));
        assert!(control.contains("\"key_window_losses\":4,\"picture_waits\":5,"));
        assert!(
            control
                .contains("\"host_releases\":2,\"picture_refusals\":1,\"hover_resume_grants\":1,")
        );
        assert!(control.contains("\"restart_hover_waits\":2,\"restart_hover_resumes\":1,"));
        assert!(
            control
                .contains("\"desktop_pauses\":1,\"hover_wait_vetoes\":2,\"acquire_timeouts\":3,")
        );
    }

    #[test]
    fn failed_view_keeps_completed_enqueue_cadence_but_not_the_final_burst() {
        let mut report = ViewReport::default();
        let start = WallInstant::now();
        for i in 0..120 {
            report
                .timing
                .enqueue_cadence
                .record(start + Duration::from_millis(i * 17));
        }
        let failed = receipt(&report, Some("window closed"));
        assert!(failed.contains(concat!(
            "\"enqueue_cadence\":{\"completed_seconds\":2,\"peak_frames_in_one_second\":59,",
            "\"longest_run_ge_55_fps_seconds\":2}"
        )));
    }

    #[test]
    fn receipt_reports_only_used_modes_with_local_enqueue_delays() {
        let mut report = ViewReport::default();
        let ms = Duration::from_millis;
        let [fit, _, sharp] = &mut report.timing.by_display_mode;
        fit.enqueued = 1;
        fit.receive_to_enqueue = Intervals {
            samples: 1,
            total: ms(9),
            max: ms(9),
        };
        sharp.enqueued = 2;
        sharp.receive_to_enqueue = Intervals {
            samples: 2,
            total: ms(43),
            max: ms(34),
        };
        sharp.decode_to_enqueue = Intervals {
            samples: 2,
            total: ms(8),
            max: ms(6),
        };
        sharp.receive_to_enqueue_over_33ms = 1;
        sharp.receipt_delays.record(ms(9));
        sharp.receipt_delays.record(ms(34));
        let json = receipt(&report, None);
        assert!(json.contains(concat!(
            "\"by_display_mode\":{\"fit\":{\"enqueued\":1,\"receive_to_enqueue_over_33ms\":0,",
            "\"receive_to_enqueue\":{\"samples\":1,\"mean_us\":9000,\"max_us\":9000},",
            "\"decode_to_enqueue\":{\"samples\":0,\"mean_us\":null,\"max_us\":null}},",
            "\"sharper_fit\":{\"enqueued\":2,\"receive_to_enqueue_over_33ms\":1,",
            "\"receive_to_enqueue\":{\"samples\":2,\"mean_us\":21500,\"max_us\":34000},",
            "\"decode_to_enqueue\":{\"samples\":2,\"mean_us\":4000,\"max_us\":6000},",
            "\"receive_to_enqueue_p95_upper_ms\":40}}"
        )));
    }

    #[test]
    fn failed_receipt_identifies_the_observation_without_trusting_peer_detail() {
        let report = ViewReport::default();
        for (error, stage) in [
            (
                "control closed or failed before host view confirmation: decoder: malicious",
                "control",
            ),
            (
                "decoder: typed video receive: logical video record read deadline",
                "video",
            ),
            ("native image sample enqueue failed: -3", "renderer"),
            (
                "paired input: local input eligibility vetoed the write",
                "input",
            ),
            ("decoder: callback error", "decoder"),
            ("paired view session deadline", "timeout"),
            (
                "view window closed or no longer visible; trial incomplete",
                "window",
            ),
            ("AppKit title bar video layer binding failed", "window"),
            (
                "control closed: AppKit title bar video layer binding failed",
                "control",
            ),
            ("decoder teardown did not establish quiescence", "shutdown"),
            ("decoder: decoder teardown: unexpected output", "shutdown"),
            ("window shutdown: OSStatus -4", "shutdown"),
            (
                "control closed or failed before host view confirmation: connection lost; cleanup: fake",
                "control",
            ),
            ("unknown: peer supplied deadline; cleanup: fake", "other"),
        ] {
            assert!(
                receipt(&report, Some(error)).contains(&format!("\"failure_stage\":\"{stage}\""))
            );
        }
        assert!(receipt(&report, None).contains("\"failure_stage\":null"));
        let mut failed = report;
        failed.cleanup_failed = true;
        for error in [
            "paired input: failed",
            "AppKit title bar video layer binding failed",
        ] {
            assert!(receipt(&failed, Some(error)).contains("\"failure_stage\":\"shutdown\""));
        }
    }

    #[test]
    fn failed_restart_keeps_the_primary_operation_and_shutdown_priority() {
        let mut report = ViewReport::default();
        report.recoveries[0] = Some(RecoveryReport {
            notice_verified: true,
            retired_quiescent: true,
            renderer_flushed: true,
            ..Default::default()
        });
        for (error, stage) in [
            ("control closed; cleanup: video lane failed", "control"),
            ("paired input: lost connection", "input"),
            ("AppKit event pump failed", "window"),
            ("decoder: typed video receive: closed", "video"),
        ] {
            assert_eq!(failure_stage(&report, error), stage);
        }
        report.restart_failure = Some(RestartFailure::Accept);
        let failed = receipt(&report, Some("AppKit title bar exception; cleanup: fake"));
        assert!(failed.contains("\"failure_stage\":\"restart_accept\""));
        assert!(failed.contains("\"video_restarts\":0,"));
        report.cleanup_failed = true;
        assert_eq!(failure_stage(&report, "accept failed"), "shutdown");
    }

    #[test]
    fn failed_view_reports_partial_window_timing_without_inventing_samples() {
        let mut report = ViewReport::default();
        let empty = receipt(&report, Some("window unavailable"));
        assert!(empty.contains("\"codec\":null"));
        assert!(empty.contains("\"decoded_idrs\":null"));
        assert!(empty.contains("\"since_last_enqueue_us\":null"));
        assert!(
            empty.contains("\"inter_enqueue\":{\"samples\":0,\"mean_us\":null,\"max_us\":null}")
        );

        report.present.enqueued = 2;
        report.timing.inter_enqueue = Intervals {
            samples: 1,
            total: Duration::from_secs(3),
            max: Duration::from_secs(3),
        };
        report.timing.inter_enqueue_over_250ms = 1;
        report.timing.decode_to_enqueue = Intervals {
            samples: 2,
            total: Duration::from_micros(350),
            max: Duration::from_micros(300),
        };
        report.timing.since_last_enqueue = Some(Duration::from_secs(180));
        report.timing.final_quic_rtt = Some(Duration::from_millis(7));
        let partial = receipt(&report, Some("window closed"));
        assert!(partial.contains("\"ok\":false"));
        assert!(partial.contains("\"frames_received\":null"));
        assert!(partial.contains("\"final_quic_rtt_us\":7000"));
        assert!(
            partial.contains("\"inter_enqueue_over_250ms\":1,\"since_last_enqueue_us\":180000000")
        );
        assert!(
            partial.contains(
                "\"inter_enqueue\":{\"samples\":1,\"mean_us\":3000000,\"max_us\":3000000}"
            )
        );
        assert!(
            partial
                .contains("\"decode_to_enqueue\":{\"samples\":2,\"mean_us\":175,\"max_us\":300}")
        );
    }

    #[test]
    fn final_lane_does_not_credit_a_reset_before_first_successor_enqueue() {
        let mut report = ViewReport::default();
        report.present.enqueued = 722;
        for (slot, count) in report.recoveries.iter_mut().zip([720, 0]) {
            *slot = Some(RecoveryReport {
                notice_verified: true,
                successor_lane_accepted: true,
                retired_enqueued: count,
                ..Default::default()
            });
        }
        let json = receipt(&report, None);
        let (first, second) = json.split_once("\"second_video_recovery\":").unwrap();
        assert!(first.contains("\"video_restarts\":1,"));
        assert!(first.contains("\"successor_first_enqueued\":false"));
        assert!(second.contains("\"successor_first_enqueued\":true"));
    }

    #[test]
    fn receipt_separates_each_retired_lane_from_final_decode_and_window_totals() {
        let mut report = ViewReport::default();
        report.present.enqueued = 63;
        report.decode = Some(StreamReport {
            codec: Some(VideoCodec::Hevc),
            received: 2,
            keyframes: 1,
            decoded_ahead_of_enqueue: 1,
            ..Default::default()
        });
        assert!(!receipt(&report, None).contains("video_recovery"));
        report.recoveries[0] = Some(RecoveryReport {
            notice_verified: true,
            successor_lane_accepted: true,
            retired_enqueued: 1,
            gap: Some(Duration::from_millis(218)),
            ..Default::default()
        });
        let once = receipt(&report, None);
        assert!(once.contains("\"enqueued\":62,"));
        assert!(!once.contains("second_video_recovery"));
        report.recoveries[1] = Some(RecoveryReport {
            reset_observed: true,
            retired: Some(StreamReport {
                codec: Some(VideoCodec::Hevc),
                received: 61,
                keyframes: 2,
                decoded_ahead_of_enqueue: 9,
                replaced_images: 1,
                ..Default::default()
            }),
            retired_enqueued: 60,
            ..Default::default()
        });
        let awaiting = receipt(&report, Some("missing notice"));
        assert!(awaiting.contains("\"video_restarts\":1,"));
        assert!(
            awaiting.contains("\"retired_generation\":2,\"verified_successor_generation\":null")
        );
        let second = report.recoveries[1].as_mut().unwrap();
        second.notice_verified = true;
        let before_accept = receipt(&report, Some("control closed"));
        assert!(before_accept.contains("\"video_restarts\":1,"));
        assert!(
            before_accept
                .contains("\"successor_lane_accepted\":false,\"successor_first_enqueued\":false")
        );
        report.recoveries[1]
            .as_mut()
            .unwrap()
            .successor_lane_accepted = true;
        report.present.enqueued = 61;
        let waiting_for_picture = receipt(&report, Some("no successor picture"));
        assert!(waiting_for_picture.contains("\"video_restarts\":1,"));
        assert!(
            waiting_for_picture
                .contains("\"successor_lane_accepted\":true,\"successor_first_enqueued\":false")
        );
        report.present.enqueued = 62;
        let interrupted = receipt(&report, Some("desktop disconnect requested"));
        assert!(interrupted.contains("\"video_restarts\":2,"));
        assert!(
            interrupted
                .split_once("\"second_video_recovery\":")
                .unwrap()
                .1
                .contains("\"successor_first_enqueued\":true")
        );
        report.present.enqueued = 63;
        report.recoveries[1].as_mut().unwrap().gap = Some(Duration::from_millis(111));
        let twice = receipt(&report, None);
        assert!(twice.contains("\"video_restarts\":2,"));
        let (final_lane, transitions) = twice.split_once("\"video_recovery\":").unwrap();
        let (first, second) = transitions
            .split_once("\"second_video_recovery\":")
            .unwrap();
        assert!(final_lane.contains("\"codec\":\"hevc\""));
        assert!(first.contains("\"retired_codec\":null"));
        assert!(second.contains("\"retired_codec\":\"hevc\""));
        assert!(final_lane.contains("\"decoded_idrs\":1,\"decoded_ahead_of_enqueue\":1,"));
        assert!(first.contains("\"retired_decoded_idrs\":null,"));
        assert!(second.contains("\"retired_decoded_idrs\":2,"));
        assert!(first.contains("\"retired_decoded_ahead_of_enqueue\":null,"));
        assert!(second.contains("\"retired_decoded_ahead_of_enqueue\":9,"));
        assert!(final_lane.contains("\"frames_received\":2,"));
        assert!(final_lane.contains("\"enqueued\":2,"));
        assert!(final_lane.contains("\"window_enqueued\":63,"));
        assert!(first.contains("\"retired_generation\":1,\"verified_successor_generation\":2,"));
        assert!(first.contains("\"retired_enqueued\":1,"));
        assert!(first.contains("\"gap_to_first_successor_enqueue_ms\":218,"));
        assert!(second.contains("\"retired_generation\":2,\"verified_successor_generation\":3,"));
        assert!(second.contains("\"retired_frames_received\":61,"));
        assert!(second.contains("\"retired_enqueued\":60,"));
        assert!(second.contains("\"retired_replaced_completed_images\":1,"));
        assert!(first.contains("\"retired_replaced_completed_images\":null,"));
        assert!(second.contains("\"gap_to_first_successor_enqueue_ms\":111,"));
        assert!(second.contains("\"renderer_total_enqueued\":63,"));
    }
}
