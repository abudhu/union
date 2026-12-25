//! Main-thread scheduler shared by the opt-in fixture and paired live commands.
//! One decoder owner, one replaceable image and at most one active Sharp job per window.
//! Never run either command as a package test; async deadlines cannot interrupt
//! native AppKit or VideoToolbox calls.
use std::{
    future::{Future, poll_fn},
    pin::{Pin, pin},
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, Instant as WallInstant},
};

use tokio::{
    sync::{Notify, mpsc, oneshot, watch},
    task::JoinHandle,
    time::{Instant, sleep, sleep_until, timeout},
};
use union_client_macos::{
    h264::AccessUnit,
    native::{DISCONNECT, HandoffReport, PairedInput, WindowPresentation},
    presentation::{EnqueueAttempt, PresentationOutput, PresentationReport},
    stream::{
        Event, StreamReport, VideoConsumer,
        live::{DecoderGate, LaneEnd},
    },
    view_timing::ViewerTiming,
};
use union_core::{
    session::{ClientUpdate, INITIAL_GENERATION, LAST_VIEW_GENERATION},
    video::VideoScope,
    wire::{CAP_INPUT, CAP_VIDEO, ViewFinished},
};
use union_net::{
    ClientConnection, DataStreams, PresentationAuthority, SessionFailure, VideoReader,
};

use crate::ConnectMode;
use crate::connect_view::Desktop;
use crate::loopback::{
    FIXTURE, FIXTURE_BYTES, PICTURES, SHA256, check_decode, connect_pair, local_pair,
    pinned_fixture, prepare_sender, send_prepared,
};

mod input_lab;
pub(crate) use input_lab::run_input;

const PLAYBACK_LIMIT: Duration = Duration::from_secs(8);
const JOIN_LIMIT: Duration = Duration::from_secs(2);
// Host video FIN and its subsequent bounded control write each have 2 s.
const CONFIRM_LIMIT: Duration = Duration::from_secs(4);
const RECOVERY_LIMIT: Duration = Duration::from_secs(5);
const RESTARTS: usize = (LAST_VIEW_GENERATION - INITIAL_GENERATION) as usize;
const TICK: Duration = Duration::from_millis(4);
const LAST_IMAGE_INTERVAL: Duration = Duration::from_millis(100);
struct DecoderReport {
    stream: StreamReport,
    eof_observed_at: Option<WallInstant>,
    result: Result<(), String>,
}

type DecoderExit = Result<DecoderReport, String>;
type DecoderJob = JoinHandle<DecoderExit>;
type Outcome = (usize, StreamReport, PresentationReport);

#[derive(Default)]
pub(crate) struct ViewReport {
    pub(crate) control: Option<HandoffReport>,
    pub(crate) clipboard: Option<union_net::text::TextStats>,
    pub(crate) image_clipboard_requested: bool,
    pub(crate) file_clipboard_requested: bool,
    pub(crate) playback_audio_requested: bool,
    initial_pause: Option<(Instant, u64, u32)>,
    fixture_sent: Option<usize>,
    pub(crate) eof_observed_at: Option<WallInstant>,
    pub(crate) recoveries: [Option<RecoveryReport>; RESTARTS],
    pub(crate) restart_failure: Option<RestartFailure>,
    pub(crate) host_finished: Option<ViewFinished>,
    pub(crate) decode: Option<StreamReport>,
    pub(crate) present: PresentationReport,
    pub(crate) timing: ViewerTiming,
    pub(crate) elapsed: Duration,
    pub(crate) window_disposed: bool,
    pub(crate) decoder_joined: bool,
    pub(crate) endpoint_idle: bool,
    pub(crate) cleanup_failed: bool,
    pub(crate) transport_timeout: bool,
}

// Set only at the failing operation, never from the presence of a recovery
// report: control, input, window and shutdown can fail independently.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RestartFailure {
    Reset,
    Notice,
    Retirement,
    Flush,
    Accept,
    Handoff,
    DecoderStart,
    BeforeFirstEnqueue,
    Deadline,
}

#[derive(Default)]
pub(crate) struct RecoveryReport {
    pub(crate) reset_observed: bool,
    pub(crate) notice_verified: bool,
    pub(crate) retired: Option<StreamReport>,
    pub(crate) retired_enqueued: usize,
    pub(crate) retired_quiescent: bool,
    pub(crate) renderer_flushed: bool,
    pub(crate) successor_lane_accepted: bool,
    pub(crate) gap: Option<Duration>,
}

impl ViewReport {
    pub(crate) fn final_enqueued(&self) -> Option<usize> {
        self.recoveries
            .iter()
            .flatten()
            .try_fold(self.present.enqueued, |n, r| {
                n.checked_sub(r.retired_enqueued)
            })
    }
}

pub(crate) fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(stringify)
}

pub(crate) fn stringify(error: impl std::fmt::Display) -> String {
    error.to_string()
}

// Preserve the primary failure and any independent cleanup failure.
pub(crate) fn settled<T>(
    work: Result<T, String>,
    cleanup: Result<(), String>,
) -> Result<T, String> {
    match (work, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(e), Ok(())) | (Ok(_), Err(e)) => Err(e),
        (Err(e), Err(close)) => Err(format!("{e}; cleanup: {close}")),
    }
}

pub(crate) async fn accept_video(data: DataStreams) -> Result<VideoReader, String> {
    data.accept()
        .await
        .map_err(stringify)?
        .into_video()
        .map_err(stringify)
}

pub(crate) fn run() -> Result<String, String> {
    let units = pinned_fixture()?;
    let runtime = runtime()?;
    let work = runtime.block_on(exchange(&units));
    // On a join deadline, this explicit CLI returns failure and exits. A
    // blocking VT call cannot be canceled; dropping the runtime normally
    // would wait for that call forever. No path reports quiescence if unjoined.
    runtime.shutdown_timeout(Duration::ZERO);
    let (sent, decode, present) = work?;
    check_decode(sent, &decode)?;
    if present.enqueued != sent || decode.replaced_images != 0 {
        return Err(format!(
            "ordered window enqueue gate failed: sent={sent}, {present:?}; {decode:?}"
        ));
    }
    let n = decode.native;
    Ok(format!(
        concat!(
            "{{\"ok\":true,\"mode\":\"own_window_typed_loopback\",\"source\":\"LOCAL_MAC_SYNTHETIC\",",
            "\"fixture\":{},\"fixture_bytes\":{},\"fixture_sha256\":{},\"width\":640,\"height\":360,",
            "\"host_sent\":{},\"frames_received\":{},\"submitted\":{},\"decoded\":{},\"replaced_completed_images\":{},",
            "\"enqueued\":{},\"renderer_backpressure\":{},\"displayed_image_observations\":{},\"renderer_consumed_frames\":null,",
            "\"hardware_required\":true,\"hardware_verified\":true,\"software_fallback\":false,",
            "\"retained_images\":{},\"released_images\":{},\"shutdown_quiescent\":true,\"clean_eof\":true,",
            "\"decoder_joined\":true,\"host_joined\":true,\"endpoints_idle\":true,\"loopback_mtls\":true,",
            "\"presentation_verified\":false,\"photons_verified\":false,\"windows_interoperability_verified\":false,",
            "\"bindings\":\"OFFLINE_SDK_BRIDGE_NOT_OBJC2\"}}"
        ),
        crate::quote(FIXTURE),
        FIXTURE_BYTES,
        crate::quote(SHA256),
        sent,
        decode.received,
        decode.submitted,
        n.decoded,
        decode.replaced_images,
        present.enqueued,
        present.renderer_backpressure,
        present.displayed_image_observations,
        n.retained,
        n.released,
    ))
}

