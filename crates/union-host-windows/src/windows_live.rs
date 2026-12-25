//! Opt-in selected-monitor prototype. The worker's main thread owns COM/MF
//! and WGC; the separate, joined runtime continuously drives B2 control.
use super::{
    Activations, CaptureSource,
    encoder::{
        stream_encoder::{ClosedEncoder, EncoderEvidence, HardwareEncoder, measure_output},
        try_map_capture,
    },
    evidence, unexpected, with_media,
};
#[cfg(target_arch = "aarch64")]
use crate::host_lifecycle::windows_desktop::native as desktop;
use crate::{
    cli::{Access, ViewArgs},
    report::{
        BootstrapTiming, DesktopBoundary, GPU_CONVERSION, InputReport, LiveCandidate, LivePoll,
        LiveView, RecoveryStage, Report, Stage, Status,
        live_boundary::{
            Admission, CaptureRejection, CaptureWindow, DequeuedFrame, EncodeFailure,
            EncoderAdmission, FrameFailure, LaneDriver, Permit, PublishError, PublishTiming,
            Recovery, RetiredRecovery, SourceEpoch, SourceTimeRejection, cancel_failed_lane,
            check_host_status, check_successor_scope,
            live_input::{InputWindow, Preparation},
        },
        live_prefetch::Prefetch,
        live_timing::{CapturePace, CapturePlan, QuietAction, SubmittedExpiry},
    },
    supervisor::admission_seconds,
};
use std::{
    cell::Cell,
    fmt::Display,
    future::Future,
    time::{Duration, Instant},
};
use tokio::{
    sync::oneshot,
    time::{Instant as AsyncInstant, sleep_until},
};
use union_core::{
    session::INITIAL_GENERATION,
    video::{FRAME_AGE_LIMIT_US, VideoCodec},
    wire::{SessionId, ViewFinished},
};
use union_host_windows::writer::ProducerWriter;
use union_net::{
    DataKind, DataStreams, DataWriter, HostControl, ListenerBindError, NativeIdentityStore, Role,
    SessionFailure, SessionListener, VideoClock, view_only,
};
use windows::{
    Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
    core::Error,
};

const STARTUP: Duration = Duration::from_secs(3);
const DRAIN: Duration = Duration::from_secs(2);
const FIN: Duration = Duration::from_secs(2);
const TERMINAL_WRITE: Duration = Duration::from_secs(2);
const PEER_CLOSE: Duration = Duration::from_secs(2);
const FRAME_AGE: Duration = Duration::from_micros(FRAME_AGE_LIMIT_US);
const POLL: Duration = Duration::from_millis(4);

type Result<T> = std::result::Result<T, String>;

fn view(report: &mut Report) -> &mut LiveView {
    report.live_view.as_mut().expect("live mode report")
}

pub(super) fn run(args: &ViewArgs, report: &mut Report) {
    let mut measurements = EncoderEvidence::default();
    let result = supervise_session(args, report, &mut measurements);
    view(report).timing.finish();
    view(report).dropped_unsubmitted = report
        .capture_frames_received
        .saturating_sub(measurements.submitted);
    report.selected_encoder_clsid = measurements.clsid;
    report.encoder_async_runtime = measurements.async_runtime;
    view(report).encoder_camera_record_verified = measurements.camera_record_verified;
    view(report).verified_encoder_fps = measurements.verified_rate;
    view(report).verified_bitrate_bps = measurements.verified_bitrate_bps;
    report.encoder_input_samples = measurements.submitted;
    report.need_input_events = measurements.need_input;
    report.have_output_events = measurements.have_output;
    // The control worker and encoder can add cleanup evidence beyond the
    // scoped COM/MF teardown. Keep the final native shutdown status honest.
    if !report.cleanup_errors.is_empty() {
        report.finish_shutdown();
    }
    let boundary = if result.is_err() {
        report.verified_desktop_boundary()
    } else {
        None
    };
    view(report).desktop_boundary = boundary;
    report.stop_reason = Some(
        match result {
            Ok(()) if args.seconds.is_none() => "desktop_disconnected",
            Ok(()) => "live_view_complete",
            Err(error) => {
                view(report).transfer = Stage::failed(error);
                if boundary.is_some() {
                    "desktop_retryable_boundary"
                } else {
                    "live_view_incomplete"
                }
            }
        }
        .into(),
    );
}

fn supervise_session(
    args: &ViewArgs,
    report: &mut Report,
    measurements: &mut EncoderEvidence,
) -> Result<()> {
    if args.access == Access::Control {
        use windows::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
        };
        // SAFETY: the capture worker owns this thread until process exit.
        // Enumerate physical pixels, not DPI-virtualized monitor coordinates.
        // Only NULL is failure; -1 denotes a valid previous unaware context.
        if unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
            .0
            .is_null()
        {
            return Err("cannot establish physical capture coordinates".into());
        }
    }
    let native_runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|error| evidence("native writer runtime", error))?;
    let (ready, wait_ready) = oneshot::channel();
    let (finished, wait_finished) = oneshot::channel();
    let mut live = if args.seconds.is_none() {
        Admission::desktop()
    } else {
        Admission::new()
    };
    if args.access == Access::Control
        && (args.clipboard.enabled() || args.images.enabled() || args.files.enabled())
    {
        live.enable_clipboard();
    }
    let accept = Instant::now() + Duration::from_secs(admission_seconds(args.access));
    let outer = accept
        + STARTUP
        + Duration::from_secs(args.seconds.unwrap_or(0))
        + FRAME_AGE
        + DRAIN
        + FIN
        + TERMINAL_WRITE
        + PEER_CLOSE;
    let mut summary = ControlSummary::default();
    let (native, network) = std::thread::scope(|scope| {
        let authority = &live;
        let network_summary = &mut summary;
        let network = std::thread::Builder::new()
            .name("union-live-view-control".into())
            .spawn_scoped(scope, move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_io()
                    .enable_time()
                    .build()
                    .map_err(|error| evidence("control runtime", error))?
                    .block_on(session(
                        args,
                        accept,
                        outer,
                        authority,
                        ready,
                        wait_finished,
                        network_summary,
                    ))
            })
            .map_err(|error| evidence("spawn live control", error))?;
        let mut lane_opened = false;
        #[cfg(target_arch = "aarch64")]
        let mut clipboard_owner = None;
        #[cfg(target_arch = "aarch64")]
        let mut image_owner = None;
        #[cfg(target_arch = "aarch64")]
        let mut audio_owner = None;
        #[cfg(target_arch = "aarch64")]
        let mut clipboard_spawn_failed = false;
        let native = live.start_media_after_handoff(
            || {
                // The foreground control loop owns the idle wait. Its sender
                // closes on Stop, owner loss or failure; the supervisor still
                // requires progress while the native thread is parked.
                let lane = if *crate::desktop_pipe::OWNER == Some(crate::desktop_pipe::WHILE_OPEN) {
                    native_runtime
                        .block_on(wait_ready)
                        .map_err(|error| evidence("authenticated video lane", error))
                } else {
                    native_runtime.block_on(bounded(accept, "authenticated video lane", wait_ready))
                };
                lane_opened = lane.is_ok();
                lane
            },
            |AdmittedLane {
                 lane,
                 data,
                 control,
                 #[cfg(target_arch = "aarch64")]
                 clipboard,
                 #[cfg(target_arch = "aarch64")]
                 files,
                 #[cfg(target_arch = "aarch64")]
                 images,
             },
             startup| {
                #[cfg(target_arch = "aarch64")]
                if let Some(link) = clipboard {
                    match crate::live_clipboard::spawn(scope, authority, link) {
                        Ok(owner) => clipboard_owner = Some(owner),
                        Err(_) => clipboard_spawn_failed = true,
                    }
                }
                #[cfg(target_arch = "aarch64")]
                if let Some(lane) = files {
                    crate::files::spawn(scope, authority, lane);
                }
                #[cfg(target_arch = "aarch64")]
                if let Some(link) = images {
                    image_owner = crate::live_clipboard::spawn_images(scope, authority, link).ok();
                }
                let frequency =
                    qpc_frequency().map_err(|error| evidence("QPC frequency", error))?;
                // Bracket the video writer's monotonic epoch from both sides.
                let before_epoch = Instant::now();
                let clock = VideoClock::new();
                let epoch_upper = qpc().map_err(|error| evidence("QPC writer epoch", error))?;
                let source_epoch =
                    SourceEpoch::new(epoch_upper, frequency).ok_or("invalid QPC writer epoch")?;
                let writer = ProducerWriter::bind(lane, clock)
                    .map_err(|error| evidence("typed video writer", error))?;
                if writer.scope().control_generation != INITIAL_GENERATION
                    || writer.scope().video_generation != INITIAL_GENERATION
                {
                    return Err("expected one initial authenticated video generation".into());
                }
                let native = Native {
                    access: args.access,
                    #[cfg(target_arch = "aarch64")]
                    original: if args.access == Access::Control {
                        Some(
                            desktop::ordinary_desktop()
                                .filter(|&handle| {
                                    desktop::session_active() && desktop::receives_input(handle)
                                })
                                .ok_or("control requires the active ordinary desktop")?,
                        )
                    } else {
                        None
                    },
                    #[cfg(target_arch = "aarch64")]
                    screen: Default::default(),
                    runtime: &native_runtime,
                    live: &live,
                    before_epoch,
                    source_epoch,
                    clock,
                    session: writer.scope().session_id,
                    data,
                    control,
                };
                #[cfg(target_arch = "aarch64")]
                if let Some(lane) = native.data.playback_writer() {
                    audio_owner = std::thread::Builder::new()
                        .name("union-playback-audio".into())
                        .spawn_scoped(scope, move || crate::audio::run(authority, lane))
                        .ok();
                }
                let terminal = with_media(report, args.codec, Some(startup), |owner, report| {
                    native.stream(args, owner, report, measurements, writer)
                })
                .ok_or("live media setup failed; see runtime and inventory")??;
                if report.shutdown.status != Status::Succeeded {
                    return Err(
                        "native cleanup did not verify; terminal confirmation withheld".into(),
                    );
                }
                Ok(terminal)
            },
        );
        view(report).video_lane_opened = lane_opened;
        if let Ok(terminal) = native {
            // Only the owning control writer can put this receipt on the wire.
            // The joined result proves it was sent before a normal peer close.
            let _ = finished.send(terminal);
        } else {
            live.revoke();
            drop(finished);
        }
        let network = network.join();
        #[cfg(target_arch = "aarch64")]
        for owner in [image_owner, audio_owner].into_iter().flatten() {
            let _ = owner.join();
        }
        // Control revokes admission before it exits. Never wait for a
        // clipboard owner (including delayed rendering) on that runtime.
        #[cfg(target_arch = "aarch64")]
        if let Some(stats) = &mut view(report).clipboard {
            if let Some(owner) = clipboard_owner {
                match owner.join() {
                    Ok(result) => *stats = result.into(),
                    Err(_) => stats.failed = true,
                }
                if stats.failed && *crate::desktop_pipe::MANAGED {
                    report
                        .cleanup_errors
                        .push("clipboard teardown not verified".into());
                }
            } else {
                stats.failed = clipboard_spawn_failed;
            }
        }
        Ok::<_, String>((native, network))
    })?;
    report
        .cleanup_errors
        .append(&mut measurements.cleanup_errors);
    report.cleanup_errors.extend(summary.cleanup);
    #[cfg(target_arch = "aarch64")]
    let eligible = !*crate::desktop_pipe::MANAGED
        || (desktop::interactive() && crate::panel::single_internal());
    #[cfg(not(target_arch = "aarch64"))]
    let eligible = true;
    if !eligible {
        summary.boundary = None;
    }
    view(report).input = summary.input;
    view(report).desktop_boundary = summary.boundary;
    let network = network
        .map_err(|_| "live control worker panicked".to_owned())
        .and_then(|r| r);
    match network {
        Ok(()) if !eligible => {
            view(report).session =
                Stage::failed("ordinary desktop or built-in display no longer eligible");
        }
        Ok(()) => {
            view(report).viewer_closed_orderly = true;
            view(report).session = if report.cleanup_errors.is_empty() {
                Stage::succeeded("paired viewer control closed normally; listener became idle")
            } else {
                Stage::failed("paired viewer closed normally; listener teardown unverified")
            };
        }
        Err(error) => view(report).session = Stage::failed(error),
    }
    // A voluntary peer close revokes production immediately. It does not
    // certify an in-flight AU, a FIN, or a timed trial. Keep all partial
    // capture/encoder diagnostics and verify teardown independently.
    if args.seconds.is_none() {
        return report.finish_desktop(&live, native);
    }
    let terminal = native?;
    if !view(report).viewer_closed_orderly || !report.cleanup_errors.is_empty() {
        return Err("viewer or endpoint shutdown was not verified".into());
    }
    if !terminal.is_full_trial() {
        return Err("host did not record the full requested trial interval".into());
    }
    let live = view(report);
    live.transfer = Stage::succeeded(if live.second_recovery.is_some() {
        "video restarted twice; final lane FIN acknowledged, terminal receipt sent before normal viewer close; not uninterrupted video or presentation proof"
    } else if live.recovery.is_some() {
        "video restarted once; final lane FIN acknowledged, terminal receipt sent before normal viewer close; not uninterrupted video or presentation proof"
    } else {
        "ordered live AUs published, QUIC video FIN acknowledged, terminal receipt sent before normal viewer close; not presentation proof"
    });
    Ok(())
}

