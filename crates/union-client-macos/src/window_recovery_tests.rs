use super::*;
use std::cell::{Cell, RefCell};

#[derive(Default)]
struct TerminalCase {
    no_window: bool,
    prior_close: bool,
    primary: Option<&'static str>,
    disposal_error: bool,
    playback_error: bool,
    idle_error: bool,
}

fn finish_terminal(case: TerminalCase) -> (Vec<&'static str>, Result<(), String>) {
    runtime().unwrap().block_on(async {
        let admitted = WallInstant::now();
        let mut recovery = state(Instant::now());
        let (gate, decoder) = LaneGate::pair();
        let (_events, receive) = mpsc::unbounded_channel();
        let (release_worker, held_worker) = oneshot::channel();
        let job = case.playback_error.then(|| {
            tokio::spawn(async move {
                held_worker.await.unwrap();
                Err("successor scope no longer live".into())
            })
        });
        let mut worker = LiveWorker::<()> {
            gate,
            lane_bound: None,
            begin_lane: None,
            next: None,
            events: receive,
            job,
        };
        let (release_idle, held_idle) = oneshot::channel();
        let trace = RefCell::new(Vec::new());
        let first_close = Cell::new(case.prior_close.then_some("previous failure"));
        let observe = || {
            if first_close.get().is_some() {
                "retired"
            } else {
                "live"
            }
        };
        let idle_started = Cell::new(false);
        let idle_started = &idle_started;
        let finish = pin!(finish_live(
            case.primary.map_or(Ok(()), |error| Err(error.into())),
            ViewReport {
                decoder_joined: !case.no_window && !case.playback_error,
                ..ViewReport::default()
            },
            admitted,
            (!case.no_window).then_some(((), &mut worker, &mut recovery)),
            |&mut ()| trace.borrow_mut().extend(["window stop", observe()]),
            |()| {
                // This synchronous callback observes retirement before returning.
                // An idle wait must not delay close or the actual worker stop.
                assert!(!idle_started.get(), "idle was polled before disposal");
                assert!(decoder.stop.has_changed().is_err());
                trace.borrow_mut().extend(["window close", observe()]);
                if case.disposal_error {
                    Err("window disposal failed".into())
                } else {
                    Ok(())
                }
            },
            |incomplete| {
                if !case.no_window {
                    assert_eq!(
                        *decoder.stop.borrow(),
                        Some(LaneEnd::Cancelled),
                        "transport retired before decoder cancellation"
                    );
                }
                let close = if incomplete {
                    "incomplete close"
                } else {
                    "normal close"
                };
                if first_close.get().is_none() {
                    first_close.set(Some(close));
                    trace.borrow_mut().push(close);
                }
                async move {
                    idle_started.set(true);
                    held_idle.await.unwrap();
                    if case.idle_error {
                        Err(SessionFailure::Timeout)
                    } else {
                        Ok(())
                    }
                }
            },
        ));
        let mut finish = finish;
        assert!(poll_once(|cx| finish.as_mut().poll(cx)).await.is_pending());
        let before_idle = trace.borrow().clone();
        if case.playback_error {
            release_worker.send(()).unwrap();
        }
        release_idle.send(()).unwrap();
        let (report, result) = timeout(JOIN_LIMIT + JOIN_LIMIT, finish).await.unwrap();
        assert_eq!(*trace.borrow(), before_idle, "late/duplicate close");
        assert_eq!(
            report.window_disposed,
            !case.no_window && !case.disposal_error
        );
        assert_eq!(report.decoder_joined, !case.no_window);
        assert_eq!(report.endpoint_idle, !case.idle_error);
        assert_eq!(
            report.cleanup_failed,
            case.disposal_error || case.idle_error
        );
        if case.prior_close {
            assert_eq!(first_close.get(), Some("previous failure"));
        }
        (before_idle, result)
    })
}

#[test]
fn view_failure_retires_before_window_stop_and_disposal_without_waiting_for_idle() {
    let (trace, result) = finish_terminal(TerminalCase {
        primary: Some("drive failed"),
        disposal_error: true,
        playback_error: true,
        idle_error: true,
        ..TerminalCase::default()
    });
    assert_eq!(
        result.unwrap_err(),
        format!(
            "drive failed; cleanup: window disposal failed; cleanup: successor scope no longer live; cleanup: {}",
            SessionFailure::Timeout
        )
    );
    assert_eq!(
        trace,
        [
            "incomplete close",
            "window stop",
            "retired",
            "window close",
            "retired"
        ]
    );
}

#[test]
fn control_failure_winning_a_rebind_race_is_not_a_failed_shutdown() {
    let (_, outcome) = finish_terminal(TerminalCase {
        primary: Some("control closed"),
        playback_error: true,
        ..TerminalCase::default()
    });
    assert_eq!(
        outcome.unwrap_err(),
        "control closed; cleanup: successor scope no longer live"
    );
}

#[tokio::test]
async fn canceled_decoder_task_cannot_establish_quiescence() {
    let job = tokio::spawn(std::future::pending::<Result<(), String>>());
    job.abort();
    let mut report = ViewReport::default();
    let error = LiveWorker::<()>::joined(&mut report, job.await).unwrap_err();
    assert!(report.cleanup_failed && error.starts_with("decoder task:"));
}

#[test]
fn confirmed_view_disposes_before_its_single_normal_close() {
    let (trace, result) = finish_terminal(TerminalCase::default());
    assert_eq!(
        trace,
        [
            "window stop",
            "live",
            "window close",
            "live",
            "normal close"
        ]
    );
    assert_eq!(result, Ok(()));
}

#[test]
fn confirmed_view_disposal_error_closes_as_incomplete() {
    let (trace, result) = finish_terminal(TerminalCase {
        disposal_error: true,
        ..TerminalCase::default()
    });
    assert_eq!(
        trace,
        [
            "window stop",
            "live",
            "window close",
            "live",
            "incomplete close"
        ]
    );
    assert_eq!(result, Err("window disposal failed".into()));
}

#[test]
fn view_startup_failure_retires_without_a_window() {
    let (trace, result) = finish_terminal(TerminalCase {
        no_window: true,
        primary: Some("startup failed"),
        ..TerminalCase::default()
    });
    assert_eq!(trace, ["incomplete close"]);
    assert_eq!(result, Err("startup failed".into()));
}

#[test]
fn view_failure_does_not_replace_an_existing_close() {
    let (trace, result) = finish_terminal(TerminalCase {
        prior_close: true,
        primary: Some("control failed"),
        ..TerminalCase::default()
    });
    assert_eq!(trace, ["window stop", "retired", "window close", "retired"]);
    assert_eq!(result, Err("control failed".into()));
}