async fn exchange(units: &[AccessUnit]) -> Result<Outcome, String> {
    let (listener, identity, pin) = local_pair()?;
    let work = async {
        let (host, control) = connect_pair(&listener, &identity, &pin).await?;
        let outgoing = host.data();
        let (host_end, (report, video)) =
            tokio::join!(host.run(), run_fixture(control, outgoing, units));
        let video = video.and_then(|()| {
            Ok((
                report.fixture_sent.ok_or("fixture sender not joined")?,
                report.decode.ok_or("decoder not joined")?,
                report.present,
            ))
        });
        settled(video, host_end.map_err(|e| format!("host control: {e}")))
    }
    .await;
    settled(work, listener.shutdown().await.map_err(stringify))
}

fn check_live_finish(report: &ViewReport) -> Result<bool, String> {
    // Host evidence and local EOF/drain may arrive in either order. Local
    // admission-to-EOF time is a diagnostic only, never host capture time.
    let Some(decode) = report.decode.as_ref() else {
        return Ok(false);
    };
    let n = decode.native;
    let frames = decode.received;
    if !decode.clean_eof || report.eof_observed_at.is_none() {
        return Err("view ended without typed video EOF".into());
    }
    let enqueued = report.final_enqueued();
    if enqueued.is_none_or(|n| n < 2 || n.checked_add(decode.replaced_images) != Some(frames))
        || (report.control.is_none() && decode.replaced_images != 0)
        || decode.keyframes == 0
        || decode.submitted != frames
        || decode.completed != frames
        || n.decoded != frames
        || n.callbacks != frames
        || n.retained != frames
        || n.sample_waits != frames
        || !n.hardware_verified
        || !decoder_quiescent(decode)
        || n.callback_errors != 0
        || n.callback_panics != 0
        || n.queue_overflow != 0
    {
        return Err("ordered hardware decode/enqueue or decoder shutdown gate failed".into());
    }
    if report.recoveries.iter().enumerate().any(|(index, slot)| {
        let Some(r) = slot else { return false };
        // A failed bootstrap has no enqueue gap. Its replacement must
        // independently complete the same retirement and final gates.
        let interrupted = index == 0
            && report.control.is_some()
            && r.successor_lane_accepted
            && report.recoveries[1].as_ref().is_some_and(|next| {
                next.retired_enqueued == 0
                    && next.retired.is_some_and(|s| s.received == 0)
                    && next.successor_lane_accepted
            });
        (r.gap.is_none() && !interrupted)
            || r.retired.is_none()
            || !r.notice_verified
            || !r.retired_quiescent
            || !r.renderer_flushed
    }) {
        return Err("successor did not complete verified video recovery".into());
    }
    let Some(host) = report.host_finished else {
        return Ok(false);
    };
    if !host.is_full_trial()
        || (report.control.is_none()
            && host.requested_seconds != union_core::wire::FULL_VIEW_SECONDS)
    {
        return Err("host did not confirm a full capture interval for this mode".into());
    }
    if u64::try_from(frames) != Ok(host.frames_published) {
        return Err("host published count does not match ordered decode/enqueue".into());
    }
    Ok(true)
}

pub(crate) fn decoder_quiescent(decode: &StreamReport) -> bool {
    let n = decode.native;
    n.final_drain_ok
        && n.invalidation_completed
        && n.retained == n.released
        && n.callback_after_close == 0
}

async fn run_fixture(
    mut control: ClientConnection,
    outgoing: DataStreams,
    units: &[AccessUnit],
) -> (ViewReport, Result<(), String>) {
    let mut report = ViewReport::default();
    let mut worker = None;
    let work = async {
        let ((writer, clock), reader) = timeout(JOIN_LIMIT, async {
            tokio::try_join!(prepare_sender(outgoing), accept_video(control.data()))
        })
        .await
        .map_err(|_| "open typed video lane deadline")??;
        let (mut window, output) = WindowPresentation::new(&reader)?;
        let (stop, cancelled) = oneshot::channel();
        let ack = Arc::new(Notify::new());
        let worker_ack = ack.clone();
        let driver = tokio::runtime::Handle::current();
        worker = Some(tokio::task::spawn_blocking(move || {
            driver.block_on(decode(reader, output, worker_ack, cancelled))
        }));
        let result = drive_fixture(
            &mut window,
            &mut control,
            &mut worker,
            &ack,
            send_prepared(writer, clock, units),
            &mut report,
        )
        .await;
        report.present = window.report();
        window.stop();
        drop(stop);
        settled(result, window.close())
    }
    .await;
    let (decoder_end, client_end) =
        tokio::join!(join_decoder(worker, &mut report), control.shutdown());
    (
        report,
        settled(settled(work, decoder_end), client_end.map_err(stringify)),
    )
}

async fn join_decoder(worker: Option<DecoderJob>, report: &mut ViewReport) -> Result<(), String> {
    if let Some(worker) = worker {
        let joined = tokio::select! {
            biased;
            () = sleep(JOIN_LIMIT) => return Err(
                "decoder join deadline; native teardown unverified (VT calls cannot be interrupted)".into(),
            ),
            joined = worker => joined,
        };
        collect_decoder(joined, report)?;
    }
    Ok(())
}

fn collect_decoder(
    joined: Result<DecoderExit, tokio::task::JoinError>,
    report: &mut ViewReport,
) -> Result<(), String> {
    report.decoder_joined = true;
    let decode = joined.map_err(|e| format!("decoder task: {e}"))??;
    report.decode = Some(decode.stream);
    report.eof_observed_at = decode.eof_observed_at;
    decode.result
}