async fn bounded<T, E: Display>(
    deadline: Instant,
    stage: &str,
    work: impl Future<Output = std::result::Result<T, E>>,
) -> Result<T> {
    if Instant::now() >= deadline {
        return Err(format!("{stage}: deadline"));
    }
    let timer = sleep_until(AsyncInstant::from_std(deadline));
    tokio::select! {
        biased;
        _ = timer => Err(format!("{stage}: deadline")),
        result = work => {
            let result = result.map_err(|error| evidence(stage, error))?;
            if Instant::now() >= deadline { Err(format!("{stage}: late completion")) } else { Ok(result) }
        }
    }
}

struct RevokeOnExit<'a>(&'a Admission);
impl Drop for RevokeOnExit<'_> {
    fn drop(&mut self) {
        self.0.revoke();
    }
}

struct AdmittedLane {
    lane: DataWriter,
    data: DataStreams,
    control: HostControl,
    #[cfg(target_arch = "aarch64")]
    clipboard: Option<union_net::ClipboardLink>,
    #[cfg(target_arch = "aarch64")]
    files: Option<union_net::files::FileLane>,
    #[cfg(target_arch = "aarch64")]
    images: Option<union_net::image::ImageLink>,
}

#[derive(Default)]
struct ControlSummary {
    cleanup: Vec<String>,
    input: Option<InputReport>,
    boundary: Option<DesktopBoundary>,
}

#[cfg(target_arch = "aarch64")]
struct LiveDesktop<'a> {
    admission: &'a Admission,
    desktop: Option<crate::interactive::Desktop<'a>>,
    // Snapshot at admission, never refreshed by later frames or heartbeats.
    episode: Option<u64>,
    desktop_epoch: Option<u64>,
    return_baseline: Option<(u64, u64)>,
    insertion_cut: Cell<bool>,
    setup_error: Option<String>,
    cursors: Option<crate::windows_cursor::SystemCursors>,
    paste: Option<union_net::PasteCheck>,
    paste_press: crate::interactive::PastePress,
    elevated: bool,
}

#[cfg(target_arch = "aarch64")]
impl union_net::InteractiveInput for LiveDesktop<'_> {
    fn cursor(&self) -> Option<union_core::wire::CursorShape> {
        let cursors = self.cursors.as_ref()?;
        Some(
            if self
                .desktop
                .as_ref()
                .is_some_and(|d| d.pointer_unconfirmed())
            {
                union_core::wire::CursorShape::Unconfirmed
            } else {
                cursors.shape()
            },
        )
    }

    fn desktop_paused(&self) -> bool {
        self.admission.desktop_blocked(self.desktop_epoch)
    }

    fn desktop_unavailable(&self) -> bool {
        self.admission.desktop_blocked(None)
    }

    fn desktop_interruptions(&self) -> Option<u64> {
        Some(self.admission.desktop_epoch().div_ceil(2))
    }

    fn capture_fence_us(&self) -> u64 {
        self.admission.capture_fence_us()
    }

    fn suspended(&self) -> bool {
        (self.episode.is_some() && self.desktop_paused())
            || self.insertion_cut.get()
            || crate::control_stop::requested()
            || !self.admission.input_enabled(self.episode)
    }
    fn eligible(&mut self) -> bool {
        // The selected monitor is immutable, including across a temporary
        // media fence. The driver checks suspension again after eligibility.
        let Some(monitor) = self.admission.captured_monitor() else {
            return false;
        };
        if self.episode.is_none() {
            self.episode = Some(self.admission.picture_expirations());
            self.desktop_epoch = Some(self.admission.desktop_epoch());
        }
        let epoch = self.desktop_epoch.expect("lease desktop snapshot");
        let desktop = match &mut self.desktop {
            Some(desktop) => {
                if !desktop.eligible(epoch) {
                    return false;
                }
                desktop
            }
            slot @ None => match crate::interactive::Desktop::new(
                monitor,
                self.admission,
                epoch,
                self.elevated,
            ) {
                Ok(desktop) => slot.insert(desktop),
                Err(error) => {
                    self.setup_error = Some(error);
                    return false;
                }
            },
        };
        if desktop.take_cut() {
            self.insertion_cut.set(true);
        }
        if desktop.paused() {
            self.admission.pause_lease(self.desktop_epoch);
        } else if epoch != 0
            && epoch & 1 == 0
            && self.return_baseline.is_none_or(|(old, _)| old != epoch)
        {
            self.return_baseline = Some((epoch, desktop.counts().0));
        }
        true
    }

    fn apply(&mut self, event: union_core::session::InputEvent, cutoff: AsyncInstant) -> bool {
        self.desktop.as_mut().is_some_and(|desktop| {
            let paste_current = || match event {
                union_core::session::InputEvent::Paste(stamp) => {
                    let Some(sequence) = self.paste.as_ref().and_then(|p| p.installed(stamp))
                    else {
                        return false;
                    };
                    // SAFETY: read only the local sequence; no clipboard open,
                    // data lookup or provider call on the control thread.
                    let now = unsafe {
                        windows::Win32::System::DataExchange::GetClipboardSequenceNumber()
                    };
                    now != 0 && u64::from(now) == sequence
                }
                _ => true,
            };
            // A stale shortcut is consumed, not injected or retained. The
            // ordinary up is ignored unless a matching down was delivered.
            if !self.paste_press.admit(event, paste_current) {
                return true;
            }
            let settled = desktop.apply_if(event, cutoff, || {
                // The publisher may have replaced a deadline just as we
                // refused an edge. The native drain is itself a lease cut,
                // even if the expiry counter did not change in that race.
                let allowed = !crate::control_stop::requested()
                    && paste_current()
                    && self.admission.input_enabled(self.episode)
                    && !self.admission.desktop_blocked(self.desktop_epoch);
                if !allowed {
                    self.insertion_cut.set(true);
                }
                allowed
            });
            if desktop.take_cut() {
                self.insertion_cut.set(true);
            }
            if desktop.paused() {
                self.admission.pause_lease(self.desktop_epoch);
            }
            settled
        })
    }

    fn release(&mut self) -> bool {
        // Retirement itself revokes admission. Still settle existing debt.
        let switched = self.desktop_paused();
        let released = self.desktop.as_mut().is_none_or(|desktop| {
            if switched {
                desktop.note_switch();
            } else if !desktop.eligible(self.desktop_epoch.expect("desktop acquired")) {
                // A real native failure stays terminal. Still settle any
                // release debt allowed by the original desktop guard.
                desktop.release();
                return false;
            }
            let released = desktop.release();
            desktop.take_cut(); // This lease is already over.
            // Also a switch first seen between two ups.
            if desktop.paused() {
                self.admission.pause_lease(self.desktop_epoch);
            }
            released
        });
        // Keep the old desktop snapshot for the post-drain receipt, even
        // across a fast pause/return. Only a fresh admission replaces it.
        self.episode = None;
        self.paste_press = crate::interactive::PastePress::default();
        self.insertion_cut.set(false);
        released
    }
}