fn decoded(frames: usize, clean_eof: bool) -> StreamReport {
    use union_client_macos::stream::NativeStats;
    StreamReport {
        clean_eof,
        received: frames,
        submitted: frames,
        completed: frames,
        keyframes: 1,
        native: NativeStats {
            hardware_verified: true,
            callbacks: frames,
            decoded: frames,
            retained: frames,
            released: frames,
            sample_waits: frames,
            final_drain_ok: true,
            invalidation_completed: true,
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn final_lane_accounting_does_not_count_retired_enqueues() {
    let decode = decoded(2, true);
    let mut report = ViewReport {
        decode: Some(decode),
        eof_observed_at: Some(WallInstant::now()),
        present: PresentationReport {
            enqueued: 9,
            ..Default::default()
        },
        ..Default::default()
    };
    report.recoveries[0] = Some(RecoveryReport {
        retired_enqueued: 7,
        retired: Some(StreamReport {
            completed: 8,
            received: 9,
            ..Default::default()
        }),
        notice_verified: true,
        retired_quiescent: true,
        renderer_flushed: true,
        gap: Some(Duration::from_secs(1)),
        ..Default::default()
    });
    assert_eq!(report.final_enqueued(), Some(2));
    assert_eq!(
        check_live_finish(&report),
        Ok(false),
        "wait for typed receipt after final EOF"
    );
    report.host_finished = Some(ViewFinished {
        session: [3; 16],
        requested_seconds: 60,
        capture_elapsed_us: 60_000_000,
        frames_published: 2,
    });
    assert_eq!(check_live_finish(&report), Ok(true));
    let observed = report.eof_observed_at.take();
    assert!(
        check_live_finish(&report).is_err(),
        "native drain accounting is not EOF observation"
    );
    report.eof_observed_at = observed;
    let retired = report.recoveries[0].as_mut().unwrap().retired.take();
    assert!(
        check_live_finish(&report).is_err(),
        "recovery cannot omit the retired lane's measurements"
    );
    report.recoveries[0].as_mut().unwrap().retired = retired;
    report.host_finished.as_mut().unwrap().frames_published = 9;
    assert!(check_live_finish(&report).is_err());
}

#[test]
fn only_interactive_success_counts_replacements_separately_from_actual_enqueues() {
    let mut decode = decoded(8, true);
    decode.replaced_images = 6;
    let mut report = ViewReport {
        decode: Some(decode),
        eof_observed_at: Some(WallInstant::now()),
        present: PresentationReport {
            enqueued: 2,
            ..Default::default()
        },
        host_finished: Some(ViewFinished {
            session: [3; 16],
            requested_seconds: 60,
            capture_elapsed_us: 60_000_000,
            frames_published: 8,
        }),
        ..Default::default()
    };
    assert!(check_live_finish(&report).is_err(), "lossy view-only");
    report.control = Some(HandoffReport::default());
    assert_eq!(check_live_finish(&report), Ok(true));
    report.host_finished.as_mut().unwrap().frames_published = 2;
    assert!(check_live_finish(&report).is_err(), "host counted enqueues");
    report.host_finished.as_mut().unwrap().frames_published = 8;
    report.present.enqueued = 1;
    report.decode.as_mut().unwrap().replaced_images = 7;
    assert!(check_live_finish(&report).is_err(), "only one enqueue");
    report.present.enqueued = 2;
    assert!(check_live_finish(&report).is_err(), "double-counted image");
    report.decode.as_mut().unwrap().replaced_images = 5;
    assert!(check_live_finish(&report).is_err(), "missing image");
}

const FIRST: VideoScope = VideoScope {
    session_id: [3; 16],
    control_generation: 1,
    video_generation: 1,
};
const OWNER: u8 = 1;
const SECOND: VideoScope = VideoScope {
    control_generation: 2,
    video_generation: 2,
    ..FIRST
};
const THIRD: VideoScope = VideoScope {
    control_generation: 3,
    video_generation: 3,
    ..FIRST
};

fn second_lane(now: Instant, enqueued: usize) -> (Recovery<u8>, ViewReport) {
    let mut state = state(now);
    let mut report = ViewReport::default();
    report.present.enqueued = 1;
    state
        .notice(&mut report, &OWNER, Some(SECOND), now)
        .unwrap();
    state
        .record_end(&mut report, end(FIRST, LaneEnd::Notice), true)
        .unwrap();
    report.recoveries[0].as_mut().unwrap().renderer_flushed = true;
    assert!(state.can_start_successor(&report));
    state
        .pending_mut(&mut report)
        .unwrap()
        .successor_lane_accepted = true;
    state.lane = SECOND;
    if enqueued != 0 {
        report.present.enqueued += enqueued;
        state.acknowledge_successor(&mut report, now).unwrap();
    }
    (state, report)
}

#[test]
fn desktop_notice_before_initial_video_is_retained_only_for_control() {
    let now = Instant::now();
    let mut state = state(now);
    state.initial_accepted = false;
    let mut report = ViewReport::default();
    let notice = || {
        Ok(ClientUpdate::InputReceipt(
            union_net::InputReceipt::DesktopUnavailable(137),
        ))
    };
    assert!(
        state
            .apply_control(&mut report, &OWNER, Some(FIRST), notice(), now)
            .is_err()
    );
    report.control = Some(HandoffReport::default());
    assert!(
        !state
            .apply_control(&mut report, &OWNER, Some(FIRST), notice(), now)
            .unwrap()
    );
    assert_eq!(report.initial_pause, Some((now, 137, 1)));
    let second = Ok(ClientUpdate::InputReceipt(
        union_net::InputReceipt::DesktopUnavailable(211),
    ));
    assert!(
        !state
            .apply_control(&mut report, &OWNER, Some(FIRST), second, now)
            .unwrap()
    );
    assert_eq!(report.initial_pause, Some((now, 211, 2)));
    assert!(report.host_finished.is_none());
}

#[test]
fn later_reset_after_sixty_successor_enqueues_needs_a_fresh_notice_and_flush() {
    let now = Instant::now();
    let (mut state, mut report) = second_lane(now, 60);
    let reset = now + Duration::from_secs(3);
    assert_eq!(state.reset(&mut report, SECOND, reset), Ok(()));
    let mut retired = end(SECOND, LaneEnd::Reset);
    retired.configured = true;
    retired.report.stream = decoded(60, false);
    state.record_end(&mut report, retired, true).unwrap();
    assert!(!state.can_start_successor(&report));
    let due = reset + RECOVERY_LIMIT;
    assert_eq!(state.stop_at(), due);
    assert!(state.notice(&mut report, &OWNER, Some(THIRD), due).is_err());
    assert!(
        state
            .apply_control(&mut report, &OWNER, Some(SECOND), terminal(SECOND), reset)
            .is_err()
    );
    state
        .notice(&mut report, &OWNER, Some(THIRD), reset)
        .unwrap();
    assert!(!state.can_start_successor(&report));
    state.pending_mut(&mut report).unwrap().renderer_flushed = true;
    assert!(state.can_start_successor(&report));
}

#[test]
fn interrupted_interactive_bootstrap_needs_fresh_notice_flush_and_original_deadline() {
    let now = Instant::now();
    for reset_first in [true, false] {
        for configured in [true, false] {
            let (mut state, mut report) = second_lane(now, 0);
            report.control = Some(HandoffReport::default());
            let later = now + Duration::from_millis(250);
            if reset_first {
                state.reset(&mut report, SECOND, later).unwrap();
            } else {
                state
                    .notice(&mut report, &OWNER, Some(THIRD), later)
                    .unwrap();
            }
            assert_eq!(state.stop_at(), now + RECOVERY_LIMIT);
            assert!(state.notice(&mut report, &2, Some(THIRD), later).is_err());
            let mut retired = end(
                SECOND,
                if reset_first {
                    LaneEnd::Reset
                } else {
                    LaneEnd::Notice
                },
            );
            retired.configured = configured;
            if configured {
                retired.report.stream = decoded(0, false);
            }
            state.record_end(&mut report, retired, true).unwrap();
            assert!(!state.can_start_successor(&report));
            if reset_first {
                state
                    .notice(&mut report, &OWNER, Some(THIRD), later)
                    .unwrap();
            }
            assert!(!state.can_start_successor(&report));
            let r = state.pending_mut(&mut report).unwrap();
            r.renderer_flushed = true;
            assert!(state.can_start_successor(&report));
            state
                .pending_mut(&mut report)
                .unwrap()
                .successor_lane_accepted = true;
            state.lane = THIRD;
            report.present.enqueued += 2;
            state.acknowledge_successor(&mut report, later).unwrap();
            assert!(report.recoveries[0].as_ref().unwrap().gap.is_none());
            state
                .apply_control(&mut report, &OWNER, Some(THIRD), terminal(THIRD), later)
                .unwrap();
            let mut last = end(THIRD, LaneEnd::Eof);
            last.configured = true;
            last.report.stream = decoded(2, true);
            state.record_end(&mut report, last, true).unwrap();
            assert_eq!(check_live_finish(&report), Ok(true));
            assert_eq!(report.final_enqueued(), Some(2));
            report.recoveries[1].as_mut().unwrap().renderer_flushed = false;
            assert!(check_live_finish(&report).is_err());
        }
    }
}

#[test]
fn queued_successor_picture_prevents_empty_lane_recovery_even_before_decode() {
    let now = Instant::now();
    let (mut state, mut report) = second_lane(now, 0);
    report.control = Some(HandoffReport::default());
    state.reset(&mut report, SECOND, now).unwrap();
    let mut queued = end(SECOND, LaneEnd::Reset);
    queued.received_picture = true;
    assert!(state.record_end(&mut report, queued, true).is_err());
    assert!(!state.can_start_successor(&report));
}

#[tokio::test]
async fn third_notice_waits_for_second_reader_bind_without_rebasing_recovery() {
    let now = Instant::now();
    let (mut state, mut report) = second_lane(now, 0);
    state.lane = FIRST;
    report.control = Some(HandoffReport::default());
    let (gate, _old) = LaneGate::pair();
    let (next, mut handoffs) = mpsc::channel(1);
    let (_send, events) = mpsc::unbounded_channel();
    let mut worker = LiveWorker {
        gate,
        lane_bound: None,
        begin_lane: None,
        next: Some(next),
        events,
        job: None,
    };
    worker
        .advance(&mut state, &mut report, &OWNER, SECOND, SECOND)
        .unwrap();
    let (scope, mut decoder, bind) = handoffs.recv().await.unwrap();
    assert!(
        !worker
            .poll_inputs(
                &mut state,
                &mut report,
                &OWNER,
                || Some(SECOND),
                |_| panic!("notice polled before rebind")
            )
            .await
            .unwrap()
    );
    assert!(
        state.wait_for_hover(&report),
        "a slow rebind must not disarm a neutral hover"
    );
    let mut bound = pin!(bind.bind(|| Ok(scope)));
    assert!(poll_once(|cx| bound.as_mut().poll(cx)).await.is_pending());
    assert!(
        worker
            .poll_inputs(
                &mut state,
                &mut report,
                &OWNER,
                || Some(THIRD),
                |_| Poll::Ready(Ok(ClientUpdate::GenerationChanged))
            )
            .await
            .unwrap()
    );
    assert_eq!(bound.await.unwrap(), Some(SECOND));
    assert_eq!(decoder.stopped().await, LaneEnd::Notice);
    assert_eq!(state.stop_at(), now + RECOVERY_LIMIT);
    assert!(state.pending(&report).unwrap().notice_verified);
}

#[test]
fn interrupted_bootstrap_cannot_skip_a_received_frame_or_unverified_teardown() {
    let now = Instant::now();
    for frames in [0, 1] {
        let (mut state, mut report) = second_lane(now, 0);
        report.control = Some(HandoffReport::default());
        state.reset(&mut report, SECOND, now).unwrap();
        let mut retired = end(SECOND, LaneEnd::Reset);
        retired.configured = true;
        retired.report.stream = decoded(frames, false);
        retired.teardown_failed = frames == 0;
        assert!(state.record_end(&mut report, retired, true).is_err());
        assert!(
            state
                .notice(&mut report, &OWNER, Some(THIRD), now + RECOVERY_LIMIT)
                .is_err()
        );
        assert!(!state.can_start_successor(&report));
    }
    let (mut state, mut report) = second_lane(now, 1);
    report.control = Some(HandoffReport::default());
    assert!(state.reset(&mut report, SECOND, now).is_err());
}

#[test]
fn second_notice_requires_local_progress_exact_authority_and_live_deadline() {
    let now = Instant::now();
    for enqueued in [0, 1] {
        let (mut state, mut report) = second_lane(now, enqueued);
        assert!(state.notice(&mut report, &OWNER, Some(THIRD), now).is_err());
        assert!(state.reset(&mut report, SECOND, now).is_err());
        assert!(state.pending(&report).is_none());
        assert_eq!(report.final_enqueued(), Some(enqueued));
    }
    let (mut state, mut report) = second_lane(now, 2);
    for (owner, scope) in [
        (2, THIRD),
        (OWNER, SECOND),
        (OWNER, FIRST),
        (
            OWNER,
            VideoScope {
                session_id: [9; 16],
                ..THIRD
            },
        ),
        (
            OWNER,
            VideoScope {
                video_generation: 2,
                ..THIRD
            },
        ),
        (
            OWNER,
            VideoScope {
                control_generation: 4,
                video_generation: 4,
                ..THIRD
            },
        ),
    ] {
        assert!(state.notice(&mut report, &owner, Some(scope), now).is_err());
        assert!(state.pending(&report).is_none());
    }
    let deadline = state.deadline;
    let near = deadline - TICK;
    state
        .notice(&mut report, &OWNER, Some(THIRD), near)
        .unwrap();
    assert_eq!(state.stop_at(), deadline);
    assert!(
        state
            .notice(&mut report, &OWNER, Some(THIRD), near)
            .is_err()
    );
    assert!(state.reset(&mut report, FIRST, near).is_err());
    assert!(state.check_time(&mut report, deadline).is_err());
}

#[test]
fn second_retirement_requires_fresh_decoder_shutdown_not_eof_or_prior_evidence() {
    let now = Instant::now();
    for reason in [LaneEnd::Notice, LaneEnd::Eof, LaneEnd::Reset] {
        let (mut state, mut report) = second_lane(now, 2);
        state.notice(&mut report, &OWNER, Some(THIRD), now).unwrap();
        state.pending_mut(&mut report).unwrap().renderer_flushed = true;
        let mut retired = end(SECOND, reason);
        retired.configured = true;
        retired.report.stream = decoded(2, reason == LaneEnd::Eof);
        if reason == LaneEnd::Notice {
            retired.report.stream.native.invalidation_completed = false;
        }
        assert!(state.record_end(&mut report, retired, true).is_err());
        assert!(!state.can_start_successor(&report));
        assert!(report.eof_observed_at.is_none());
        assert!(report.recoveries[0].as_ref().unwrap().retired_quiescent);
    }
}

#[test]
fn live_worker_hands_off_twice_with_fresh_acks_and_separate_final_accounting() {
    worker_handoffs(false);
}

#[test]
fn second_decoder_rebind_failure_joins_without_final_decode_or_eof() {
    worker_handoffs(true);
}

fn worker_handoffs(fail_rebind: bool) {
    runtime().unwrap().block_on(async {
        timeout(Duration::from_secs(3), async {
            let mut state = state(Instant::now());
            let mut report = ViewReport::default();
            let (frame, mut ready) = mpsc::unbounded_channel();
            let mut worker =
                LiveWorker::<VideoScope>::start(move |binding, gate, next, events| async move {
                    binding.bind(|| Ok(())).await?.unwrap();
                    LiveWorker::run_lanes(gate, next, events, async |reader, mut gate, events| {
                        let scope = if let Some((scope, bind)) = reader {
                            bind.bind(|| {
                                if scope == THIRD && fail_rebind {
                                    Err("successor scope no longer live".into())
                                } else {
                                    Ok(scope)
                                }
                            })
                            .await?
                            .unwrap()
                        } else {
                            FIRST
                        };
                        let mut frames = 0;
                        let reason = loop {
                            let mut wait = pin!(gate.wait_enqueued(frames as u64));
                            assert!(
                                poll_once(|cx| wait.as_mut().poll(cx)).await.is_pending(),
                                "a retired permit acknowledged a new image"
                            );
                            frame.send(scope).unwrap();
                            if let Some(reason) = wait.await {
                                break reason;
                            }
                            frames += 1;
                            if scope == SECOND && frames == 60 {
                                events
                                    .send(WorkerEvent::Reset {
                                        scope,
                                        at: Instant::now(),
                                    })
                                    .unwrap();
                                break LaneEnd::Reset;
                            }
                            if scope == THIRD && frames == 2 {
                                break LaneEnd::Eof;
                            }
                        };
                        let mut lane = end(scope, reason);
                        lane.configured = true;
                        lane.report.stream = decoded(frames, reason == LaneEnd::Eof);
                        Ok(lane)
                    })
                    .await
                });
            while !worker
                .poll_inputs(
                    &mut state,
                    &mut report,
                    &OWNER,
                    || Some(FIRST),
                    |_| Poll::Pending,
                )
                .await
                .unwrap()
            {
                tokio::task::yield_now().await;
            }
            let mut present = PresentationReport::default();
            for (scope, count) in [(FIRST, 1), (SECOND, 60), (THIRD, 2)] {
                for sequence in 0..count {
                    assert_eq!(ready.recv().await, Some(scope));
                    present.enqueued += 1;
                    present.last_attempt = Some(EnqueueAttempt::Enqueued(sequence));
                    worker
                        .observe_presentation(&mut state, &mut report, present, Instant::now())
                        .unwrap();
                }
                if scope == THIRD {
                    break;
                }
                let next = state.successor();
                if scope == FIRST {
                    // Control interrupts a blocked old-image acknowledgement.
                    assert_eq!(ready.recv().await, Some(FIRST));
                } else {
                    // Transport reset wins before the second notice.
                    while !state.pending(&report).is_some_and(|r| r.retired_quiescent) {
                        collect_live_events(&mut worker, &mut state, &mut report, true).unwrap();
                        tokio::task::yield_now().await;
                    }
                    assert!(state.pending(&report).unwrap().reset_observed);
                    assert_eq!(state.current(&report), SECOND);
                    assert!(
                        worker
                            .advance(&mut state, &mut report, &OWNER, next, next)
                            .is_err()
                    );
                }
                worker
                    .poll_inputs(
                        &mut state,
                        &mut report,
                        &OWNER,
                        || Some(next),
                        |_| Poll::Ready(Ok(ClientUpdate::GenerationChanged)),
                    )
                    .await
                    .unwrap();
                while !state.pending(&report).unwrap().retired_quiescent {
                    collect_live_events(&mut worker, &mut state, &mut report, true).unwrap();
                    tokio::task::yield_now().await;
                }
                assert!(
                    worker
                        .advance(&mut state, &mut report, &OWNER, next, next)
                        .is_err()
                );
                state.pending_mut(&mut report).unwrap().renderer_flushed = true;
                assert!(
                    worker
                        .advance(&mut state, &mut report, &2, next, next)
                        .is_err()
                );
                assert!(
                    worker
                        .advance(&mut state, &mut report, &OWNER, scope, scope)
                        .is_err()
                );
                assert!(!state.pending(&report).unwrap().successor_lane_accepted);
                // An old turn cannot acknowledge the successor's first IDR.
                worker
                    .gate
                    .presentation
                    .send_replace(Some(EnqueueAttempt::Enqueued(0)));
                worker
                    .advance(&mut state, &mut report, &OWNER, next, next)
                    .unwrap();
                assert!(
                    report.recoveries[state.index() - 1]
                        .as_ref()
                        .unwrap()
                        .successor_lane_accepted
                );
                if next == THIRD && fail_rebind {
                    let error = loop {
                        match worker
                            .poll_inputs(
                                &mut state,
                                &mut report,
                                &OWNER,
                                || Some(THIRD),
                                |_| Poll::Pending,
                            )
                            .await
                        {
                            Ok(_) => tokio::task::yield_now().await,
                            Err(error) => break error,
                        }
                    };
                    let joined = worker.join(&mut report).await;
                    let error = settled(Err::<(), _>(error), joined).unwrap_err();
                    assert_eq!(error.matches("successor scope no longer live").count(), 1);
                    assert_eq!(report.restart_failure, Some(RestartFailure::DecoderStart));
                    collect_live_events(&mut worker, &mut state, &mut report, false).unwrap();
                    assert!(report.decoder_joined && report.decode.is_none());
                    assert!(report.eof_observed_at.is_none());
                    assert!(report.recoveries[1].as_ref().unwrap().gap.is_none());
                    assert_eq!(report.final_enqueued(), Some(0));
                    return;
                }
                while !worker
                    .poll_inputs(
                        &mut state,
                        &mut report,
                        &OWNER,
                        || Some(next),
                        |_| Poll::Pending,
                    )
                    .await
                    .unwrap()
                {
                    tokio::task::yield_now().await;
                }
            }
            worker.join(&mut report).await.unwrap();
            collect_live_events(&mut worker, &mut state, &mut report, true).unwrap();
            assert!(report.decoder_joined);
            assert_eq!(report.present.enqueued, 63);
            assert_eq!(report.final_enqueued(), Some(2));
            for (index, count) in [(0, 1), (1, 60)] {
                let r = report.recoveries[index].as_ref().unwrap();
                assert_eq!(r.retired_enqueued, count);
                assert_eq!(r.retired.unwrap().received, count);
                assert!(r.gap.is_some());
            }
            assert_eq!(check_live_finish(&report), Ok(false));
            state
                .apply_control(
                    &mut report,
                    &OWNER,
                    Some(THIRD),
                    terminal(THIRD),
                    Instant::now(),
                )
                .unwrap();
            assert_eq!(check_live_finish(&report), Ok(true));
            for index in 0..2 {
                report.recoveries[index].as_mut().unwrap().renderer_flushed = false;
                assert!(check_live_finish(&report).is_err());
                report.recoveries[index].as_mut().unwrap().renderer_flushed = true;
            }
        })
        .await
        .unwrap();
    });
}

#[test]
fn exhausted_third_lane_reset_is_not_a_fourth_lane_or_typed_eof() {
    let now = Instant::now();
    let (mut state, mut report) = second_lane(now, 2);
    state.notice(&mut report, &OWNER, Some(THIRD), now).unwrap();
    let mut retired = end(SECOND, LaneEnd::Notice);
    retired.configured = true;
    retired.report.stream = decoded(2, false);
    state.record_end(&mut report, retired, true).unwrap();
    state.pending_mut(&mut report).unwrap().renderer_flushed = true;
    assert!(state.can_start_successor(&report));
    state.lane = THIRD;
    report.present.enqueued += 2;
    state.acknowledge_successor(&mut report, now).unwrap();
    let fourth = state.successor();
    assert!(
        state
            .notice(&mut report, &OWNER, Some(fourth), now)
            .is_err()
    );
    assert!(state.reset(&mut report, THIRD, now).is_err());
    assert!(!state.can_start_successor(&report));
    let mut failed = end(THIRD, LaneEnd::Reset);
    failed.report.stream = decoded(2, false);
    assert!(state.record_end(&mut report, failed, true).is_err());
    assert_eq!(report.final_enqueued(), Some(2));
    assert!(report.eof_observed_at.is_none());
    assert!(check_live_finish(&report).is_err());
}

fn state(now: Instant) -> Recovery<u8> {
    Recovery {
        owner: OWNER,
        lane: FIRST,
        deadline: now + Duration::from_secs(60),
        started: None,
        initial_accepted: true,
    }
}

fn terminal(scope: VideoScope) -> Result<ClientUpdate, SessionFailure> {
    Ok(ClientUpdate::ViewFinished(ViewFinished {
        session: scope.session_id,
        requested_seconds: 60,
        capture_elapsed_us: 60_000_000,
        frames_published: 2,
    }))
}

fn end(scope: VideoScope, end: LaneEnd) -> LiveLaneEnd {
    LiveLaneEnd {
        scope,
        end,
        received_picture: false,
        configured: false,
        teardown_failed: false,
        report: DecoderReport {
            stream: StreamReport {
                clean_eof: end == LaneEnd::Eof,
                ..Default::default()
            },
            eof_observed_at: (end == LaneEnd::Eof).then(WallInstant::now),
            result: Ok(()),
        },
    }
}

#[test]
fn live_start_hands_early_notice_to_the_bound_worker_and_then_to_successor() {
    startup_live(true);
}

#[test]
fn live_start_without_early_notice_allows_initial_lane_only_after_bind() {
    startup_live(false);
}

fn startup_live(early_notice: bool) {
    use std::{cell::Cell, sync::Mutex};

    runtime().unwrap().block_on(async {
        timeout(Duration::from_secs(3), async {
            let mut state = state(Instant::now());
            let next = state.successor();
            let mut report = ViewReport::default();
            let scope = Arc::new(Mutex::new(Some(FIRST)));
            let bind_scope = scope.clone();
            let (release_bind, hold_bind) = oneshot::channel();
            let (bound, binding_result) = oneshot::channel();
            let (entered_lane, lane_entry) = oneshot::channel();
            let (finish_old, hold_end) = oneshot::channel();
            let (old_ended, old_end) = oneshot::channel();
            let mut worker =
                LiveWorker::start(move |binding, mut gate, mut successor, events| async move {
                    hold_bind.await.map_err(stringify)?;
                    let Some(()) = binding
                        .bind(|| {
                            // Model the strict live-scope check in the real bind.
                            let result = if *bind_scope.lock().unwrap() == Some(FIRST) {
                                Ok(())
                            } else {
                                Err("initial bind refused retired scope".to_string())
                            };
                            bound.send(result.clone()).unwrap();
                            result
                        })
                        .await?
                    else {
                        return Ok(());
                    };
                    let reason = tokio::select! {
                        biased;
                        reason = gate.stopped() => reason,
                        () = std::future::ready(()) => LaneEnd::Eof,
                    };
                    entered_lane.send(reason).unwrap();
                    hold_end.await.map_err(stringify)?;
                    events.send(WorkerEvent::End(end(FIRST, reason))).unwrap();
                    old_ended.send(()).unwrap();
                    if reason == LaneEnd::Notice {
                        let (reader, _gate, bind) =
                            successor.recv().await.ok_or("handoff closed")?;
                        assert_eq!(bind.bind(|| Ok(reader)).await?, Some((OWNER, next)));
                        events
                            .send(WorkerEvent::End(end(next, LaneEnd::Eof)))
                            .unwrap();
                    }
                    Ok(())
                });

            let queued_notice = Cell::new(early_notice);
            let polls = Cell::new(0);
            // Same cursor throughout. Ready publication and delivery happen
            // together, as in ClientConnection::poll_receive.
            let mut read = |_: &mut Context<'_>| {
                polls.set(polls.get() + 1);
                if queued_notice.replace(false) {
                    *scope.lock().unwrap() = Some(next);
                    Poll::Ready(Ok(ClientUpdate::GenerationChanged))
                } else {
                    Poll::Pending
                }
            };
            let owner_scope = || *scope.lock().unwrap();
            let before = worker
                .poll_inputs(&mut state, &mut report, &OWNER, owner_scope, &mut read)
                .await
                .unwrap();
            release_bind.send(()).unwrap();
            binding_result
                .await
                .unwrap()
                .expect("a queued notice must not revoke the scope before the first bind");
            assert!(!before, "must not service the renderer before bind");
            assert!(!state.wait_for_hover(&report));
            assert_eq!(polls.get(), 0);
            assert_eq!(report.present.enqueued, 0);
            assert!(report.recoveries[0].is_none());

            while !worker
                .poll_inputs(&mut state, &mut report, &OWNER, owner_scope, &mut read)
                .await
                .unwrap()
            {
                sleep(TICK).await;
            }
            assert_eq!(polls.get(), 1, "same cursor must resume as soon as bound");
            assert!(!queued_notice.get());
            assert_eq!(
                lane_entry.await.unwrap(),
                if early_notice {
                    LaneEnd::Notice
                } else {
                    LaneEnd::Eof
                },
            );
            assert!(!state.can_start_successor(&report));
            finish_old.send(()).unwrap();
            old_end.await.unwrap();
            collect_live_events(&mut worker, &mut state, &mut report, true).unwrap();
            if early_notice {
                let recovery = report.recoveries[0].as_ref().unwrap();
                assert!(recovery.notice_verified && recovery.retired_quiescent);
                assert_eq!(recovery.retired_enqueued, 0);
                assert!(
                    !state.can_start_successor(&report),
                    "still needs flush completion"
                );
                report.recoveries[0].as_mut().unwrap().renderer_flushed = true;
                assert!(state.can_start_successor(&report));
                worker
                    .advance(&mut state, &mut report, &OWNER, next, (OWNER, next))
                    .unwrap();
                while !worker
                    .poll_inputs(&mut state, &mut report, &OWNER, owner_scope, &mut read)
                    .await
                    .unwrap()
                {
                    tokio::task::yield_now().await;
                }
            } else {
                assert!(report.recoveries[0].is_none());
            }
            worker.join(&mut report).await.unwrap();
            collect_live_events(&mut worker, &mut state, &mut report, true).unwrap();
            assert!(report.decode.unwrap().clean_eof);
            assert!(report.eof_observed_at.is_some());
            assert!(report.decoder_joined);
            assert_eq!(report.present.enqueued, 0);
        })
        .await
        .unwrap();
    });
}

#[test]
fn live_start_keeps_independent_bind_failure_and_leaves_notice_unapplied() {
    runtime().unwrap().block_on(async {
        const BIND_ERROR: &str = "presentation handoff poisoned";
        for join_first in [false, true] {
            let mut state = state(Instant::now());
            let mut report = ViewReport::default();
            let (release, ready) = oneshot::channel();
            let mut worker = LiveWorker::<()>::start(|binding, _, _, _| async move {
                ready.await.unwrap();
                binding.bind(|| Err::<(), _>(BIND_ERROR.into())).await?;
                Ok(())
            });
            let completion = worker.job.as_ref().unwrap().abort_handle();
            let release = std::cell::Cell::new(Some(release));
            let finish_worker = || {
                release.take().unwrap().send(()).unwrap();
                let until = WallInstant::now() + Duration::from_secs(3);
                // Only the test blocks here. The worker is on a different
                // thread; retain its JoinHandle for the production join path.
                while !completion.is_finished() {
                    assert!(WallInstant::now() < until, "bind worker did not finish");
                    std::thread::yield_now();
                }
            };
            if !join_first {
                finish_worker(); // Closed is visible in the initial-bound poll.
            }
            let result = worker
                .poll_inputs(
                    &mut state,
                    &mut report,
                    &OWNER,
                    || {
                        assert!(join_first);
                        finish_worker(); // After Empty, but before poll_join.
                        Some(FIRST)
                    },
                    |_| panic!("queued control polled without a successful bind"),
                )
                .await;
            worker.stop();
            let joined = worker.join(&mut report).await;
            if join_first {
                // poll_join already delivered the bind failure. A later
                // cleanup must not consume or report it a second time.
                assert_eq!(result.as_ref().err().map(String::as_str), Some(BIND_ERROR));
                assert!(joined.is_ok());
            } else {
                // A closed bind-slot is not itself the independent failure.
                assert_eq!(
                    result.as_ref().err().map(String::as_str),
                    Some("decoder exited before completing presentation bind")
                );
                assert_eq!(joined.as_ref().err().map(String::as_str), Some(BIND_ERROR));
            }
            let diagnostic = settled(result, joined).unwrap_err();
            assert_eq!(diagnostic.match_indices(BIND_ERROR).count(), 1);
            assert!(report.decoder_joined && report.recoveries[0].is_none());
            assert!(!state.can_start_successor(&report));
        }
    });
}

#[test]
fn live_start_with_closed_owner_or_expired_session_never_releases_the_worker() {
    runtime().unwrap().block_on(async {
        for owner_closed in [true, false] {
            let now = Instant::now();
            let mut state = state(now);
            let mut report = ViewReport::default();
            let (bind_called, did_bind) = oneshot::channel();
            let mut worker = LiveWorker::<()>::start(|binding, _, _, _| async move {
                let ready = binding
                    .bind(|| {
                        bind_called.send(()).unwrap();
                        Ok(())
                    })
                    .await?;
                if ready.is_some() {
                    return Err("initial lane started after owner loss or expiry".into());
                }
                Ok(())
            });
            timeout(Duration::from_secs(3), did_bind)
                .await
                .unwrap()
                .unwrap();
            let expected = if owner_closed {
                "client control no longer owns the expected video scope"
            } else {
                state.deadline = now;
                "paired view session deadline"
            };
            let result = worker
                .poll_inputs(
                    &mut state,
                    &mut report,
                    &OWNER,
                    || (!owner_closed).then_some(FIRST),
                    |_| Poll::Pending,
                )
                .await;
            worker.stop();
            assert_eq!(result.unwrap_err(), expected);
            worker.join(&mut report).await.unwrap();
            assert!(report.decoder_joined && report.recoveries[0].is_none());
            assert!(report.decode.is_none());
            assert_eq!(report.present.enqueued, 0);
        }
    });
}

#[test]
fn verified_notice_needs_exact_owner_and_one_step_and_is_not_its_own_flush() {
    let now = Instant::now();
    let mut state = state(now);
    let mut report = ViewReport::default();
    let next = state.successor();
    for (owner, scope) in [
        (2, Some(next)),
        (OWNER, None),
        (OWNER, Some(FIRST)),
        (
            OWNER,
            Some(VideoScope {
                session_id: [9; 16],
                ..next
            }),
        ),
        (
            OWNER,
            Some(VideoScope {
                control_generation: 3,
                video_generation: 3,
                ..next
            }),
        ),
    ] {
        assert!(
            state
                .apply_control(
                    &mut report,
                    &owner,
                    scope,
                    Ok(ClientUpdate::GenerationChanged),
                    now
                )
                .is_err()
        );
        assert!(report.recoveries[0].is_none());
    }
    assert_eq!(
        state.apply_control(
            &mut report,
            &OWNER,
            Some(next),
            Ok(ClientUpdate::GenerationChanged),
            now
        ),
        Ok(true)
    );
    report.recoveries[0].as_mut().unwrap().renderer_flushed = true;
    assert!(
        !state.can_start_successor(&report),
        "flush cannot replace worker drain"
    );
    report.recoveries[0].as_mut().unwrap().renderer_flushed = false;
    state
        .record_end(&mut report, end(FIRST, LaneEnd::Stale), true)
        .unwrap();
    assert!(
        !state.can_start_successor(&report),
        "drain cannot replace flush"
    );
    report.recoveries[0].as_mut().unwrap().renderer_flushed = true;
    assert!(state.can_start_successor(&report));
    assert!(state.check_reader(&2, next, next).is_err());
    assert!(state.check_reader(&OWNER, FIRST, next).is_err());
    assert!(state.notice(&mut report, &OWNER, Some(next), now).is_err());
    assert!(state.reset(&mut report, next, now).is_err());
}

#[test]
fn reset_before_notice_retires_but_cannot_admit_and_missing_notice_is_bounded() {
    let now = Instant::now();
    let mut state = state(now);
    let mut report = ViewReport::default();
    let next = state.successor();
    state.reset(&mut report, FIRST, now).unwrap();
    state
        .record_end(&mut report, end(FIRST, LaneEnd::Reset), true)
        .unwrap();
    report.recoveries[0].as_mut().unwrap().renderer_flushed = true;
    assert!(report.recoveries[0].as_ref().unwrap().retired_quiescent);
    assert!(!state.can_start_successor(&report));
    assert!(
        state
            .apply_control(&mut report, &OWNER, Some(FIRST), terminal(FIRST), now)
            .is_err()
    );
    assert_eq!(state.current(&report), FIRST);
    assert!(
        state
            .check_time(&mut report, now + RECOVERY_LIMIT - Duration::from_millis(1))
            .is_ok()
    );
    let late = now + RECOVERY_LIMIT;
    assert!(
        state
            .check_time(&mut report, late)
            .unwrap_err()
            .contains("without a verified generation notice")
    );
    assert!(state.notice(&mut report, &OWNER, Some(next), late).is_err());
    assert!(!state.can_start_successor(&report));
    state
        .notice(
            &mut report,
            &OWNER,
            Some(next),
            late - Duration::from_millis(1),
        )
        .unwrap();
    assert!(state.can_start_successor(&report));
    assert!(
        state
            .check_time(&mut report, late)
            .unwrap_err()
            .contains("successor's first enqueue")
    );
}

#[test]
fn failed_successor_accept_cannot_impersonate_disconnect_or_outrank_deadline() {
    let now = Instant::now();
    let mut state = state(now);
    let mut report = ViewReport::default();
    state
        .notice(&mut report, &OWNER, Some(SECOND), now)
        .unwrap();
    state
        .record_end(&mut report, end(FIRST, LaneEnd::Notice), true)
        .unwrap();
    state.pending_mut(&mut report).unwrap().renderer_flushed = true;
    assert!(state.can_start_successor(&report));
    let error = state
        .accept_successor::<()>(&mut report, Err(DISCONNECT.into()), now)
        .unwrap_err();
    assert_ne!(error, DISCONNECT);
    assert_eq!(report.restart_failure, Some(RestartFailure::Accept));
    assert!(!state.pending(&report).unwrap().successor_lane_accepted);
    report.restart_failure = None;
    assert!(
        state
            .accept_successor(&mut report, Ok(()), now + RECOVERY_LIMIT)
            .is_err()
    );
    assert_eq!(report.restart_failure, Some(RestartFailure::Deadline));
}

#[test]
fn interrupted_successor_reset_is_not_a_new_restart_or_a_cleanup_diagnosis() {
    for driving in [true, false] {
        let now = Instant::now();
        let (mut state, mut report) = second_lane(now, 0);
        let (gate, _decoder) = LaneGate::pair();
        let (tx, events) = mpsc::unbounded_channel();
        let mut worker = LiveWorker::<()> {
            gate,
            lane_bound: None,
            begin_lane: None,
            next: None,
            events,
            job: None,
        };
        tx.send(WorkerEvent::Reset {
            scope: SECOND,
            at: now,
        })
        .unwrap();
        tx.send(WorkerEvent::End(end(SECOND, LaneEnd::Reset)))
            .unwrap();
        assert!(collect_live_events(&mut worker, &mut state, &mut report, driving).is_err());
        assert_eq!(
            report.restart_failure,
            driving.then_some(RestartFailure::Reset)
        );
        assert!(report.recoveries[1].is_none());
        assert!(report.recoveries[0].as_ref().unwrap().gap.is_none());
        assert_eq!(report.final_enqueued(), Some(0));
        assert!(report.eof_observed_at.is_none());
        assert!(!report.cleanup_failed);
    }
}

#[test]
fn verified_notice_wakes_a_blocked_ack_without_acknowledging_an_old_image() {
    runtime().unwrap().block_on(async {
        let now = Instant::now();
        let mut state = state(now);
        let mut report = ViewReport::default();
        let mut frame_wait = None;
        let (mut owner, mut decoder) = LaneGate::pair();
        let wait = decoder.wait_enqueued(0);
        tokio::pin!(wait);
        assert!(poll_once(|cx| wait.as_mut().poll(cx)).await.is_pending());
        assert!(!state.can_start_successor(&report));
        let next = state.successor();
        if state
            .apply_control(
                &mut report,
                &OWNER,
                Some(next),
                Ok(ClientUpdate::GenerationChanged),
                now,
            )
            .unwrap()
        {
            owner.retire();
        }
        if let Poll::Ready(end) = poll_once(|cx| wait.as_mut().poll(cx)).await {
            frame_wait = end;
        }
        assert_eq!(frame_wait, Some(LaneEnd::Notice));
        assert!(!state.can_start_successor(&report));
        state
            .record_end(&mut report, end(FIRST, frame_wait.unwrap()), true)
            .unwrap();
        assert!(!state.can_start_successor(&report));
        report.recoveries[0].as_mut().unwrap().renderer_flushed = true;
        assert!(state.can_start_successor(&report));
        assert!(
            state
                .apply_control(&mut report, &OWNER, Some(next), terminal(next), now)
                .is_ok(),
            "gen2 receipt may precede the final lane's read of EOF"
        );
        assert!(check_live_finish(&report).is_ok_and(|ready| !ready));
    });
}

#[test]
fn queued_receive_failure_does_not_mask_an_independent_teardown_failure() {
    for teardown_failed in [false, true] {
        let state = state(Instant::now());
        let mut report = ViewReport::default();
        let mut lane = end(FIRST, LaneEnd::Failed);
        lane.configured = true;
        lane.report.stream = decoded(1, false);
        lane.report.result = Err("decoder: typed video receive: stream closed".into());
        lane.teardown_failed = teardown_failed;
        assert!(state.record_end(&mut report, lane, false).is_err());
        assert_eq!(report.cleanup_failed, teardown_failed);
    }
}

#[test]
fn intentional_disconnect_still_requires_a_quiescent_configured_decoder() {
    let now = Instant::now();
    for recovering in [false, true] {
        for drained in [false, true] {
            let mut state = state(now);
            let mut report = ViewReport::default();
            if recovering {
                state
                    .notice(&mut report, &OWNER, Some(SECOND), now)
                    .unwrap();
            }
            let mut lane = end(FIRST, LaneEnd::Cancelled);
            lane.configured = true;
            lane.report.stream = decoded(1, false);
            lane.report.stream.native.final_drain_ok = drained;
            let result = state.record_end(&mut report, lane, false);
            assert_eq!(result.is_ok(), drained);
            assert_eq!(report.cleanup_failed, !drained);
            assert!(report.eof_observed_at.is_none());
            assert!(!state.can_start_successor(&report));
        }
    }
}

#[test]
fn old_native_error_eof_and_unverified_stale_are_not_retirement() {
    let now = Instant::now();
    for reason in [LaneEnd::Cancelled, LaneEnd::Stale, LaneEnd::Failed] {
        let state = state(now);
        let mut report = ViewReport::default();
        assert!(
            state
                .record_end(&mut report, end(FIRST, reason), true)
                .is_err()
        );
        assert!(report.host_finished.is_none());
    }
    let mut state = state(now);
    let mut report = ViewReport::default();
    let next = state.successor();
    state
        .record_end(&mut report, end(FIRST, LaneEnd::Eof), true)
        .unwrap();
    assert!(state.notice(&mut report, &OWNER, Some(next), now).is_err());
    assert!(
        report.recoveries[0].is_none(),
        "clean gen1 EOF alone is not a restart"
    );
    let mut report = ViewReport::default();
    state.notice(&mut report, &OWNER, Some(next), now).unwrap();
    let mut failed = end(FIRST, LaneEnd::Notice);
    failed.report.result = Err("decoder teardown: VT wait failed".into());
    assert_eq!(
        state.record_end(&mut report, failed, true).unwrap_err(),
        "decoder teardown: VT wait failed"
    );
    assert!(!state.can_start_successor(&report));
}

#[tokio::test(start_paused = true)]
async fn interactive_silence_neither_acks_an_image_nor_ends_playback() {
    let start = Instant::now();
    let mut state = state(start);
    state.deadline = start + Duration::from_secs(union_core::wire::MAX_CONTROL_SECONDS);
    let mut report = ViewReport {
        control: Some(HandoffReport::default()),
        ..ViewReport::default()
    };
    let (gate, mut decoder) = LaneGate::pair();
    let (_send, events) = mpsc::unbounded_channel();
    let mut worker = LiveWorker::<()> {
        gate,
        lane_bound: None,
        begin_lane: None,
        next: None,
        events,
        job: None,
    };
    let mut present = PresentationReport {
        enqueued: 1,
        last_attempt: Some(EnqueueAttempt::Enqueued(0)),
        ..PresentationReport::default()
    };
    worker
        .observe_presentation(&mut state, &mut report, present, start)
        .unwrap();
    {
        let mut first = pin!(decoder.wait_enqueued(0));
        assert_eq!(
            poll_once(|cx| first.as_mut().poll(cx)).await,
            Poll::Ready(None)
        );
    }

    tokio::time::advance(Duration::from_secs(660)).await;
    assert!(
        worker
            .poll_inputs(
                &mut state,
                &mut report,
                &OWNER,
                || Some(FIRST),
                |_| Poll::Pending,
            )
            .await
            .unwrap()
    );
    present.displayed_image_observations += 1;
    worker
        .observe_presentation(&mut state, &mut report, present, Instant::now())
        .unwrap();
    let mut wait = pin!(decoder.wait_enqueued(1));
    assert!(poll_once(|cx| wait.as_mut().poll(cx)).await.is_pending());
    present.last_attempt = Some(EnqueueAttempt::Started(1));
    for _ in 0..2 {
        worker
            .observe_presentation(&mut state, &mut report, present, Instant::now())
            .unwrap();
        assert!(poll_once(|cx| wait.as_mut().poll(cx)).await.is_pending());
    }
    present.enqueued += 1;
    present.last_attempt = Some(EnqueueAttempt::Enqueued(1));
    worker
        .observe_presentation(&mut state, &mut report, present, Instant::now())
        .unwrap();
    assert_eq!(
        poll_once(|cx| wait.as_mut().poll(cx)).await,
        Poll::Ready(None)
    );
    assert_eq!(report.final_enqueued(), Some(2));
    assert!(state.check_time(&mut report, state.deadline).is_err());
}

#[test]
fn recovery_never_extends_viewer_deadline() {
    let now = Instant::now();
    let mut state = state(now);
    let mut report = ViewReport::default();
    let late = state.deadline;
    assert!(state.reset(&mut report, FIRST, late).is_err());
    assert!(report.recoveries[0].is_none());
    state
        .reset(&mut report, FIRST, late - Duration::from_millis(1))
        .unwrap();
    assert!(
        state
            .check_time(&mut report, late)
            .unwrap_err()
            .contains("session deadline")
    );
}

#[test]
fn a_later_reset_does_not_rebase_the_verified_notice_deadline() {
    let now = Instant::now();
    let mut state = state(now);
    let mut report = ViewReport::default();
    let next = state.successor();
    state.notice(&mut report, &OWNER, Some(next), now).unwrap();
    state
        .reset(&mut report, FIRST, now + Duration::from_secs(2))
        .unwrap();
    state
        .record_end(&mut report, end(FIRST, LaneEnd::Reset), true)
        .unwrap();
    report.recoveries[0].as_mut().unwrap().renderer_flushed = true;
    assert!(state.can_start_successor(&report));
    state.lane = SECOND;
    assert!(
        state
            .acknowledge_successor(&mut report, now + RECOVERY_LIMIT)
            .is_err()
    );
    assert!(report.recoveries[0].as_ref().unwrap().gap.is_none());
    state
        .acknowledge_successor(&mut report, now + Duration::from_secs(3))
        .unwrap();
    assert_eq!(
        report.recoveries[0].as_ref().unwrap().gap,
        Some(Duration::from_secs(3))
    );
    assert!(state.check_time(&mut report, now + RECOVERY_LIMIT).is_ok());
    assert!(
        state
            .record_end(&mut report, end(next, LaneEnd::Reset), true)
            .is_err()
    );
}