// Poll on the actively driven runtime with a real task context. Pending is
// data in the outer result, not a drain/restart of the in-flight operation.
async fn poll_once<T>(mut op: impl FnMut(&mut Context<'_>) -> Poll<T>) -> Poll<T> {
    poll_fn(|cx| Poll::Ready(op(cx))).await
}

async fn drive_fixture(
    window: &mut WindowPresentation,
    control: &mut ClientConnection,
    worker: &mut Option<DecoderJob>,
    ack: &Notify,
    send: impl Future<Output = Result<usize, String>>,
    report: &mut ViewReport,
) -> Result<(), String> {
    let mut send = pin!(send);
    let mut acknowledged = 0;
    let mut tail_until = None;
    let deadline = Instant::now() + PLAYBACK_LIMIT;
    let check_time = || {
        if Instant::now() >= deadline {
            Err("typed window playback deadline".to_string())
        } else {
            Ok(())
        }
    };
    loop {
        check_time()?;
        if !window.pump_events()? {
            return Err("probe window closed or no longer visible".into());
        }
        check_time()?;
        if let Poll::Ready(update) = poll_once(|cx| control.poll_receive(cx)).await {
            return Err(match update {
                Ok(update) => {
                    format!("unexpected control update in fixed fixture probe: {update:?}")
                }
                Err(error) => format!("client control closed or failed: {error}"),
            });
        }
        if control.live_info().is_none() {
            return Err("client control no longer live".into());
        }
        if let Some(task) = worker.as_mut()
            && let Poll::Ready(joined) = poll_once(|cx| Pin::new(&mut *task).poll(cx)).await
        {
            *worker = None;
            collect_decoder(joined, report)?;
        }
        if report.fixture_sent.is_none()
            && let Poll::Ready(count) = poll_once(|cx| send.as_mut().poll(cx)).await
        {
            report.fixture_sent = Some(count?);
        }
        check_time()?;
        window.service(control)?;
        let enqueued = window.report().enqueued;
        check_time()?;
        if report.fixture_sent.is_some() && report.decode.is_some() {
            return Ok(());
        }
        if enqueued > acknowledged {
            let now = Instant::now();
            if enqueued < PICTURES || now >= *tail_until.get_or_insert(now + LAST_IMAGE_INTERVAL) {
                acknowledged = enqueued;
                ack.notify_one();
            }
        }
        sleep(TICK).await;
    }
}

async fn decode(
    reader: VideoReader,
    output: PresentationOutput,
    ack: Arc<Notify>,
    mut cancelled: oneshot::Receiver<()>,
) -> DecoderExit {
    let mut consumer = VideoConsumer::with_presentation(reader, output)?;
    let result = loop {
        let next = tokio::select! {
            biased;
            _ = &mut cancelled => break Ok(()),
            next = consumer.receive() => next,
        };
        match next {
            Err(error) => break Err(format!("decoder: {error}; {:?}", consumer.report())),
            Ok(None) => break Ok(()), // Native drain and lane EOF completed.
            Ok(Some(Event::Configured)) => (),
            Ok(Some(Event::Decoded(_))) => {
                // No second output queue: wait for the one pending image to be
                // enqueued before decoding the next compressed AU, or retire.
                tokio::select! {
                    biased;
                    _ = &mut cancelled => break Ok(()),
                    () = ack.notified() => (),
                }
            }
        }
    };
    // A canceled receive's guard already retired it, but the explicit,
    // idempotent retirement here retrieves any previously recorded error.
    let result = result.and_then(|()| {
        consumer
            .retire()
            .map_err(|e| format!("decoder teardown: {e}"))
    });
    Ok(DecoderReport {
        stream: consumer.report(),
        eof_observed_at: consumer.eof_observed_at(),
        result,
    })
}

pub(crate) async fn run_live(
    mut control: ClientConnection,
    deadline: Instant,
    options: &crate::ViewOptions,
    mut desktop: Option<crate::connect_view::Desktop<'_>>,
    audio: Option<std::sync::Arc<crate::audio::Controls>>,
) -> (ViewReport, Result<(), String>) {
    let crate::ViewOptions {
        placement,
        mode,
        clipboard,
        images,
        files,
        ..
    } = *options;
    let admitted = WallInstant::now();
    let mut report = ViewReport {
        control: (mode == ConnectMode::Control).then(HandoffReport::default),
        image_clipboard_requested: images.enabled(),
        file_clipboard_requested: files.enabled(),
        playback_audio_requested: audio.is_some(),
        ..Default::default()
    };
    let mut worker = None;
    let mut recovery = None;
    let mut window = None;
    let work = async {
        let info = control.live_info().ok_or("view admission is no longer live")?;
        let expected = match mode {
            ConnectMode::View => CAP_VIDEO,
            ConnectMode::Control => CAP_VIDEO | CAP_INPUT,
        };
        if info.capabilities != expected || info.generation != INITIAL_GENERATION || control.lease_id().is_some() {
            return Err("paired admission must match the requested capabilities, generation one and no lease".into());
        }
        let initial = VideoScope {
            session_id: info.session, control_generation: INITIAL_GENERATION, video_generation: INITIAL_GENERATION,
        };
        let state = recovery.insert(Recovery {
            owner: control.presentation_authority(), lane: initial, deadline, started: None,
            initial_accepted: false,
        });
        let reader = {
            let reader = initial_video(
                desktop.as_ref(), deadline, accept_video(control.data()),
                |cx| control.poll_receive(cx).map(|update| {
                    apply_live_control(&control, state, &mut report, update).map(|_| ())
                }),
            ).await?;
            if let Poll::Ready(update) = poll_once(|cx| control.poll_receive(cx)).await {
                apply_live_control(&control, state, &mut report, update)?;
            }
            state.check_time(&mut report, Instant::now())?;
            if control.presentation_authority().current_scope() != Some(initial) {
                return Err("client control no longer owns the initial video scope".into());
            }
            state.check_reader(&reader.presentation_authority(), reader.scope(), initial)?;
            state.initial_accepted = true;
            reader
        };
        Desktop::check(desktop.as_ref())?;
        let mut input = None;
        let (created, output) = match mode {
            ConnectMode::View => WindowPresentation::new_live(&reader, placement)?,
            ConnectMode::Control => {
                let (mut adapter, window, output) = PairedInput::open(&reader, &control, placement, report.initial_pause.take())?;
                if clipboard.enabled() {
                    adapter.enable_clipboard(&control, clipboard);
                }
                if files.enabled() { adapter.enable_file_clipboard(&control, files); }
                if images.enabled() { adapter.enable_clipboard_images(&control, images); }
                input = Some(adapter);
                (window, output)
            }
        };
        let window = window.insert(created);
        let worker = worker.insert(LiveWorker::spawn(reader, output, mode == ConnectMode::Control));
        let _audio = audio.and_then(|controls| {
            crate::audio::Owner::spawn(control.data().playback_reader()?, controls,
                desktop.as_ref().map(Desktop::lifetime)).ok()
        });
        let result = drive_live(window, &mut control, state, worker, &mut report, &mut input, desktop.as_mut()).await;
        report.control = input.as_ref().map(PairedInput::report);
        report.clipboard = input.as_ref().and_then(PairedInput::clipboard_stats);
        report.elapsed = report.eof_observed_at.unwrap_or_else(WallInstant::now).duration_since(admitted);
        report.present = window.report();
        // Snapshot even on failed playback, before shutdown adds any delay.
        report.timing = window.timing();
        report.timing.final_quic_rtt = Some(control.transport_rtt());
        result
    }.await;
    report.transport_timeout = desktop.is_some()
        && mode == ConnectMode::Control
        && work.is_err()
        && control.transport_timed_out();
    let local_disconnect = desktop.is_some()
        && work.as_ref().is_err_and(|e| {
            e == DISCONNECT || e == "view window closed or no longer visible; trial incomplete"
        });
    // A cancelled in-flight control frame already sent a failure close.
    // Do not tell the launcher that this was an orderly reconnect point.
    let work = if local_disconnect && control.live_info().is_none() {
        Err("control interrupted before desktop disconnect".into())
    } else {
        work
    };
    let local = window
        .zip(worker.as_mut())
        .zip(recovery.as_mut())
        .map(|((window, worker), state)| (window, worker, state));
    finish_live(
        work,
        report,
        admitted,
        local,
        WindowPresentation::stop,
        WindowPresentation::close,
        |incomplete| {
            let wait = if incomplete && !local_disconnect {
                Err(control.abort_view())
            } else {
                Ok(control.disconnect_view())
            };
            async move {
                match wait {
                    Err(idle) => idle.await,
                    Ok(idle) => idle.await,
                }
            }
        },
    )
    .await
}

async fn finish_live<
    A: Eq,
    R: Send + 'static,
    W,
    Idle: Future<Output = Result<(), SessionFailure>>,
>(
    work: Result<(), String>,
    mut report: ViewReport,
    admitted: WallInstant,
    mut local: Option<(W, &mut LiveWorker<R>, &mut Recovery<A>)>,
    stop: impl FnOnce(&mut W),
    close: impl FnOnce(W) -> Result<(), String>,
    shutdown: impl FnOnce(bool) -> Idle,
) -> (ViewReport, Result<(), String>) {
    // Signal before either the typed reader loses transport authority or
    // an in-flight native completion loses its presentation slot.
    if let Some((_, worker, _)) = &mut local {
        worker.stop();
    }
    let mut decoder = None;
    let dispose = |work| {
        let Some((mut window, worker, state)) = local else {
            return work;
        };
        stop(&mut window);
        let close = close(window);
        report.window_disposed = close.is_ok();
        report.cleanup_failed |= close.is_err();
        decoder = Some((worker, state));
        settled(work, close)
    };
    let (work, idle) = if work.is_err() {
        // Withdraw local authority before image release or native close. Do
        // not wait for endpoint idle before stopping the decoder and window.
        let idle = shutdown(true);
        (dispose(work), idle)
    } else {
        let work = dispose(work);
        let idle = shutdown(work.is_err());
        (work, idle)
    };
    if report.elapsed == Duration::ZERO {
        report.elapsed = admitted.elapsed();
    }
    // Keep the main runtime driving while joining. A successful drive already
    // collected the final worker; any failure aborts control, not a normal FIN.
    let cleanup = async {
        if let Some((worker, state)) = decoder {
            let joined = worker.join(&mut report).await;
            // A playback failure already in the queue isn't a failed drain.
            let events = collect_live_events(worker, state, &mut report, false);
            settled(joined, events)
        } else {
            Ok(())
        }
    };
    let (decoder_end, client_end) = tokio::join!(cleanup, idle);
    report.endpoint_idle = client_end.is_ok();
    report.cleanup_failed |= client_end.is_err();
    (
        report,
        settled(settled(work, decoder_end), client_end.map_err(stringify)),
    )
}

async fn initial_video<T>(
    desktop: Option<&Desktop<'_>>,
    deadline: Instant,
    accepting: impl Future<Output = Result<T, String>>,
    mut control: impl FnMut(&mut Context<'_>) -> Poll<Result<(), String>>,
) -> Result<T, String> {
    tokio::pin!(accepting);
    loop {
        tokio::select! {
            biased;
            () = Desktop::closed(desktop) => return Err(DISCONNECT.into()),
            () = sleep_until(deadline) => return Err("view deadline awaiting typed video lane".into()),
            update = poll_fn(&mut control) => update?,
            reader = &mut accepting => {
                let reader = reader?;
                Desktop::check(desktop)?;
                return Ok(reader);
            }
        }
    }
}

// A pending release or desktop pulse is allowed to wait for the wire. On
// cancellation stop intake before dropping that write (which retires the
// connection). The same fence runs inside the transport's input eligibility
// callback, including for several immediately ready writes in one flush.
async fn write_live(
    desktop: Option<&Desktop<'_>>,
    gate: &LaneGate,
    send: impl AsyncFnOnce(&dyn Fn() -> bool) -> Result<(), SessionFailure>,
) -> Result<(), String> {
    let vetoed = std::cell::Cell::new(false);
    let connected = || {
        if desktop.is_some_and(Desktop::disconnected) {
            gate.cancel();
            vetoed.set(true);
            return false;
        }
        true
    };
    let mut work = pin!(send(&connected));
    tokio::select! {
        biased;
        () = Desktop::closed(desktop) => {
            gate.cancel();
            Err(DISCONNECT.into())
        }
        result = &mut work => match result {
            Ok(()) => Desktop::check(desktop),
            Err(SessionFailure::LocalInputVeto) if vetoed.get() => Err(DISCONNECT.into()),
            Err(error) => Err(format!("paired input: {error}")),
        }
    }
}

fn apply_live_control(
    control: &ClientConnection,
    state: &mut Recovery<PresentationAuthority>,
    report: &mut ViewReport,
    update: Result<ClientUpdate, SessionFailure>,
) -> Result<bool, String> {
    let owner = control.presentation_authority();
    state.apply_control(
        report,
        &owner,
        owner.current_scope(),
        update,
        Instant::now(),
    )
}

fn poll_live(
    control: &mut ClientConnection,
    input: &mut Option<PairedInput>,
    cx: &mut Context<'_>,
) -> Poll<Result<ClientUpdate, SessionFailure>> {
    match input {
        Some(input) => input.poll_control(control, cx),
        None => control.poll_receive(cx),
    }
}

async fn drive_live(
    window: &mut WindowPresentation,
    control: &mut ClientConnection,
    state: &mut Recovery<PresentationAuthority>,
    worker: &mut LiveWorker,
    report: &mut ViewReport,
    input: &mut Option<PairedInput>,
    mut desktop: Option<&mut crate::connect_view::Desktop<'_>>,
) -> Result<(), String> {
    let mut accepting = None;
    let mut confirm_until = None;
    loop {
        state.check_time(report, Instant::now())?;
        if let Some(app) = desktop.as_deref_mut() {
            if input.is_some() {
                if app.tick(Instant::now(), &mut state.deadline)?
                    && report.host_finished.is_none()
                    && report.decode.is_none()
                    && state.pending(report).is_none()
                    && control.lease_id().is_none()
                {
                    write_live(Some(app), &worker.gate, async |_| {
                        control.desktop_pulse().await
                    })
                    .await?;
                }
            } else {
                Desktop::check(Some(app))?;
            }
        }
        if input.is_none() {
            if !window.pump_events()? {
                return Err("view window closed or no longer visible; trial incomplete".into());
            }
            Desktop::check(desktop.as_deref())?;
        }
        let now = Instant::now();
        state.check_time(report, now)?;
        if confirm_until.is_some_and(|at| now >= at) {
            return Err("deadline awaiting host view confirmation after decode drain".into());
        }
        let owner = control.presentation_authority();
        if !worker
            .poll_inputs(
                state,
                report,
                &owner,
                || owner.current_scope(),
                |cx| poll_live(control, input, cx),
            )
            .await?
        {
            if let Some(input) = input {
                input.turn(window, control, false, state.wait_for_hover(report), || {
                    !desktop.as_deref().is_some_and(Desktop::disconnected)
                })?;
                Desktop::check(desktop.as_deref())?;
            }
            sleep_until((Instant::now() + TICK).min(state.stop_at())).await;
            continue;
        }

        if let Some(input) = input {
            let recovering = state.pending(report).is_some();
            if recovering && report.host_finished.is_none() {
                input.retire_video(window, state.lane);
            }
            let rendering = report.decode.is_none() && !recovering;
            input.turn(
                window,
                control,
                rendering,
                report.host_finished.is_none(),
                || !desktop.as_deref().is_some_and(Desktop::disconnected),
            )?;
            Desktop::check(desktop.as_deref())?;
            if rendering {
                worker.observe_presentation(state, report, window.report(), Instant::now())?;
            }
            // AppKit can take time. Recheck the same persistent cursor and
            // any decoder retirement before sending the native batch. Do not
            // pass a terminal, old image or generation into another turn.
            if let Poll::Ready(update) = poll_once(|cx| input.poll_control(control, cx)).await
                && apply_live_control(control, state, report, update)?
            {
                worker.gate.retire();
            }
            collect_live_events(worker, state, report, true)?;
            state.check_time(report, Instant::now())?;
            // Notice or reset could have arrived while AppKit was pumping.
            if state.pending(report).is_some() && report.host_finished.is_none() {
                input.retire_video(window, state.lane);
            }
            write_live(desktop.as_deref(), &worker.gate, async |connected| {
                input
                    .flush(
                        window,
                        control,
                        state.stop_at(),
                        state.pending(report).is_none() && report.decode.is_none(),
                        connected,
                    )
                    .await
            })
            .await?;
        }

        if report.decode.is_some() {
            // No renderer service after final EOF: the host may confirm before
            // or after EOF and no old lane's cancellation counts as EOF.
            let finished = check_live_finish(report).inspect_err(|_| {
                if state.started.is_some() {
                    report.restart_failure = Some(RestartFailure::BeforeFirstEnqueue);
                }
            })?;
            if finished && report.decoder_joined {
                // Reject another already-ready control update before a normal close.
                if let Poll::Ready(update) = poll_once(|cx| poll_live(control, input, cx)).await {
                    apply_live_control(control, state, report, update)?;
                }
                state.check_time(report, Instant::now())?;
                if control.presentation_authority().current_scope() != Some(state.current(report)) {
                    return Err("client control no longer owns the final scope".into());
                }
                return Ok(());
            }
            confirm_until.get_or_insert_with(|| state.deadline.min(Instant::now() + CONFIRM_LIMIT));
        } else if let Some(recovery) = state.pending_mut(report) {
            if !recovery.renderer_flushed {
                match window.quiesce(control) {
                    Ok(flushed) => recovery.renderer_flushed = flushed,
                    Err(error) => {
                        report.restart_failure = Some(RestartFailure::Flush);
                        return Err(error);
                    }
                }
            }
            state.check_time(report, Instant::now())?;
            if state.can_start_successor(report) {
                let accept =
                    accepting.get_or_insert_with(|| Box::pin(accept_video(control.data())));
                if let Poll::Ready(reader) = poll_once(|cx| accept.as_mut().poll(cx)).await {
                    let reader = state.accept_successor(report, reader, Instant::now())?;
                    Desktop::check(desktop.as_deref())?;
                    worker
                        .advance(
                            state,
                            report,
                            &reader.presentation_authority(),
                            reader.scope(),
                            reader,
                        )
                        .inspect_err(|_| report.restart_failure = Some(RestartFailure::Handoff))?;
                    accepting = None;
                }
            }
        } else if input.is_none() {
            state.check_time(report, Instant::now())?;
            window.service(control)?;
            worker.observe_presentation(state, report, window.report(), Instant::now())?;
        }
        // Poll a submitted Metal job sooner so that finishing just after an
        // AppKit turn doesn't routinely cost another full input interval.
        let rendering = state.pending(report).is_none()
            && report.decode.is_none()
            && matches!(
                window.report().last_attempt,
                Some(EnqueueAttempt::Started(_))
            );
        let tick = Instant::now()
            + if rendering {
                Duration::from_millis(1)
            } else {
                TICK
            };
        let wake = confirm_until.unwrap_or(tick).min(state.stop_at()).min(tick);
        // A decoded frame shouldn't wait for the next input polling tick.
        // No video or input is admitted here; both go through the next turn.
        tokio::select! {
            biased;
            () = sleep_until(wake) => (),
            () = worker.gate.frame_ready.notified() => (),
        }
    }
}

fn collect_live_events<A: Eq, R>(
    worker: &mut LiveWorker<R>,
    state: &mut Recovery<A>,
    report: &mut ViewReport,
    driving: bool,
) -> Result<(), String> {
    let mut result = Ok(());
    while let Ok(event) = worker.events.try_recv() {
        let observed = match event {
            WorkerEvent::Reset { scope, at } if driving => {
                state.reset(report, scope, at).inspect_err(|_| {
                    report.restart_failure.get_or_insert(RestartFailure::Reset);
                })
            }
            WorkerEvent::Reset { scope, at } => {
                // Keep diagnostic evidence even if the primary failure (e.g.
                // operator close) won before the main loop dispatched it.
                if scope == state.lane
                    && let Ok(r) = state.start(report, at)
                {
                    r.reset_observed = true;
                }
                Ok(())
            }
            WorkerEvent::End(end) => state.record_end(report, end, driving),
        };
        result = settled(result, observed);
    }
    result
}

// This state has no transport or renderer operations. Only the authenticated
// control cursor may set notice_verified; a reset can start the clock, never
// authorize a successor. `owner` equality is local identity, not wire equality.
struct Recovery<A> {
    owner: A,
    // The decoder's scope. Control can be one step ahead during retirement.
    lane: VideoScope,
    deadline: Instant,
    started: Option<Instant>,
    initial_accepted: bool,
}

impl<A: Eq> Recovery<A> {
    fn index(&self) -> usize {
        (self.lane.control_generation - INITIAL_GENERATION) as usize
    }

    fn pending<'a>(&self, report: &'a ViewReport) -> Option<&'a RecoveryReport> {
        report.recoveries.get(self.index())?.as_ref()
    }

    fn pending_mut<'a>(&self, report: &'a mut ViewReport) -> Option<&'a mut RecoveryReport> {
        report.recoveries.get_mut(self.index())?.as_mut()
    }

    fn current(&self, report: &ViewReport) -> VideoScope {
        if self.pending(report).is_some_and(|r| r.notice_verified) {
            self.successor()
        } else {
            self.lane
        }
    }

    fn successor(&self) -> VideoScope {
        VideoScope {
            control_generation: self.lane.control_generation + 1,
            video_generation: self.lane.video_generation + 1,
            ..self.lane
        }
    }

    // While rebinding, keep sampling native hover vetoes without rendering
    // or flushing input. The initial bind has no retired hover to preserve.
    fn wait_for_hover(&self, report: &ViewReport) -> bool {
        self.started.is_some() && report.host_finished.is_none()
    }

    fn stop_at(&self) -> Instant {
        self.started.map_or(self.deadline, |first| {
            self.deadline.min(first + RECOVERY_LIMIT)
        })
    }

    fn check_time(&self, report: &mut ViewReport, now: Instant) -> Result<(), String> {
        if now >= self.deadline {
            return Err("paired view session deadline".into());
        }
        if now >= self.stop_at() {
            report
                .restart_failure
                .get_or_insert(RestartFailure::Deadline);
            return Err(if self.pending(report).is_some_and(|r| !r.notice_verified) {
                "retired video reset without a verified generation notice before recovery deadline"
            } else {
                "video recovery deadline before successor's first enqueue"
            }
            .into());
        }
        Ok(())
    }

    fn start<'a>(
        &mut self,
        report: &'a mut ViewReport,
        at: Instant,
    ) -> Result<&'a mut RecoveryReport, String> {
        let index = self.index();
        if index >= RESTARTS {
            return Err("view generation budget exhausted".into());
        }
        if report.recoveries[index].is_none() {
            let retired_enqueued = report
                .final_enqueued()
                .ok_or("invalid retired video enqueue count")?;
            // The first interactive replacement can reset mid-IDR. Keep
            // the original clock; only an accepted lane with zero images
            // qualifies. A reset still cannot authorize the next scope.
            let interrupted = index == 1
                && report.control.is_some()
                && self.started.is_some()
                && retired_enqueued == 0
                && report.recoveries[0].as_ref().is_some_and(|r| {
                    r.notice_verified
                        && r.retired_quiescent
                        && r.renderer_flushed
                        && r.successor_lane_accepted
                        && r.gap.is_none()
                });
            if index != 0 && !interrupted && (self.started.is_some() || retired_enqueued < 2) {
                return Err("video recovery before two successor enqueues".into());
            }
            report.recoveries[index] = Some(RecoveryReport {
                retired_enqueued,
                ..RecoveryReport::default()
            });
        }
        self.started = Some(self.started.map_or(at, |first| first.min(at)));
        Ok(report.recoveries[index].as_mut().unwrap())
    }

    fn reset(
        &mut self,
        report: &mut ViewReport,
        scope: VideoScope,
        at: Instant,
    ) -> Result<(), String> {
        self.check_time(report, at)?;
        if scope != self.lane
            || !self.initial_accepted
            || report.decode.is_some()
            || (report.host_finished.is_some() && self.current(report) == self.lane)
        {
            return Err("unexpected retired-lane reset outside the live video scope".into());
        }
        let recovery = self.start(report, at)?;
        if recovery.reset_observed {
            return Err("duplicate retired-lane reset".into());
        }
        recovery.reset_observed = true;
        Ok(())
    }

    fn notice(
        &mut self,
        report: &mut ViewReport,
        owner: &A,
        scope: Option<VideoScope>,
        at: Instant,
    ) -> Result<(), String> {
        self.check_time(report, at)?;
        if *owner != self.owner
            || scope != Some(self.successor())
            || !self.initial_accepted
            || self.current(report) != self.lane
            || report.decode.is_some()
            || report.host_finished.is_some()
        {
            return Err(
                "unexpected generation notice outside a live lane or after its terminal".into(),
            );
        }
        self.start(report, at)?.notice_verified = true;
        Ok(())
    }

    fn record_end(
        &self,
        report: &mut ViewReport,
        lane: LiveLaneEnd,
        driving: bool,
    ) -> Result<(), String> {
        let DecoderReport {
            stream,
            eof_observed_at,
            result,
        } = lane.report;
        if lane.scope != self.lane || report.decode.is_some() {
            return Err("unexpected decoder end outside the live video scope".into());
        }
        let n = stream.native;
        let drained = decoder_quiescent(&stream);
        report.cleanup_failed |= lane.teardown_failed || (lane.configured && !drained);
        let quiescent =
            drained && n.callback_errors == 0 && n.callback_panics == 0 && n.queue_overflow == 0;
        if let Some(r) = self.pending_mut(report) {
            r.retired = Some(stream);
            let documented_retirement = match lane.end {
                LaneEnd::Reset => r.reset_observed,
                LaneEnd::Notice | LaneEnd::Stale => r.notice_verified,
                _ => false,
            };
            let interrupted = self.index() == 1 && r.retired_enqueued == 0;
            let empty = !lane.received_picture
                && stream.received == 0
                && stream.submitted == 0
                && stream.completed == 0;
            r.retired_quiescent = result.is_ok()
                && !lane.teardown_failed
                && documented_retirement
                && (!interrupted || empty)
                && if lane.configured {
                    quiescent
                } else {
                    self.lane.control_generation == INITIAL_GENERATION || (interrupted && empty)
                };
            result?;
            if !r.retired_quiescent
                && (driving || !matches!(lane.end, LaneEnd::Eof | LaneEnd::Cancelled))
            {
                if driving {
                    report
                        .restart_failure
                        .get_or_insert(RestartFailure::Retirement);
                }
                return Err(format!(
                    "video lane did not retire cleanly for recovery: {:?}",
                    lane.end
                ));
            }
        } else {
            report.decode = Some(stream);
            report.eof_observed_at = eof_observed_at;
            result?;
            if lane.end != LaneEnd::Eof && (driving || lane.end != LaneEnd::Cancelled) {
                if driving && lane.end == LaneEnd::Reset {
                    report.restart_failure.get_or_insert(RestartFailure::Reset);
                }
                return Err(format!(
                    "unexpected final lane end without typed EOF: {:?}",
                    lane.end
                ));
            }
        }
        if !driving && lane.configured && !quiescent {
            return Err("decoder teardown did not establish quiescence".into());
        }
        Ok(())
    }

    fn can_start_successor(&self, report: &ViewReport) -> bool {
        self.pending(report)
            .is_some_and(|r| r.notice_verified && r.retired_quiescent && r.renderer_flushed)
    }

    fn accept_successor<R>(
        &self,
        report: &mut ViewReport,
        reader: Result<R, String>,
        now: Instant,
    ) -> Result<R, String> {
        self.check_time(report, now)?;
        reader.map_err(|error| {
            report.restart_failure = Some(RestartFailure::Accept);
            format!("accept successor video lane: {error}")
        })
    }

    fn check_reader(
        &self,
        owner: &A,
        scope: VideoScope,
        expected: VideoScope,
    ) -> Result<(), String> {
        if *owner != self.owner || scope != expected {
            return Err(
                "typed lane did not match the verified scope and original local owner".into(),
            );
        }
        Ok(())
    }

    fn acknowledge_successor(
        &mut self,
        report: &mut ViewReport,
        now: Instant,
    ) -> Result<(), String> {
        self.check_time(report, now)?;
        if let Some(started) = self.started.take() {
            let r = report.recoveries[self.index() - 1].as_mut().unwrap();
            r.gap = Some(now.saturating_duration_since(started));
        }
        Ok(())
    }

    fn apply_control(
        &mut self,
        report: &mut ViewReport,
        owner: &A,
        scope: Option<VideoScope>,
        update: Result<ClientUpdate, SessionFailure>,
        now: Instant,
    ) -> Result<bool, String> {
        self.check_time(report, now)?;
        match update {
            Ok(ClientUpdate::InputReceipt(union_net::InputReceipt::DesktopUnavailable(
                through,
            ))) if !self.initial_accepted
                && report.control.is_some()
                && *owner == self.owner
                && scope == Some(self.lane)
                && report.host_finished.is_none() =>
            {
                let count = report
                    .initial_pause
                    .map_or(1, |(_, _, n)| n.saturating_add(1));
                report.initial_pause = Some((now, through, count));
                Ok(false)
            }
            Ok(ClientUpdate::GenerationChanged) => {
                self.notice(report, owner, scope, now).inspect_err(|_| {
                    report.restart_failure.get_or_insert(RestartFailure::Notice);
                })?;
                Ok(true) // wake/cancel the old decoder, including its enqueue wait
            }
            Ok(ClientUpdate::ViewFinished(view))
                if *owner == self.owner
                    && scope == Some(self.current(report))
                    && view.session == self.lane.session_id
                    && report.host_finished.is_none()
                    && self.pending(report).is_none_or(|r| r.notice_verified) =>
            {
                report.host_finished = Some(view);
                Ok(false)
            }
            Err(error) if report.host_finished.is_none() => Err(format!(
                "control closed or failed before host view confirmation: {error}"
            )),
            Err(error) => Err(format!("client control closed or failed: {error}")),
            Ok(update) => Err(format!(
                "unexpected control update in paired view: {update:?}"
            )),
        }
    }
}