async fn session(
    args: &ViewArgs,
    accept: Instant,
    outer: Instant,
    live: &Admission,
    ready: oneshot::Sender<AdmittedLane>,
    finished: oneshot::Receiver<ViewFinished>,
    summary: &mut ControlSummary,
) -> Result<()> {
    let client = view_only::load_peer(Role::Client, &args.client_cert, args.client_pin)
        .map_err(|error| evidence("load pinned Mac public certificate", error))?;
    let host = NativeIdentityStore::load(Role::Host)
        .map_err(|error| evidence("load existing host identity", error))?;
    if Instant::now() >= accept || ready.is_closed() {
        return Err("live admission abandoned before bind".into());
    }
    let managed = *crate::desktop_pipe::MANAGED;
    let while_open = *crate::desktop_pipe::OWNER == Some(crate::desktop_pipe::WHILE_OPEN);
    #[cfg(target_arch = "aarch64")]
    if managed
        && (!crate::interactive::ordinary_process()
            || !desktop::interactive()
            || !crate::panel::single_internal())
    {
        return Err("ordinary input desktop unavailable before listening".into());
    }
    let listener = match args.access {
        Access::View => SessionListener::bind_view_only(args.bind, args.client_ip, &host, &client),
        Access::Control => SessionListener::bind_interactive_with_extensions(
            args.bind,
            args.client_ip,
            &host,
            &client,
            union_net::InteractiveExtensions {
                images: args.images.enabled(),
                playback_audio: args.playback_audio,
            },
        ),
    }
    .map_err(|error| {
        if managed
            && matches!(&error, SessionFailure::Bind(ListenerBindError::Io(io))
            if io.kind() == std::io::ErrorKind::AddrNotAvailable)
        {
            summary.boundary = Some(DesktopBoundary::AddressUnavailable);
        }
        evidence("bind private viewer listener", error)
    })?;
    if *crate::desktop_pipe::MANAGED {
        crate::desktop_pipe::notify(crate::desktop_pipe::READY)
            .map_err(|error| evidence("desktop launcher unavailable", error))?;
    }
    #[cfg(target_arch = "aarch64")]
    let mut input = LiveDesktop {
        admission: live,
        desktop: None,
        episode: None,
        desktop_epoch: None,
        return_baseline: None,
        insertion_cut: Cell::new(false),
        setup_error: None,
        paste: None,
        paste_press: crate::interactive::PastePress::default(),
        elevated: args.administrator_windows,
        cursors: args
            .local_cursor
            .then(crate::windows_cursor::SystemCursors::load),
    };
    let mut boundary = None;
    let drive = async {
        let host = if managed {
            let attempted = Cell::new(false);
            let cutoff = (!while_open).then_some(AsyncInstant::from_std(accept));
            let mut admission =
                std::pin::pin!(listener.accept_managed(cutoff, || attempted.set(true)));
            let mut pulse = Instant::now();
            loop {
                #[cfg(target_arch = "aarch64")]
                if !desktop::interactive() || !crate::panel::single_internal() {
                    return Err("ordinary input desktop unavailable while waiting".into());
                }
                if live.resumed() {
                    if !attempted.get() {
                        boundary = Some(DesktopBoundary::SystemResumed);
                    }
                    return Err("Windows resumed while waiting for the Mac".into());
                }
                if while_open && !attempted.get() && Instant::now() >= pulse {
                    crate::supervisor::desktop_progress()
                        .map_err(|error| evidence("idle listener watchdog", error))?;
                    pulse = Instant::now() + Duration::from_secs(1);
                }
                tokio::select! {
                    biased;
                    result = &mut admission => match result {
                        Ok(_) if (!while_open && Instant::now() >= accept) || live.resumed() => {
                            return Err("paired admission completed after its deadline or across sleep".into());
                        }
                        Err(SessionFailure::AdmissionIdle) => {
                            boundary = Some(DesktopBoundary::IdleTimeout);
                            return Err("no Mac attempted admission".into());
                        }
                        result => break result.map_err(|error| evidence("authenticated B2 admission", error))?,
                    },
                    () = tokio::time::sleep(Duration::from_millis(100)) => (),
                }
            }
        } else {
            bounded(accept, "authenticated B2 admission", listener.accept()).await?
        };
        if host.info().capabilities != args.access.capabilities()
            || host.info().generation != INITIAL_GENERATION
        {
            return Err("admission does not match the requested viewer mode".into());
        }
        if *crate::desktop_pipe::MANAGED {
            crate::desktop_pipe::notify(crate::desktop_pipe::CONNECTED)
                .map_err(|error| evidence("desktop launcher unavailable", error))?;
        }
        let data = host.data();
        let commands = host.control();
        #[cfg(target_arch = "aarch64")]
        let clipboard = if args.access == Access::Control && args.clipboard.enabled() {
            let link = host.clipboard(args.clipboard);
            input.paste = link.as_ref().map(union_net::ClipboardLink::paste_check);
            link
        } else {
            None
        };
        #[cfg(target_arch = "aarch64")]
        let files = data.file_sharing(args.files);
        #[cfg(target_arch = "aarch64")]
        let images = host.clipboard_images(args.images);
        let done = async { finished.await.ok() };
        let revoke = || live.revoke();
        let mut control = std::pin::pin!(async {
            match args.access {
                Access::View => host.run_view(done, revoke).await,
                #[cfg(target_arch = "aarch64")]
                Access::Control => match args.seconds {
                    Some(_) => host.run_interactive(done, revoke, &mut input).await,
                    None => {
                        host.run_desktop(
                            async {
                                let _ = done.await;
                            },
                            revoke,
                            &mut input,
                        )
                        .await
                    }
                },
                #[cfg(not(target_arch = "aarch64"))]
                Access::Control => Err(union_net::SessionFailure::HostInputIneligible),
            }
        });
        let _revoke = RevokeOnExit(live);
        let lane_deadline = if while_open {
            Instant::now() + STARTUP
        } else {
            accept
        };
        let lane = tokio::select! {
            biased;
            state = &mut control => {
                state.map_err(|error| evidence("host control", error))?;
                return Err("viewer closed before its video lane opened".into());
            }
            lane = bounded(lane_deadline, "open admitted video lane", data.open(DataKind::Video)) => lane?,
        };
        if !live.activate() {
            return Err("native view authority already ended".into());
        }
        if args.seconds.is_none() {
            live.control_progress(Instant::now());
        }
        ready
            .send(AdmittedLane {
                lane,
                data,
                control: commands,
                #[cfg(target_arch = "aarch64")]
                clipboard,
                #[cfg(target_arch = "aarch64")]
                files,
                #[cfg(target_arch = "aarch64")]
                images,
            })
            .map_err(|_| "native owner stopped before lane handoff".to_owned())?;
        if args.seconds.is_none() {
            let mut pulse = AsyncInstant::now();
            loop {
                if live.resumed() {
                    boundary = Some(DesktopBoundary::SystemResumed);
                    break Err("Windows resumed during the session".into());
                }
                tokio::select! {
                    biased;
                    result = &mut control => break result.map_err(|error| {
                        if managed && error.is_transport_timeout() {
                            boundary = Some(DesktopBoundary::TransportTimeout);
                        }
                        evidence("desktop control", error)
                    }),
                    () = tokio::time::sleep_until(pulse) => {
                        live.control_progress(Instant::now());
                        pulse = AsyncInstant::now() + Duration::from_millis(100);
                    },
                }
            }
        } else {
            bounded(outer, "live host control completion", &mut control).await
        }
    };
    let result = tokio::select! {
        biased;
        () = crate::control_stop::cancelled(), if args.access == Access::Control => {
            live.revoke();
            Err("console interrupted paired control".into())
        }
        result = drive => result,
    };
    // The driver (including its cancellation guard) has dropped before
    // sampling native debt. An early stop must not erase that evidence.
    #[cfg(target_arch = "aarch64")]
    if args.access == Access::Control {
        let epoch = live.desktop_epoch();
        if let Some(desktop) = &mut input.desktop {
            desktop.confirm_deferred(epoch);
        }
        let (inserted, cleanup_inserted, unresolved) = input
            .desktop
            .as_ref()
            .map(crate::interactive::Desktop::counts)
            .unwrap_or_default();
        let (repeated_releases, unconfirmed_releases) = input
            .desktop
            .as_ref()
            .map(crate::interactive::Desktop::releases)
            .unwrap_or_default();
        summary.input = Some(InputReport {
            repeated_releases,
            unconfirmed_releases,
            inserted,
            cleanup_inserted,
            unresolved,
            picture_expirations: live.picture_expirations(),
            desktop_pauses: epoch.div_ceil(2),
            desktop_returns: epoch / 2,
            return_effects: input.desktop.as_ref().and_then(|d| d.return_effects(epoch)),
            start_requests: input.desktop.as_ref().map_or(0, |d| d.start_requests()),
            inserted_after_return: input
                .return_baseline
                .filter(|&(current, _)| epoch == current)
                .map_or(0, |(_, before)| inserted - before),
            consent: live.prompt.report(),
            elevated: input.desktop.as_ref().and_then(|d| d.elevated_report()),
        });
        if unresolved != 0 {
            summary
                .cleanup
                .push(format!("{unresolved} unresolved native inputs"));
        }
        if let Some(error) = input.setup_error {
            summary.cleanup.push(evidence("input desktop setup", error));
        }
    }
    if !listener.releases_clear() {
        summary
            .cleanup
            .push("session retained unconfirmed releases".into());
    } else if !crate::control_stop::requested() {
        summary.boundary = boundary;
    }
    if let Err(error) = listener.shutdown().await {
        summary
            .cleanup
            .push(evidence("view listener shutdown", error));
    }
    result
}