struct LiveLaneEnd {
    scope: VideoScope,
    end: LaneEnd,
    received_picture: bool,
    configured: bool,
    teardown_failed: bool,
    report: DecoderReport,
}

impl LiveLaneEnd {
    fn is_retirement(&self) -> bool {
        matches!(self.end, LaneEnd::Notice | LaneEnd::Reset | LaneEnd::Stale)
    }
}

enum WorkerEvent {
    Reset { scope: VideoScope, at: Instant },
    End(LiveLaneEnd),
}

struct LaneGate {
    frame_ready: Arc<Notify>,
    presentation: watch::Sender<Option<EnqueueAttempt>>,
    stop: Option<watch::Sender<Option<LaneEnd>>>,
}

impl LaneGate {
    fn pair() -> (Self, DecoderGate) {
        let (stop, cancelled) = watch::channel(None);
        let (presentation, attempts) = watch::channel(None);
        let frame_ready = Arc::new(Notify::new());
        (
            Self {
                frame_ready: frame_ready.clone(),
                presentation,
                stop: Some(stop),
            },
            DecoderGate {
                frame_ready,
                presentation: attempts,
                stop: cancelled,
            },
        )
    }

    fn retire(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(Some(LaneEnd::Notice));
        }
    }

    fn cancel(&self) {
        if let Some(stop) = self.stop.as_ref() {
            let _ = stop.send(Some(LaneEnd::Cancelled));
        }
    }
}

struct LaneBind {
    bound: oneshot::Sender<()>,
    begin: oneshot::Receiver<()>,
}

impl LaneBind {
    async fn bind<T>(self, bind: impl FnOnce() -> Result<T, String>) -> Result<Option<T>, String> {
        // A successful owner-thread bind creates no native decoder. Wait for
        // the scheduler's first control poll before reading any old records.
        let consumer = bind()?;
        if self.bound.send(()).is_err() || self.begin.await.is_err() {
            return Ok(None); // Scheduler stopped; nothing was decoded.
        }
        Ok(Some(consumer))
    }
}

struct LiveWorker<R = VideoReader> {
    gate: LaneGate,
    lane_bound: Option<oneshot::Receiver<()>>,
    begin_lane: Option<oneshot::Sender<()>>,
    next: Option<mpsc::Sender<(R, DecoderGate, LaneBind)>>,
    events: mpsc::UnboundedReceiver<WorkerEvent>,
    job: Option<JoinHandle<Result<(), String>>>,
}

impl LiveWorker {
    fn spawn(reader: VideoReader, output: PresentationOutput, interactive: bool) -> Self {
        Self::start(move |binding, decoder_gate, successor, send| async move {
            // Construct and destroy the !Send consumer here. The live runtime
            // independently drives the reader, I/O and timers. Keep the core
            // receiver (including source timestamp watermark), not its old VT
            // session, across the explicit off-main retirement barrier.
            let initial = reader.scope();
            let Some(mut consumer) = binding
                .bind(|| {
                    decoder_gate
                        .if_running(|| VideoConsumer::with_presentation(reader, output))
                        .transpose()
                })
                .await?
                .flatten()
            else {
                return Ok(());
            };
            let mut scope = initial;
            Self::run_lanes(decoder_gate, successor, send, async |next, gate, events| {
                if let Some((reader, bind)) = next {
                    scope = reader.scope();
                    if bind
                        .bind(|| gate.if_running(|| consumer.advance(reader)).transpose())
                        .await?
                        .flatten()
                        .is_none()
                    {
                        return Ok(LiveLaneEnd {
                            scope,
                            end: LaneEnd::Cancelled,
                            received_picture: false,
                            configured: false,
                            teardown_failed: false,
                            report: DecoderReport {
                                stream: StreamReport::default(),
                                eof_observed_at: None,
                                result: Ok(()),
                            },
                        });
                    }
                }
                let send = events.clone();
                let playback = consumer
                    .play_live(gate, interactive, move || {
                        if scope.control_generation < LAST_VIEW_GENERATION {
                            let _ = send.send(WorkerEvent::Reset {
                                scope,
                                at: Instant::now(),
                            });
                        }
                    })
                    .await?;
                let stream = consumer.report();
                Ok(LiveLaneEnd {
                    scope,
                    end: playback.end,
                    received_picture: playback.received_picture,
                    configured: playback.configured,
                    teardown_failed: playback.teardown_failed,
                    report: DecoderReport {
                        stream,
                        eof_observed_at: consumer.eof_observed_at(),
                        result: playback
                            .result
                            .map_err(|error| format!("decoder: {error}; {stream:?}")),
                    },
                })
            })
            .await
        })
    }
}