struct Native<'a> {
    access: Access,
    #[cfg(target_arch = "aarch64")]
    original: Option<windows::Win32::Foundation::HANDLE>,
    #[cfg(target_arch = "aarch64")]
    screen: std::cell::RefCell<Option<crate::prompt::Screen<'a>>>,
    runtime: &'a tokio::runtime::Runtime,
    live: &'a Admission,
    before_epoch: Instant,
    source_epoch: SourceEpoch,
    clock: VideoClock,
    session: SessionId,
    data: DataStreams,
    control: HostControl,
}

struct CapturedFrame {
    relative: i64,
    acquired: Instant,
    capture_us: u64,
    frame_end: Instant,
}

struct CaptureProgress {
    started: Instant,
    stop: Instant,
    next: Instant,
    pace: CapturePace,
    last_source_time: Option<i64>,
    bootstrap: Option<Recovery>,
}

impl CaptureProgress {
    fn new(started: Instant, seconds: u64) -> Self {
        let next = Instant::now();
        Self {
            started,
            stop: started + Duration::from_secs(seconds),
            next,
            pace: CapturePace::new(next),
            last_source_time: None,
            bootstrap: None,
        }
    }

    fn record_elapsed(&self, report: &mut Report) {
        let now = Instant::now();
        let live = view(report);
        live.capture_elapsed_us = Some(now.duration_since(self.started).as_micros() as u64);
        live.timing.last_capture_age_us = self.pace.age(now).map(|age| age.as_micros() as u64);
    }
}

struct Trial<'a> {
    seconds: u64,
    report: &'a mut Report,
    measurements: &'a mut EncoderEvidence,
}

fn close_capture(
    mut source: CaptureSource,
    report: &mut Report,
    capture: Result<()>,
) -> Result<()> {
    // No lease escapes `with_frame`. Drop all WGC owners before the final drain.
    let native = capture
        .as_ref()
        .copied()
        .map_err(|_| unexpected("live production stopped"));
    // A trial can expire during a pause. The session and pool were already
    // closed and checked on entry; a close failure propagates in `capture`.
    let closed = if source.resources.close_attempted {
        native.map(Some)
    } else {
        source.resources.finish(native, &mut report.cleanup_errors)
    };
    let quiescent = source.unwatch_item(&mut report.cleanup_errors);
    capture.and_then(|()| match closed {
        Ok(Some(())) if quiescent => Ok(()),
        _ => Err("live capture close not verified".into()),
    })
}

struct Running<'n, 'a, 't> {
    native: &'n Native<'a>,
    trial: Trial<'t>,
    source: CaptureSource,
    size: (u16, u16),
    progress: CaptureProgress,
}

impl<'a, 'owner> LaneDriver<HardwareEncoder<'a, 'owner>, ProducerWriter> for Running<'_, '_, '_> {
    type Closed = ClosedEncoder<'a, 'owner>;
    type Output = ViewFinished;

    fn view(&mut self) -> &mut LiveView {
        view(self.trial.report)
    }

    fn frames(
        &mut self,
        encoder: &mut HardwareEncoder<'a, 'owner>,
        writer: &mut ProducerWriter,
    ) -> std::result::Result<(), FrameFailure> {
        let capture = self.native.frames(
            &mut self.source,
            encoder,
            writer,
            self.trial.report,
            self.trial.measurements,
            &mut self.progress,
        );
        self.progress.record_elapsed(self.trial.report);
        capture
    }

    fn reset(writer: &mut ProducerWriter) -> Result<()> {
        writer
            .cancel()
            .map_err(|error| evidence("retire failed live writer", error))
    }

    fn close_encoder(
        &mut self,
        encoder: HardwareEncoder<'a, 'owner>,
        discard: bool,
        deadline: Instant,
    ) -> Result<Self::Closed> {
        encoder
            .close_for_restart(
                discard,
                deadline.min(Instant::now() + DRAIN),
                self.trial.measurements,
            )
            .map_err(|error| encoding_error(self.trial.report, error))
    }

    fn release(writer: &mut ProducerWriter) -> Result<()> {
        writer
            .release_after_native_close()
            .map_err(|error| evidence("retired writer ticket", error))
    }

    fn restart(
        &mut self,
        closed: Self::Closed,
        retired: RetiredRecovery,
        generation: u64,
    ) -> Result<(HardwareEncoder<'a, 'owner>, ProducerWriter)> {
        let owner = closed.allow_restart(&retired, self.native.live)?;
        let recovery = self.native.authorize_successor(retired, generation)?;
        view(self.trial.report)
            .active_recovery()
            .expect("armed recovery")
            .stage = RecoveryStage::GenerationPublished;
        let mut encoder = {
            let now = Instant::now();
            recovery.check(now)?;
            let _permit = self
                .native
                .admit()
                .map_err(|error| evidence("before successor MFT activation", error))?;
            HardwareEncoder::start_live(
                owner,
                generation,
                self.size,
                recovery.deadline().min(now + STARTUP),
                self.trial.measurements,
                self.source.gpu_input.then_some(&self.source.device),
                (
                    view(self.trial.report).requested_fps,
                    view(self.trial.report).target_mbps,
                    view(self.trial.report).codec,
                ),
            )
            .map_err(|error| encoding_error(self.trial.report, error))?
        };
        // Don't start the lane's first-record budget during MFT setup.
        let writer = self
            .native
            .open_successor(recovery, generation)
            .inspect_err(|_| {
                encoder.close(self.trial.measurements);
            })?;
        self.progress.bootstrap = Some(recovery);
        Ok((encoder, writer))
    }

    fn reprime(
        &mut self,
        encoder: HardwareEncoder<'a, 'owner>,
        writer: &mut ProducerWriter,
        limit: Recovery,
    ) -> Result<HardwareEncoder<'a, 'owner>> {
        encoder
            .reprime(
                writer,
                self.native.live,
                limit,
                self.source.gpu_input.then_some(&self.source.device),
                self.trial.measurements,
            )
            .map_err(|error| encoding_error(self.trial.report, error))
    }

    fn abort(self, error: String) -> Result<ViewFinished> {
        self.progress.record_elapsed(self.trial.report);
        let live = view(self.trial.report);
        let generation = INITIAL_GENERATION + u64::from(live.second_recovery.is_some());
        let codec = live.codec;
        let detail = live
            .active_recovery()
            .expect("armed recovery")
            .trigger
            .recovery_error(generation, codec, error);
        let _ = close_capture(self.source, self.trial.report, Err(detail.clone()));
        Err(detail)
    }

    fn finish(
        self,
        encoder: HardwareEncoder<'a, 'owner>,
        writer: ProducerWriter,
        capture: std::result::Result<(), FrameFailure>,
    ) -> Result<ViewFinished> {
        if *crate::desktop_pipe::MANAGED && matches!(capture, Err(FrameFailure::PendingExpiry)) {
            // At the end of media recovery the peer may still be inside the
            // longer QUIC idle window. This is not a clean disconnect: retire
            // production and let the joined control owner classify transport.
            view(self.trial.report).awaiting_transport_timeout = true;
            self.native.live.revoke();
        }
        self.native.finish_lane(
            self.trial,
            self.source,
            encoder,
            writer,
            capture.map_err(FrameFailure::detail),
        )
    }
}