impl<R: Send + 'static> LiveWorker<R> {
    async fn run_lanes(
        mut gate: DecoderGate,
        mut successor: mpsc::Receiver<(R, DecoderGate, LaneBind)>,
        events: mpsc::UnboundedSender<WorkerEvent>,
        mut run: impl AsyncFnMut(
            Option<(R, LaneBind)>,
            DecoderGate,
            &mpsc::UnboundedSender<WorkerEvent>,
        ) -> Result<LiveLaneEnd, String>,
    ) -> Result<(), String> {
        let mut reader = None;
        loop {
            let end = run(reader, gate, &events).await?;
            let retired = end.scope.control_generation < LAST_VIEW_GENERATION
                && end.is_retirement()
                && end.report.result.is_ok();
            if events.send(WorkerEvent::End(end)).is_err() || !retired {
                return Ok(());
            }
            let Some((next, fresh_gate, bind)) = successor.recv().await else {
                return Ok(());
            };
            reader = Some((next, bind));
            gate = fresh_gate;
        }
    }

    fn start<F: Future<Output = Result<(), String>>>(
        run: impl FnOnce(
            LaneBind,
            DecoderGate,
            mpsc::Receiver<(R, DecoderGate, LaneBind)>,
            mpsc::UnboundedSender<WorkerEvent>,
        ) -> F
        + Send
        + 'static,
    ) -> Self {
        let (gate, decoder_gate) = LaneGate::pair();
        let (bound, lane_bound) = oneshot::channel();
        let (begin_lane, begin) = oneshot::channel();
        let (next, successor) = mpsc::channel(1);
        // Bounded by construction: at most one reset and one end per lane.
        let (send, events) = mpsc::unbounded_channel();
        let driver = tokio::runtime::Handle::current();
        let job = tokio::task::spawn_blocking(move || {
            driver.block_on(run(
                LaneBind { bound, begin },
                decoder_gate,
                successor,
                send,
            ))
        });
        Self {
            gate,
            lane_bound: Some(lane_bound),
            begin_lane: Some(begin_lane),
            next: Some(next),
            events,
            job: Some(job),
        }
    }

    async fn poll_inputs<A: Eq>(
        &mut self,
        state: &mut Recovery<A>,
        report: &mut ViewReport,
        owner: &A,
        current_scope: impl Fn() -> Option<VideoScope>,
        read: impl FnMut(&mut Context<'_>) -> Poll<Result<ClientUpdate, SessionFailure>>,
    ) -> Result<bool, String> {
        // Polling control can advance authority. Bind each accepted reader
        // on the decoder owner first, even if the next notice is queued.
        // Pending leaves all cursor bytes and deadlines intact. AppKit and
        // the runtime keep pumping and we still check live owner and deadline.
        let bound = match &mut self.lane_bound {
            None => true,
            Some(ready) => match ready.try_recv() {
                Ok(()) => {
                    self.lane_bound = None;
                    true
                }
                Err(oneshot::error::TryRecvError::Empty) => false,
                Err(oneshot::error::TryRecvError::Closed) => {
                    // The join path retains the actual worker error as well.
                    if state.started.is_some() {
                        report.restart_failure = Some(RestartFailure::DecoderStart);
                    }
                    return Err("decoder exited before completing presentation bind".into());
                }
            },
        };
        if bound
            && let Poll::Ready(update) = poll_once(read).await
            && state.apply_control(report, owner, current_scope(), update, Instant::now())?
        {
            self.gate.retire();
        }
        if *owner != state.owner || current_scope() != Some(state.current(report)) {
            return Err("client control no longer owns the expected video scope".into());
        }
        self.poll_join(report).await.inspect_err(|_| {
            if state.started.is_some() && state.pending(report).is_none() {
                report.restart_failure = Some(RestartFailure::DecoderStart);
            }
        })?;
        collect_live_events(self, state, report, true)?;
        state.check_time(report, Instant::now())?;
        if bound && let Some(begin) = self.begin_lane.take() {
            begin
                .send(())
                .map_err(|_| "bound decoder exited before lane start")?;
        }
        Ok(bound)
    }

    fn observe_presentation<A: Eq>(
        &self,
        state: &mut Recovery<A>,
        report: &mut ViewReport,
        present: PresentationReport,
        now: Instant,
    ) -> Result<(), String> {
        let previous = report.present;
        report.present = present;
        if present.enqueued > previous.enqueued {
            state.acknowledge_successor(report, now)?;
            self.gate.presentation.send_replace(present.last_attempt);
        } else {
            state.check_time(report, now)?;
            // A newly pinned source can overlap one decode in Interactive.
            // Polling the same pending job never grants more look-ahead.
            if report.control.is_some()
                && matches!(present.last_attempt, Some(EnqueueAttempt::Started(_)))
                && present.last_attempt != previous.last_attempt
            {
                self.gate.presentation.send_if_modified(|last| {
                    if *last == present.last_attempt {
                        return false;
                    }
                    *last = present.last_attempt;
                    true
                });
            }
        }
        Ok(())
    }

    fn advance<A: Eq>(
        &mut self,
        state: &mut Recovery<A>,
        report: &mut ViewReport,
        owner: &A,
        scope: VideoScope,
        reader: R,
    ) -> Result<(), String> {
        if !state.can_start_successor(report) {
            return Err("successor handoff before verified retirement".into());
        }
        state.check_reader(owner, scope, state.successor())?;
        let (gate, decoder_gate) = LaneGate::pair();
        let (bound, ready) = oneshot::channel();
        let (start, begin) = oneshot::channel();
        self.next
            .as_ref()
            .ok_or("successor worker stopped")?
            .try_send((reader, decoder_gate, LaneBind { bound, begin }))
            .map_err(|_| "retired worker cannot receive successor")?;
        state.pending_mut(report).unwrap().successor_lane_accepted = true;
        self.lane_bound = Some(ready);
        self.begin_lane = Some(start);
        state.lane = scope;
        self.gate = gate;
        Ok(())
    }

    fn stop(&mut self) {
        self.gate.cancel();
        self.lane_bound.take();
        self.begin_lane.take();
        self.gate.stop.take();
        self.next.take();
    }

    // A joined worker can return a playback error (e.g. authority lost
    // during rebind). Native drain evidence travels on WorkerEvent::End.
    fn joined(
        report: &mut ViewReport,
        result: Result<Result<(), String>, tokio::task::JoinError>,
    ) -> Result<(), String> {
        report.decoder_joined = true;
        result.map_err(|error| {
            report.cleanup_failed = true;
            format!("decoder task: {error}")
        })?
    }

    async fn poll_join(&mut self, report: &mut ViewReport) -> Result<(), String> {
        if let Some(job) = &mut self.job
            && let Poll::Ready(end) = poll_once(|cx| Pin::new(&mut *job).poll(cx)).await
        {
            self.job = None;
            return Self::joined(report, end);
        }
        Ok(())
    }

    async fn join(&mut self, report: &mut ViewReport) -> Result<(), String> {
        if let Some(job) = self.job.take() {
            let result = tokio::select! {
                biased;
                () = sleep(JOIN_LIMIT) => {
                    report.cleanup_failed = true;
                    return Err("decoder join deadline; native teardown unverified (VT calls cannot be interrupted)".into());
                }
                result = job => result,
            };
            return Self::joined(report, result);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn launcher_close_fences_pending_and_simultaneously_ready_initial_video() {
        let (tx, _) = std::sync::mpsc::channel();
        let (app, lifetime) = Desktop::monitor(&tx);
        let deadline = Instant::now() + PLAYBACK_LIMIT;
        let mut wait = pin!(initial_video::<()>(
            Some(&app),
            deadline,
            std::future::pending(),
            |_| Poll::Pending
        ));
        assert!(poll_once(|cx| wait.as_mut().poll(cx)).await.is_pending());
        drop(lifetime);
        assert_eq!(wait.await.unwrap_err(), DISCONNECT);

        let (app, lifetime) = Desktop::monitor(&tx);
        let ready = async {
            drop(lifetime);
            Ok(())
        };
        assert_eq!(
            initial_video(Some(&app), deadline, ready, |_| Poll::Pending)
                .await
                .unwrap_err(),
            DISCONNECT
        );
    }

    #[tokio::test(start_paused = true)]
    async fn launcher_close_drops_pending_control_only_after_decoder_stop() {
        struct PendingControl<'a>(&'a DecoderGate);
        impl Drop for PendingControl<'_> {
            fn drop(&mut self) {
                assert_eq!(*self.0.stop.borrow(), Some(LaneEnd::Cancelled));
            }
        }
        let (tx, _) = std::sync::mpsc::channel();
        let (app, lifetime) = Desktop::monitor(&tx);
        let (gate, decoder) = LaneGate::pair();
        let mut send = pin!(write_live(Some(&app), &gate, async |_| {
            let _operation = PendingControl(&decoder);
            std::future::pending().await
        }));
        assert!(poll_once(|cx| send.as_mut().poll(cx)).await.is_pending());
        drop(lifetime);
        assert_eq!(timeout(TICK, send).await.unwrap().unwrap_err(), DISCONNECT);
        assert_eq!(
            write_live(Some(&app), &gate, async |_| {
                panic!("submitted the next batch after disconnect")
            })
            .await
            .unwrap_err(),
            DISCONNECT
        );
    }

    #[tokio::test]
    async fn launcher_close_between_edges_vetoes_submission_without_hiding_an_io_failure() {
        let (tx, _) = std::sync::mpsc::channel();
        for transport_error in [false, true] {
            let (app, lifetime) = Desktop::monitor(&tx);
            let (gate, decoder) = LaneGate::pair();
            let failure = write_live(Some(&app), &gate, async |connected| {
                assert!(connected());
                drop(lifetime);
                assert!(!connected());
                assert_eq!(*decoder.stop.borrow(), Some(LaneEnd::Cancelled));
                if transport_error {
                    Err(SessionFailure::Timeout)
                } else {
                    Err(SessionFailure::LocalInputVeto)
                }
            })
            .await
            .unwrap_err();
            if transport_error {
                assert!(failure.contains(&SessionFailure::Timeout.to_string()));
            } else {
                assert_eq!(failure, DISCONNECT);
            }
        }
    }

    #[test]
    fn join_preserves_failed_decoder_teardown_and_its_measurement() {
        let stats = StreamReport {
            received: 3,
            completed: 2,
            ..StreamReport::default()
        };
        let quit = Err("view window closed or no longer visible; trial incomplete".into());
        let mut report = ViewReport::default();
        let decoder = collect_decoder(
            Ok(Ok(DecoderReport {
                stream: stats,
                eof_observed_at: None,
                result: Err("decoder teardown failed".into()),
            })),
            &mut report,
        );
        assert_eq!(
            settled::<()>(quit, decoder).unwrap_err(),
            "view window closed or no longer visible; trial incomplete; cleanup: decoder teardown failed"
        );
        assert!(report.decoder_joined);
        let measured = report.decode.unwrap();
        assert_eq!((measured.received, measured.completed), (3, 2));
        assert!(!decoder_quiescent(&measured));
        assert!(report.eof_observed_at.is_none());
    }

    #[test]
    fn live_finish_requires_eof_full_duration_and_quiescent_ordered_decode() {
        use union_client_macos::stream::NativeStats;

        let decode = StreamReport {
            clean_eof: true,
            received: 2,
            submitted: 2,
            completed: 2,
            keyframes: 1,
            following_reference_pictures: 1,
            native: NativeStats {
                hardware_verified: true,
                callbacks: 2,
                decoded: 2,
                retained: 2,
                released: 2,
                sample_waits: 2,
                final_drain_ok: true,
                invalidation_completed: true,
                ..NativeStats::default()
            },
            ..StreamReport::default()
        };
        let presentation = PresentationReport {
            enqueued: 2,
            ..PresentationReport::default()
        };
        let full = ViewFinished {
            session: [3; 16],
            requested_seconds: 60,
            capture_elapsed_us: 60_000_000,
            frames_published: 2,
        };
        for host_first in [true, false] {
            let mut report = ViewReport {
                present: presentation,
                eof_observed_at: Some(WallInstant::now()),
                elapsed: Duration::from_secs(61),
                ..ViewReport::default()
            };
            if host_first {
                report.host_finished = Some(full);
            } else {
                report.decode = Some(decode);
            }
            assert_eq!(check_live_finish(&report), Ok(false));
            if host_first {
                report.decode = Some(decode);
            } else {
                report.host_finished = Some(full);
            }
            assert_eq!(check_live_finish(&report), Ok(true));
            report.host_finished = Some(ViewFinished {
                requested_seconds: 300,
                capture_elapsed_us: 300_000_000,
                ..full
            });
            assert!(check_live_finish(&report).is_err());
            report.control = Some(HandoffReport::default());
            assert_eq!(check_live_finish(&report), Ok(true));
            for incomplete in [
                ViewFinished {
                    capture_elapsed_us: 59_000_000,
                    ..full
                },
                ViewFinished {
                    requested_seconds: 59,
                    ..full
                },
                ViewFinished {
                    frames_published: 3,
                    ..full
                },
            ] {
                report.host_finished = Some(incomplete);
                assert!(
                    check_live_finish(&report).is_err(),
                    "accepted {incomplete:?}"
                );
            }
        }
        for bad in [
            StreamReport {
                clean_eof: false,
                ..decode
            },
            StreamReport {
                replaced_images: 1,
                ..decode
            },
            StreamReport {
                native: NativeStats {
                    released: 1,
                    ..decode.native
                },
                ..decode
            },
            StreamReport {
                native: NativeStats {
                    hardware_verified: false,
                    ..decode.native
                },
                ..decode
            },
            StreamReport {
                native: NativeStats {
                    invalidation_completed: false,
                    ..decode.native
                },
                ..decode
            },
            StreamReport::default(),
        ] {
            assert!(
                check_live_finish(&ViewReport {
                    host_finished: Some(full),
                    decode: Some(bad),
                    present: presentation,
                    eof_observed_at: Some(WallInstant::now()),
                    ..ViewReport::default()
                })
                .is_err(),
                "accepted {bad:?}"
            );
        }
        assert!(
            check_live_finish(&ViewReport {
                host_finished: Some(full),
                decode: Some(decode),
                eof_observed_at: Some(WallInstant::now()),
                present: PresentationReport {
                    enqueued: 1,
                    ..presentation
                },
                ..ViewReport::default()
            })
            .is_err()
        );
    }
}

#[cfg(test)]
#[path = "window_recovery_tests.rs"]
mod recovery_tests;