impl Native<'_> {
    fn check_panel(&self) -> windows::core::Result<()> {
        #[cfg(target_arch = "aarch64")]
        if *crate::desktop_pipe::MANAGED && !crate::panel::single_internal() {
            self.live.revoke();
            return Err(unexpected(
                "the single internal display could not be verified",
            ));
        }
        Ok(())
    }

    fn current(&self) -> windows::core::Result<()> {
        if self.live.item_closed() {
            Err(unexpected("WGC selected capture item closed"))
        } else if self.live.production_open() {
            Ok(())
        } else {
            Err(unexpected("authenticated control authority ended"))
        }
    }

    fn admit(&self) -> windows::core::Result<Permit<'_>> {
        self.live
            .admit()
            .ok_or_else(|| unexpected("authenticated control authority ended"))
    }

    // Poll only the capture thread's original, borrowed Default desktop.
    // Never open the alternate desktop, inspect its windows or switch to it.
    // While the helper shows a prompt, the ordinary desktop must stay without
    // input; its return ends the prompt like any other switch.
    fn desktop_available(&self) -> windows::core::Result<bool> {
        #[cfg(target_arch = "aarch64")]
        if let Some(original) = self.original {
            match desktop::input_state(original) {
                Some(ordinary) if ordinary != self.live.prompt_open() => {}
                Some(_) => self.live.pause_desktop(),
                None => return Err(unexpected("ordinary desktop input state unknown")),
            }
        }
        Ok(!self.live.desktop_blocked(None))
    }

    #[cfg(target_arch = "aarch64")]
    fn pause_capture(
        &self,
        source: &mut CaptureSource,
        stop: Instant,
        progress: &mut CaptureProgress,
        report: &mut Report,
    ) -> windows::core::Result<()> {
        let original = self
            .original
            .ok_or_else(|| unexpected("missing control desktop"))?;
        let paused = self.live.desktop_epoch();
        if !source.resources.close_attempted {
            source
                .resources
                .finish(Ok(()), &mut report.cleanup_errors)?
                .ok_or_else(|| unexpected("WGC pause cleanup not verified"))?;
        }
        self.current()?;
        if !desktop::session_active() || desktop::ordinary_desktop() != Some(original) {
            return Err(unexpected("original desktop or active session lost"));
        }
        match desktop::input_state(original) {
            Some(true) => {}
            Some(false) => {
                if Instant::now() < stop && self.open_prompt(paused, progress)? {
                    return Ok(());
                }
                // Yield to the normal trial deadline and foreground watchdog.
                let remaining = stop.saturating_duration_since(Instant::now());
                std::thread::sleep(remaining.min(Duration::from_millis(40)));
                return Ok(());
            }
            None => return Err(unexpected("ordinary desktop input state unknown")),
        }
        check_source_size(source, source.item.Size()?)?;
        if Instant::now() >= stop {
            return Ok(());
        }
        self.check_panel()?;
        if let Some(screen) = self.screen.borrow_mut().as_mut() {
            screen.close();
        }
        if !self.live.reopen_desktop(paused) {
            return Err(unexpected("desktop pause no longer current"));
        }
        self.fence_source(progress)?;
        // Replace the closed pool, retaining the item, device, timestamp
        // watermark and encoder. Never dequeue a buffered pre-switch frame.
        if self.refresh_capture(source, stop, report)? {
            progress.pace.desktop_returned();
        }
        Ok(())
    }

    // A concurrent FALSE coalesced into the previous odd epoch until
    // reopen. Only a sample after that transition fences every such loss.
    #[cfg(target_arch = "aarch64")]
    fn fence_source(&self, progress: &mut CaptureProgress) -> windows::core::Result<()> {
        progress.last_source_time = Some(
            self.source_epoch
                .resume_watermark(qpc()?, progress.last_source_time)
                .ok_or_else(|| unexpected("invalid desktop return timestamp"))?,
        );
        Ok(())
    }

    /// Another desktop has input. If it shows a Windows consent prompt and
    /// the optional helper is installed, continue the session with that
    /// prompt. A lock, sign-in or Control-Alt-Delete screen stays a pause.
    #[cfg(target_arch = "aarch64")]
    fn open_prompt(
        &self,
        paused: u64,
        progress: &mut CaptureProgress,
    ) -> windows::core::Result<bool> {
        // Published with the first complete picture, so the texture exists.
        let Some(monitor) = self.live.captured_monitor() else {
            return Ok(false);
        };
        let mut screen = self.screen.borrow_mut();
        let screen = screen
            .get_or_insert_with(|| crate::prompt::Screen::new(&self.live.prompt, monitor.bounds));
        let Some(shot) = screen.poll() else {
            return Ok(false);
        };
        if !screen.open(paused + 1, &shot) {
            return Ok(false);
        }
        if !self.live.reopen_prompt(paused) {
            return Err(unexpected("desktop pause no longer current"));
        }
        self.fence_source(progress)?;
        progress.pace.desktop_returned();
        Ok(true)
    }

    #[cfg(target_arch = "aarch64")]
    fn poll_prompt(
        &self,
        source: &mut CaptureSource,
        report: &mut Report,
        prior: Option<i64>,
        plan: &CapturePlan,
        window: &CaptureWindow<'_>,
    ) -> windows::core::Result<LivePoll<CapturedFrame>> {
        report.poll_live_frame(
            || Instant::now() < window.stop,
            |report| {
                let mut screen = self.screen.borrow_mut();
                let screen = screen
                    .as_mut()
                    .ok_or_else(|| unexpected("missing consent helper"))?;
                let Some(shot) = screen.poll() else {
                    if !screen.connected() {
                        self.live.pause_desktop();
                    }
                    return Ok(None);
                };
                let acquired = Instant::now();
                if !desktop::session_active() {
                    return Err(unexpected("active session lost"));
                }
                // Another prompt needs its own epoch, picture and grant.
                if !screen.shows(&shot) {
                    self.live.pause_desktop();
                    return Ok(Some(LiveCandidate::PastCaptureWindow));
                }
                let counter = qpc()?;
                let timing = match self.source_epoch.check_dequeued(
                    window,
                    DequeuedFrame {
                        relative: shot.stamp,
                        prior,
                        qpc: counter,
                        at: Instant::now(),
                    },
                    qpc,
                    Instant::now,
                    std::thread::sleep,
                )? {
                    Ok(timing) => timing,
                    Err(reason) => return reject_frame(reason),
                };
                if plan.skip_queued(timing.frame_end, Instant::now) {
                    return Ok(Some(LiveCandidate::SourceTimeRejected(
                        SourceTimeRejection::InsufficientBootstrapTime,
                    )));
                }
                let _permit = match timing.admit_copy(window, Instant::now) {
                    Ok(permit) => permit,
                    Err(reason) => return reject_frame(reason),
                };
                let (pixels, pitch) = screen
                    .pixels()
                    .ok_or_else(|| unexpected("missing consent picture"))?;
                source.upload(pixels, pitch, report)?;
                Ok(Some(LiveCandidate::Copied(CapturedFrame {
                    relative: shot.stamp,
                    acquired,
                    capture_us: timing.capture_us,
                    frame_end: timing.frame_end,
                })))
            },
        )
    }

    fn refresh_capture(
        &self,
        source: &mut CaptureSource,
        stop: Instant,
        report: &mut Report,
    ) -> windows::core::Result<bool> {
        let interrupted = Cell::new(false);
        let errors = report.cleanup_errors.len();
        let result = source.refresh(
            || {
                let permit = self.admit()?;
                if Instant::now() >= stop || !self.desktop_available()? {
                    interrupted.set(true);
                    return Err(unexpected("WGC replacement interrupted"));
                }
                Ok(permit)
            },
            &mut report.cleanup_errors,
        );
        // Only our own refusal is recoverable. A failed Close, unknown
        // desktop or other native error must not turn into a retry.
        if interrupted.get() && report.cleanup_errors.len() == errors {
            return Ok(false);
        }
        result.map(|()| true)
    }

    fn stream(
        &self,
        args: &ViewArgs,
        owner: &mut Activations<'_>,
        report: &mut Report,
        measurements: &mut EncoderEvidence,
        writer: ProducerWriter,
    ) -> Result<ViewFinished> {
        let generation = writer.scope().video_generation;
        let startup = Instant::now() + STARTUP;
        // The launcher preflight may predate admission by hours.
        self.check_panel().map_err(|e| capture_error(report, e))?;
        let (mut source, size, encoder) = self.live.start_initial_media(
            report,
            || unexpected("authenticated control authority ended"),
            |report| {
                CaptureSource::prepare(Some(args.monitor_index), report, args.gpu_input, live_size)
                    .map_err(|error| capture_error(report, error))
            },
            |source, size| {
                HardwareEncoder::start_live(
                    owner,
                    generation,
                    size,
                    startup,
                    measurements,
                    source.gpu_input.then_some(&source.device),
                    (args.rate, args.bitrate, args.codec),
                )
            },
            |source, report, error| {
                let detail = encoding_error(report, &error);
                let _ = source
                    .resources
                    .finish::<()>(Err(error), &mut report.cleanup_errors);
                detail
            },
        )?;
        let trial = Trial {
            seconds: args.seconds.unwrap_or(0),
            report,
            measurements,
        };
        let startup_permit = || {
            self.check_panel()?;
            if Instant::now() >= startup || !self.desktop_available()? {
                return Err(unexpected("live startup deadline or desktop unavailable"));
            }
            self.admit()
        };
        let watched = if self.access == Access::Control {
            startup_permit().and_then(|_permit| source.watch_item(self.live.close_signal()))
        } else {
            Ok(())
        };
        let started = watched
            .and_then(|()| source.start(startup_permit))
            .and_then(|()| {
                let started = Instant::now();
                if started >= startup {
                    view(trial.report).capture_elapsed_us =
                        started.elapsed().as_micros().try_into().ok();
                    return Err(unexpected("WGC startup exceeded its deadline"));
                }
                Ok(started)
            });
        let started = match started {
            Ok(started) => started,
            Err(error) => {
                let detail = capture_error(trial.report, error);
                return self.finish_lane(trial, source, encoder, writer, Err(detail));
            }
        };
        trial.report.capture = Stage::failed("WGC started; no verified frame yet");
        trial.report.encoding =
            Stage::failed("hardware transform activated; no verified output yet");
        let progress = CaptureProgress::new(
            started,
            args.seconds
                .unwrap_or(crate::supervisor::DESKTOP_GRACE.as_secs()),
        );
        let stop = progress.stop;
        Running {
            native: self,
            trial,
            source,
            size,
            progress,
        }
        .drive(encoder, writer, self.live, stop, Instant::now)
    }

    fn authorize_successor(&self, retired: RetiredRecovery, generation: u64) -> Result<Recovery> {
        let mut status = self.control.status();
        let previous = generation - 1;
        check_host_status(self.access, self.session, status.snapshot(), previous)?;
        self.current()
            .map_err(|error| evidence("before host-local advance", error))?;
        let recovery = retired.request(Instant::now(), || {
            self.control
                .advance_generation()
                .inspect_err(|error| {
                    if matches!(error, union_net::SessionFailure::Closed) {
                        self.live.transport_closed();
                    }
                })
                .map_err(|error| evidence("request host-local advance", error))
        })?;
        let published = self.runtime.block_on(bounded(
            recovery.deadline(),
            "observe authorized video successor",
            async {
                status
                    .wait_for(|status| {
                        check_host_status(self.access, self.session, *status, previous).is_err()
                    })
                    .await
                    .inspect_err(|_| self.live.transport_closed())
            },
        ))?;
        check_host_status(self.access, self.session, published, generation)?;
        if published.lease_id.is_some() {
            return Err("input lease carried across a video restart".into());
        }
        self.current()
            .map_err(|error| evidence("after generation publication", error))?;
        Ok(recovery)
    }

    fn open_successor(&self, recovery: Recovery, generation: u64) -> Result<ProducerWriter> {
        self.current()
            .map_err(|error| evidence("before successor lane open", error))?;
        // DataStreams also applies its own (shorter) open/I/O budget.
        let lane = self.runtime.block_on(bounded(
            recovery.deadline(),
            "open successor video lane",
            async {
                self.data
                    .open_video_with_bootstrap_deadline(AsyncInstant::from_std(recovery.deadline()))
                    .await
                    .inspect_err(|error| self.live.stream_error(error))
            },
        ))?;
        let writer = ProducerWriter::bind(lane, self.clock)
            .inspect_err(|error| self.live.writer_error(error))
            .map_err(|error| evidence("bind successor video writer", error))?;
        check_successor_scope(self.session, writer.scope(), generation)?;
        self.current()
            .map_err(|error| evidence("after successor lane open", error))?;
        recovery.check(Instant::now())?;
        Ok(writer)
    }

    fn finish_lane(
        &self,
        trial: Trial<'_>,
        source: CaptureSource,
        mut encoder: HardwareEncoder<'_, '_>,
        mut writer: ProducerWriter,
        capture: Result<()>,
    ) -> Result<ViewFinished> {
        let Trial {
            seconds,
            report,
            measurements,
        } = trial;
        if let Err(error) = close_capture(source, report, capture) {
            if let Err(cleanup) = cancel_failed_lane(
                &mut writer,
                Running::reset,
                || {
                    encoder.close(measurements);
                    drop(encoder);
                    measurements.cleanup_errors.is_empty()
                },
                Running::release,
            ) {
                report.cleanup_errors.push(cleanup);
            }
            return Err(error);
        }
        report.capture = Stage::succeeded(
            "selected WGC capture interval completed; one owned copy target; WGC closed before drain",
        );
        if let Err(error) = self.current() {
            encoder.close(measurements);
            return Err(evidence("before drain", error));
        }
        encoder
            .retire(Instant::now() + DRAIN, measurements)
            .map_err(|error| encoding_error(report, error))?;
        report.encoder_drained = true;
        if !report.live_encoder_counts_match(
            measurements.submitted,
            measurements.need_input,
            measurements.have_output,
        ) {
            return Err(
                "live input/output counts did not reconcile; terminal confirmation withheld".into(),
            );
        }
        report.encoding = Stage::succeeded(match view(report).codec {
            VideoCodec::H264 => "serial hardware async H.264 generation drained and closed",
            VideoCodec::Hevc => "serial hardware async HEVC Main generation drained and closed",
        });
        self.current()
            .map_err(|error| evidence("before video FIN", error))?;
        self.runtime.block_on(bounded(
            Instant::now() + FIN,
            "live video FIN",
            writer.finish(),
        ))?;
        view(report).video_fin_acknowledged = true;
        if !measurements.cleanup_errors.is_empty() || !report.cleanup_errors.is_empty() {
            return Err("native cleanup did not verify; terminal confirmation withheld".into());
        }
        view(report)
            .terminal_receipt(self.session, seconds)
            .ok_or_else(|| "capture interval unavailable".into())
    }
    fn quiet_capture(
        &self,
        source: &mut CaptureSource,
        action: QuietAction,
        stop: Instant,
        progress: &mut CaptureProgress,
        report: &mut Report,
    ) -> windows::core::Result<()> {
        if action == QuietAction::Wait || !self.desktop_available()? {
            return Ok(());
        }
        // A quiet pool is not evidence that the display or device is valid.
        // A successful check is not evidence of fresh pixels either.
        self.current()?;
        check_source_size(source, source.item.Size()?)?;
        // SAFETY: the capture owner holds the device throughout this call.
        unsafe { source.device.GetDeviceRemovedReason()? };
        view(report).timing.idle_health_checks += 1;
        // Leave one quiet interval before stop. Native admission still
        // rechecks the absolute deadline throughout replacement.
        let started = Instant::now();
        if CapturePace::has_refresh_window(started, stop)
            && self.refresh_capture(source, stop, report)?
        {
            progress.pace.refreshed(
                started,
                progress.bootstrap.is_some(),
                &mut view(report).timing,
            );
        }
        Ok(())
    }

    fn poll_capture(
        &self,
        source: &mut CaptureSource,
        report: &mut Report,
        prior: Option<i64>,
        plan: &CapturePlan,
        window: &CaptureWindow<'_>,
    ) -> windows::core::Result<LivePoll<CapturedFrame>> {
        #[cfg(target_arch = "aarch64")]
        if self.live.prompt_open() {
            return self.poll_prompt(source, report, prior, plan, window);
        }
        report.poll_live_frame(
            || Instant::now() < window.stop,
            |report| {
                source.with_frame(
                    report,
                    plan.established_control,
                    || {
                        let permit = self.admit()?;
                        Ok(
                            (Instant::now() < window.stop && !self.live.desktop_blocked(None))
                                .then_some(permit),
                        )
                    },
                    |source, (frame, acquired), relative, report| {
                        // Keep the actual dequeue instant even on fallback.
                        // Eligibility uses a fresh, paired QPC and clock sample.
                        let counter = qpc()?;
                        let checked = Instant::now();
                        let timing = match self.source_epoch.check_dequeued(
                            window,
                            DequeuedFrame {
                                relative,
                                prior,
                                qpc: counter,
                                at: checked,
                            },
                            qpc,
                            Instant::now,
                            std::thread::sleep,
                        )? {
                            Ok(timing) => timing,
                            Err(reason) => return reject_frame(reason),
                        };
                        if plan.skip_queued(timing.frame_end, Instant::now) {
                            return Ok(Some(LiveCandidate::SourceTimeRejected(
                                SourceTimeRejection::InsufficientBootstrapTime,
                            )));
                        }
                        // `copy` asks separately before allocation and
                        // GPU submission. Preserve a typed local refusal
                        // across its native error boundary; a real GPU or
                        // lease-close error still travels as an error.
                        let refused = Cell::new(None);
                        let copied = source.copy(
                            frame,
                            // The earlier input limits admission through window,
                            // not the lifetime of a submitted GPU copy. Recheck
                            // that input before the next MFT poll.
                            timing.frame_end,
                            &|| {
                                timing.admit_copy(window, Instant::now).map_err(|reason| {
                                    refused.set(Some(reason));
                                    unexpected("live GPU admission refused")
                                })
                            },
                            report,
                        );
                        if let Some(reason) = refused.get() {
                            return reject_frame(reason);
                        }
                        copied?;
                        let sample = CapturedFrame {
                            relative,
                            acquired: *acquired,
                            capture_us: timing.capture_us,
                            frame_end: timing.frame_end,
                        };
                        Ok(Some(if timing.recovered_short_lead() {
                            LiveCandidate::RecoveredShortLead(sample)
                        } else {
                            LiveCandidate::Copied(sample)
                        }))
                    },
                )
            },
        )
    }

    // Preserve the last verified stage on cancellation. The interrupted
    // operation is reported in transfer, never as a WGC or MFT malfunction.
    fn capture_error(&self, report: &mut Report, error: Error) -> String {
        if self.live.desktop_cancellation().is_some() {
            evidence("live WGC/D3D11 capture", error)
        } else {
            capture_error(report, error)
        }
    }

    fn encoding_error(&self, report: &mut Report, error: impl Display) -> String {
        if self.live.desktop_cancellation().is_some() {
            evidence(encoder_label(report), error)
        } else {
            encoding_error(report, error)
        }
    }

    fn frames(
        &self,
        source: &mut CaptureSource,
        encoder: &mut HardwareEncoder<'_, '_>,
        writer: &mut ProducerWriter,
        report: &mut Report,
        measurements: &mut EncoderEvidence,
        progress: &mut CaptureProgress,
    ) -> std::result::Result<(), FrameFailure> {
        let mut stop = progress.bootstrap.map_or(progress.stop, Recovery::deadline);
        let rate = view(report).requested_fps;
        let cadence = rate.period();
        let mut prefetched = None;
        let desktop = view(report).until_disconnect;
        let mut renew_at = Instant::now();
        let mut panel_at = renew_at;
        loop {
            self.current()
                .map_err(|error| self.capture_error(report, error))?;
            let now = Instant::now();
            if now >= stop {
                break;
            }
            // Catch same-size topology changes too. Do not query CCD on
            // every frame or while the ordinary desktop is suspended.
            if *crate::desktop_pipe::MANAGED
                && now >= panel_at
                && self
                    .desktop_available()
                    .map_err(|e| self.capture_error(report, e))?
                && !self.live.prompt_open()
            {
                #[cfg(target_arch = "aarch64")]
                if !desktop::session_active() {
                    self.live.pause_desktop();
                    return Err(capture_error(
                        report,
                        unexpected("ordinary Windows session is no longer active"),
                    )
                    .into());
                }
                self.check_panel()
                    .map_err(|e| self.capture_error(report, e))?;
                panel_at = now + Duration::from_millis(250);
            }
            if desktop && now >= renew_at && progress.bootstrap.is_none() {
                if !self.live.control_responsive(now) {
                    return Err("desktop control owner stalled".to_string().into());
                }
                crate::supervisor::desktop_progress()
                    .map_err(|error| evidence("desktop supervisor disconnected", error))?;
                renew_at = now + Duration::from_secs(5);
                progress.stop = now + crate::supervisor::DESKTOP_GRACE;
                stop = progress.stop;
            }
            #[cfg(target_arch = "aarch64")]
            if !self
                .desktop_available()
                .map_err(|e| self.capture_error(report, e))?
            {
                prefetched = None;
                self.pause_capture(source, stop, progress, report)
                    .map_err(|e| self.capture_error(report, e))?;
                continue;
            }
            let plan = progress.pace.plan(
                self.access,
                view(report).first_frame_published,
                progress.bootstrap.is_some(),
                stop,
            );
            let stall = plan.stall;
            if now >= stall {
                return Err(
                    capture_error(report, unexpected("WGC stalled without a fresh frame")).into(),
                );
            }
            if now < progress.next {
                let sleep_end = if progress.bootstrap.is_some() {
                    progress.next.min(stop)
                } else {
                    progress.next
                };
                std::thread::sleep(sleep_end.saturating_duration_since(now).min(POLL));
                continue;
            }
            let window = CaptureWindow {
                live: self.live,
                before_epoch: self.before_epoch,
                stop,
                stall,
            };
            let (frame, after_copy) = if let Some(frame) = prefetched.take() {
                frame
            } else {
                let empty_before = view(report).capture_empty_polls;
                let received_before = report.capture_frames_received;
                let sample = self
                    .poll_capture(source, report, progress.last_source_time, &plan, &window)
                    .map_err(|error| self.capture_error(report, error))?;
                // A refused first or second dequeue closes any lease and
                // returns Stopped. A desktop cut is not the trial deadline.
                if self.live.desktop_blocked(None) {
                    continue;
                }
                match sample {
                    LivePoll::Stopped => break,
                    LivePoll::Pending => {
                        if plan.established_control {
                            let now = Instant::now();
                            if report.capture_frames_received != received_before
                                && progress.pace.invalid_stream(now)
                            {
                                return Err(capture_error(
                                    report,
                                    unexpected("WGC kept producing unusable frame timestamps"),
                                )
                                .into());
                            }
                            // A prompt has no WGC pool to solicit.
                            if view(report).capture_empty_polls != empty_before
                                && !self.live.prompt_open()
                            {
                                let action = progress.pace.empty(now, stop);
                                self.quiet_capture(source, action, stop, progress, report)
                                    .map_err(|error| self.capture_error(report, error))?;
                            }
                        }
                        let remaining = stop.min(stall).saturating_duration_since(Instant::now());
                        if !remaining.is_zero() {
                            std::thread::sleep(POLL.min(remaining));
                        }
                        continue;
                    }
                    LivePoll::Copied(sample) => (sample, Instant::now()),
                }
            };
            let CapturedFrame {
                relative,
                acquired,
                capture_us,
                frame_end,
            } = frame;
            progress.last_source_time = Some(relative);
            if report.capture_frames_copied == 1 {
                report.capture =
                    Stage::succeeded("WGC frame copied and released; full window not yet verified");
            }
            // Pace from the selected lease, not the previous deadline. A
            // slow encode or idle interval never builds up catch-up credit.
            progress.next = acquired + cadence;
            let source_at = frame_end - FRAME_AGE;
            progress
                .pace
                .copied(source_at, acquired, after_copy, &mut view(report).timing);
            // Preserve the original copy instant for telemetry; a prefetched
            // picture may have waited for the previous AU to publish.
            let native_end = progress
                .bootstrap
                .map_or(frame_end, |r| r.deadline().min(frame_end));
            let prepare_end = plan.prepare_until(frame_end).min(stop);
            if now.max(after_copy) >= prepare_end
                || !self
                    .desktop_available()
                    .map_err(|e| self.capture_error(report, e))?
            {
                continue;
            }
            let texture = source
                .owned
                .as_ref()
                .expect("successful copy owns a texture");
            let stamp = crate::stream::Stamp {
                capture_us,
                duration_us: rate.duration_us(),
            };
            let prepared = {
                let window = InputWindow {
                    live: self.live,
                    frame_end: prepare_end,
                    recovery_end: progress.bootstrap.map(Recovery::deadline),
                    now: Instant::now,
                };
                if source.gpu_input {
                    encoder.prepare_gpu(texture, stamp, window, measurements)
                } else {
                    let Some(rows) = window
                        .map(
                            || try_map_capture(&source.context, texture).map_err(|e| e.to_string()),
                            std::thread::sleep,
                        )
                        .map_err(|error| self.encoding_error(report, error))?
                    else {
                        continue;
                    };
                    encoder.prepare_live(&rows, stamp, window, measurements)
                }
                .map_err(|error| self.encoding_error(report, error))?
            };
            if !matches!(prepared, Preparation::ExpiredAtCredit) {
                report.converted_frames += 1;
                report.conversion_path.get_or_insert_with(|| {
                    if source.gpu_input {
                        GPU_CONVERSION.into()
                    } else {
                        "LIVE_CPU_STAGING_BGRA8_TO_NV12_BT709_LIMITED (RAM only)".into()
                    }
                });
            }
            let live = view(report);
            let expiry = if progress.bootstrap.is_some() {
                &mut live
                    .active_recovery()
                    .expect("successor bootstrap")
                    .pre_input_expiry
            } else {
                &mut live.pre_input_expiry
            };
            let Some(input) = prepared.into_input(expiry) else {
                continue;
            };
            self.current()
                .map_err(|error| evidence("before native reservation", error))?;
            if !self
                .desktop_available()
                .map_err(|e| self.capture_error(report, e))?
            {
                continue;
            }
            let after_conversion = Instant::now();
            if after_conversion >= prepare_end {
                continue;
            }
            if self.access == Access::Control && !self.live.reserve_picture(capture_us) {
                continue;
            }
            let sequence = writer
                .begin(stamp)
                .map_err(|error| evidence("reserve live reference", error))?;
            if progress.bootstrap.is_some() {
                view(report)
                    .active_recovery()
                    .expect("successor bootstrap")
                    .bootstrap = Some(BootstrapTiming {
                    source_to_dequeue_us: acquired
                        .checked_duration_since(source_at)
                        .map(|d| d.as_micros() as u64),
                    source_to_reservation_us: after_conversion.duration_since(source_at).as_micros()
                        as u64,
                    source_to_output_us: None,
                    avcc_bytes: None,
                });
            }
            let mut next = Prefetch::for_submission(
                rate,
                plan.established_control && source.gpu_input,
                sequence,
                progress.next,
                native_end,
            );
            let produced = encoder
                .encode_admitted(
                    input,
                    native_end,
                    measurements,
                    || {
                        writer
                            .check_submission()
                            .map_err(EncoderAdmission::Writer)?;
                        let now = Instant::now();
                        if now >= frame_end {
                            return Err(EncoderAdmission::Native(unexpected(
                                "source freshness expired before encoder work",
                            )));
                        }
                        if now >= native_end {
                            return Err(EncoderAdmission::Native(unexpected(
                                "recovery deadline expired before encoder work",
                            )));
                        }
                        self.admit().map_err(EncoderAdmission::Native)
                    },
                    || {
                        next.on_idle(&window, report, Instant::now, |bounded, report| {
                            if !self.desktop_available()? {
                                return Ok(LivePoll::Pending);
                            }
                            self.poll_capture(
                                source,
                                report,
                                progress.last_source_time,
                                &plan,
                                bounded,
                            )
                        })
                    },
                )
                .map_err(|error| match error {
                    EncodeFailure::Native(error) if matches!(next, Prefetch::Failed) => {
                        FrameFailure::Terminal(self.capture_error(report, error))
                    }
                    error => {
                        if matches!(error, EncodeFailure::SubmittedAge)
                            && let Some((start, end)) = measurements.last_input
                        {
                            view(report)
                                .timing
                                .submitted_expiries
                                .push(SubmittedExpiry {
                                    generation: writer.scope().video_generation,
                                    sequence,
                                    process_input_us: end.duration_since(start).as_micros() as u64,
                                    after_input_us: end.elapsed().as_micros() as u64,
                                    prefetch_copied: matches!(next, Prefetch::Copied(..)),
                                });
                        }
                        FrameFailure::from_encode(error, |error| {
                            self.encoding_error(
                                report,
                                error.into_native(|error| unexpected(&error.to_string())),
                            )
                        })
                    }
                })?;
            let (keyframe, au_bytes) = measure_output(
                report,
                writer.scope().video_generation,
                sequence,
                stamp,
                &produced,
            )
            .map_err(|error| encoding_error(report, error))?;
            let after_encode = Instant::now();
            view(report).record_picture(
                keyframe,
                au_bytes,
                after_encode.duration_since(after_conversion).as_micros() as u64,
                sequence,
            );
            if progress.bootstrap.is_some() {
                let recovery = view(report).active_recovery().expect("successor bootstrap");
                let timing = recovery.bootstrap.as_mut().expect("reserved bootstrap");
                timing.source_to_output_us =
                    Some(after_encode.duration_since(source_at).as_micros() as u64);
                timing.avcc_bytes = Some(au_bytes);
            }
            if sequence == 0 {
                report.encoding = Stage::succeeded(match view(report).codec {
                    VideoCodec::H264 => {
                        report
                            .h264_sample_layout
                            .get_or_insert_with(|| "avcc".into());
                        "first hardware AVCC output validated; drain not yet verified"
                    }
                    VideoCodec::Hevc => {
                        report
                            .hevc_sample_layout
                            .get_or_insert_with(|| "hvcc".into());
                        "first hardware HEVC Main output validated; drain not yet verified"
                    }
                });
            }
            self.current()
                .map_err(|error| evidence("before live publish", error))?;
            let timing = PublishTiming {
                frame_end,
                after_copy,
                after_conversion,
            };
            let publish = timing.publish_frame(
                view(report),
                Instant::now,
                |end| sleep_until(AsyncInstant::from_std(end)),
                writer,
                produced,
            );
            let publish = async {
                publish.await.map_err(|error| {
                    if let PublishError::Work(error) | PublishError::WorkAfterPending(error) =
                        &error
                    {
                        self.live.writer_error(error);
                    }
                    FrameFailure::from_publish(error)
                })
            };
            let result = if let Some(recovery) = progress.bootstrap {
                // Keep the outer cancellation wake, but do not disguise an
                // observed work failure as a late successful completion.
                self.runtime
                    .block_on(bounded(
                        recovery.deadline(),
                        "publish successor config and IDR",
                        async { publish.await.map_err(FrameFailure::detail) },
                    ))
                    .map_err(FrameFailure::from)
            } else {
                self.runtime.block_on(publish)
            };
            if let Err(error) = result {
                if let Some(failure) = &mut view(report).publish_failure {
                    failure.at_dequeue_slack_ns = frame_end
                        .checked_duration_since(acquired)
                        .and_then(|remaining| remaining.as_nanos().try_into().ok());
                }
                return Err(error);
            }
            if progress.bootstrap.is_some() {
                self.current()
                    .map_err(|error| evidence("after successor bootstrap", error))?;
            }
            if sequence == 0 && self.access == Access::Control {
                let monitor = report
                    .selected_monitor_index
                    .and_then(|index| report.monitors.get(index))
                    .ok_or_else(|| "missing selected input display".to_owned())?;
                self.live.publish_monitor(
                    monitor,
                    source.monitor.0.addr(),
                    (source.size.Width, source.size.Height),
                )?;
            }
            let bootstrap = progress.bootstrap.take().is_some();
            let live = view(report);
            live.timing.published(
                source_at,
                after_copy,
                after_conversion,
                after_encode,
                Instant::now(),
            );
            live.published(capture_us, bootstrap);
            if self.access == Access::Control {
                self.live.published_picture(frame_end, progress.stop);
            }
            if bootstrap {
                stop = progress.stop;
            }
            // Every failure/retirement above drops the speculative metadata.
            // No sequence, timing watermark or input authority for that copy
            // is advanced while this submission is outstanding.
            prefetched = next.after_publish();
        }
        if progress.bootstrap.is_some() {
            return Err("recovery ended before successor bootstrap publication"
                .to_owned()
                .into());
        }
        if desktop {
            return Err("desktop worker missed its progress deadline"
                .to_owned()
                .into());
        }
        self.current()
            .map_err(|error| evidence("at live capture deadline", error))?;
        view(report).capture_deadline_reached = true;
        let live = view(report);
        if live.final_frames_published() < 2
            || !matches!((live.first_capture_us, live.last_capture_us), (Some(first), Some(last)) if last > first)
            || (self.access == Access::View
                && Instant::now() >= progress.pace.stall_deadline(false, stop))
        {
            return Err(capture_error(
                report,
                unexpected("no sustained live frame progression before capture deadline"),
            )
            .into());
        }
        Ok(())
    }
}

fn reject_frame<T>(reason: CaptureRejection) -> windows::core::Result<Option<LiveCandidate<T>>> {
    Ok(Some(match reason {
        CaptureRejection::SourceTime(reason) => LiveCandidate::SourceTimeRejected(reason),
        CaptureRejection::Stopped | CaptureRejection::DesktopPaused => {
            LiveCandidate::PastCaptureWindow
        }
        CaptureRejection::Stalled => return Err(unexpected("WGC stalled without a fresh frame")),
        CaptureRejection::Revoked => {
            return Err(unexpected("authenticated control authority ended"));
        }
    }))
}

fn qpc() -> windows::core::Result<i64> {
    let mut counter = 0;
    // SAFETY: the installed SDK takes one writable LARGE_INTEGER output.
    unsafe { QueryPerformanceCounter(&mut counter)? };
    Ok(counter)
}

fn qpc_frequency() -> windows::core::Result<i64> {
    let mut frequency = 0;
    // SAFETY: the installed SDK takes one writable LARGE_INTEGER output.
    unsafe { QueryPerformanceFrequency(&mut frequency)? };
    Ok(frequency)
}

fn live_size(size: windows::Graphics::SizeInt32) -> windows::core::Result<(u16, u16)> {
    let dimension = |value| {
        u16::try_from(value)
            .ok()
            .filter(|n| *n > 0 && n.is_multiple_of(2))
            .ok_or_else(|| unexpected("live dimensions must be positive, even, and fit in u16"))
    };
    let (w, h) = (dimension(size.Width)?, dimension(size.Height)?);
    crate::codec::BgraLayout::packed(u32::from(w), u32::from(h)).map_err(unexpected)?;
    Ok((w, h))
}

pub(super) fn check_source_size(
    source: &CaptureSource,
    size: windows::Graphics::SizeInt32,
) -> windows::core::Result<()> {
    if size.Width != source.size.Width || size.Height != source.size.Height {
        return Err(unexpected(
            "live monitor resized; fixed generation cannot continue",
        ));
    }
    Ok(())
}

fn capture_error(report: &mut Report, error: Error) -> String {
    let detail = evidence("live WGC/D3D11 capture", error);
    report.capture = Stage::failed(&detail);
    detail
}

fn encoder_label(report: &mut Report) -> &'static str {
    crate::report::live_boundary::encoder_label(view(report).codec)
}

fn encoding_error(report: &mut Report, error: impl Display) -> String {
    let detail = evidence(encoder_label(report), error);
    report.encoding = Stage::failed(&detail);
    detail
}
