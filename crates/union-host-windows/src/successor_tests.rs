use super::super::{
    EncoderAdmission, LaneDriver, RetiredRecovery, cancel_failed_lane, check_host_status,
    check_successor_scope, wait_for_submitted_output,
};
use super::*;
use std::cell::RefCell;
use union_net::VideoFailure;

#[derive(Debug, PartialEq)]
enum Effect {
    Reset(u64),
    Discard(u64),
    Close(u64),
    Release(u64),
    Advance(u64),
    Reprime(u64),
    Fin(u64),
}
use Effect::*;

type Trace = RefCell<Vec<Effect>>;
struct Lane<'a>(u64, &'a Trace, &'a Admission);

#[derive(Clone, Copy)]
enum Expiry {
    Submitted,
    Publishing,
    Bootstrap { repeat: bool },
    BootstrapAtDeadline,
    BootstrapRevoked,
    BootstrapWrite { timer: bool },
}

struct Replay<'a> {
    view: &'a mut LiveView,
    trace: &'a Trace,
    live: &'a Admission,
    start: Instant,
    clock: &'a Cell<Instant>,
    first: u64,
    progress: u64,
    expiries: &'a [Expiry],
}

impl<'a> LaneDriver<u64, Lane<'a>> for Replay<'a> {
    type Closed = u64;
    type Output = ();

    fn view(&mut self) -> &mut LiveView {
        self.view
    }

    fn frames(&mut self, encoder: &mut u64, writer: &mut Lane<'a>) -> Result<(), FrameFailure> {
        let generation = writer.0;
        assert_eq!(*encoder, generation);
        assert!(!writer.2.input_enabled(None), "no input before bootstrap");
        let fault = self.expiries.get(generation as usize - 1);
        if let Some(Expiry::BootstrapWrite { timer }) = fault {
            self.view.active_recovery().unwrap().bootstrap = Some(crate::report::BootstrapTiming {
                source_to_dequeue_us: Some(11_765),
                source_to_reservation_us: 15_676,
                source_to_output_us: Some(89_483),
                avcc_bytes: Some(540_437),
            });
            let end = self.clock.get() + Duration::from_millis(250);
            self.clock.set(end - Duration::from_nanos(160_404_900));
            let mut cx = Context::from_waker(Waker::noop());
            let error = {
                let mut pending = true;
                let mut op = pin!(timing(end).publish(
                    &mut self.view.publish_failure,
                    || self.clock.get(),
                    |_| poll_fn(|_| if *timer && self.clock.get() >= end {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }),
                    poll_fn(|_| if std::mem::take(&mut pending) {
                        Poll::Pending
                    } else {
                        Poll::Ready(Err::<(), union_host_windows::writer::WriterError>(
                            VideoFailure::FrameAge.into(),
                        ))
                    })
                ));
                assert!(op.as_mut().poll(&mut cx).is_pending());
                self.clock.set(end);
                let Poll::Ready(Err(error)) = op.as_mut().poll(&mut cx) else {
                    panic!("expiry")
                };
                error
            };
            let failure = self.view.publish_failure.as_mut().unwrap();
            if *timer {
                failure.pending_au = Some(crate::report::PendingAu {
                    generation,
                    sequence: 0,
                    keyframe: true,
                    avcc_bytes: 540_437,
                    completed_fragments: 12,
                    pending_polls: 1,
                });
            } else {
                failure.work_edge =
                    Some(union_host_windows::writer::FirstAuPublishAgeEdge::AuPollWrite);
            }
            return Err(FrameFailure::from_publish(error).detail().into());
        }
        if let Some(
            expiry @ (Expiry::Bootstrap { .. }
            | Expiry::BootstrapAtDeadline
            | Expiry::BootstrapRevoked),
        ) = fault
        {
            let retried = self.trace.borrow().contains(&Reprime(generation));
            let bootstrap = self.view.active_recovery().unwrap();
            bootstrap.bootstrap = Some(crate::report::BootstrapTiming {
                source_to_dequeue_us: Some(47_809),
                source_to_reservation_us: 50_101,
                source_to_output_us: None,
                avcc_bytes: None,
            });
            if matches!(expiry, Expiry::BootstrapRevoked) {
                self.live.revoke();
            }
            self.clock.set(
                self.clock.get()
                    + if matches!(expiry, Expiry::BootstrapAtDeadline) {
                        Duration::from_secs(5)
                    } else {
                        Duration::from_millis(250)
                    },
            );
            if !retried || !matches!(expiry, Expiry::Bootstrap { repeat: false }) {
                return Err(FrameFailure::SubmittedAge("bootstrap expired".into()));
            }
            let timing = bootstrap.bootstrap.as_mut().unwrap();
            timing.source_to_output_us = Some(71_003);
            timing.avcc_bytes = Some(557_361);
        }
        let count = match generation {
            1 => self.first,
            2 => self.progress,
            3 => 32,
            _ => panic!("exhausted restart budget"),
        };
        let mut cx = Context::from_waker(Waker::noop());
        for sequence in 0..count {
            let at = self.clock.get() + self.view.requested_fps.period();
            self.clock.set(at);
            let end = at + Duration::from_millis(250);
            {
                let mut publish = pin!(
                    PublishTiming {
                        frame_end: end,
                        after_copy: at,
                        after_conversion: at
                    }
                    .publish(
                        &mut self.view.publish_failure,
                        || at,
                        |_| std::future::pending(),
                        ready(Ok::<_, &str>(())),
                    )
                );
                assert_eq!(publish.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
            }
            if sequence == 0 {
                writer
                    .2
                    .publish_monitor(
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
            }
            self.view.published(
                (at - self.start).as_micros() as u64,
                generation > 1 && sequence == 0,
            );
            writer
                .2
                .published_picture(end, self.start + Duration::from_secs(60));
            assert!(writer.2.input_enabled_at(at));
            assert!(writer.2.input_enabled_at(end - Duration::from_micros(1)));
        }
        let end = self.clock.get() + Duration::from_millis(250);
        let Some(expiry) = fault.filter(|e| !matches!(e, Expiry::Bootstrap { .. })) else {
            return Ok(());
        };
        if matches!(expiry, Expiry::Submitted) {
            self.clock.set(end);
            let error = wait_for_submitted_output(
                || {
                    Err::<(), _>(EncoderAdmission::<&str>::Writer(
                        VideoFailure::FrameAge.into(),
                    ))
                },
                || panic!("output poll after age refusal"),
                || panic!("wait after age refusal"),
            )
            .unwrap_err();
            return Err(FrameFailure::from_encode(error, |_| "submitted age".into()));
        }
        let at = self.clock;
        at.set(end - Duration::from_nanos(169_650_800));
        let polls = Cell::new(0);
        let mut publish = pin!(
            PublishTiming {
                frame_end: end,
                after_copy: end - Duration::from_nanos(197_817_500),
                after_conversion: end - Duration::from_nanos(185_966_400),
            }
            .publish(
                &mut self.view.publish_failure,
                || at.get(),
                |deadline| poll_fn(move |_| if at.get() >= deadline {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }),
                poll_fn(|_| -> Poll<Result<(), &str>> {
                    assert_eq!(polls.replace(1), 0, "expired work repolled");
                    Poll::Pending
                }),
            )
        );
        assert_eq!(publish.as_mut().poll(&mut cx), Poll::Pending);
        at.set(end);
        let Poll::Ready(Err(error)) = publish.as_mut().poll(&mut cx) else {
            panic!("missing expiry")
        };
        assert_eq!(error, PublishError::PendingDeadline);
        Err(FrameFailure::from_publish(error))
    }

    fn reset(writer: &mut Lane<'a>) -> Result<(), String> {
        assert!(!writer.2.input_enabled(None), "input during lane reset");
        writer.1.borrow_mut().push(Reset(writer.0));
        Ok(())
    }

    fn close_encoder(
        &mut self,
        encoder: u64,
        discard: bool,
        deadline: Instant,
    ) -> Result<u64, String> {
        let remaining = if encoder == 2
            && matches!(self.expiries.get(1), Some(Expiry::BootstrapWrite { .. }))
        {
            Duration::from_millis(4750)
        } else {
            Duration::from_secs(5)
        };
        assert_eq!(deadline, self.clock.get() + remaining);
        self.trace.borrow_mut().push(if discard {
            Discard(encoder)
        } else {
            Close(encoder)
        });
        Ok(encoder)
    }

    fn release(writer: &mut Lane<'a>) -> Result<(), String> {
        writer.1.borrow_mut().push(Release(writer.0));
        Ok(())
    }

    fn restart(
        &mut self,
        closed: u64,
        retired: RetiredRecovery,
        generation: u64,
    ) -> Result<(u64, Lane<'a>), String> {
        assert_eq!(generation, closed + 1);
        retired.request(self.clock.get(), || {
            self.trace.borrow_mut().push(Advance(generation));
            Ok(())
        })?;
        self.view.active_recovery().unwrap().stage = RecoveryStage::GenerationPublished;
        Ok((generation, Lane(generation, self.trace, self.live)))
    }

    fn reprime(
        &mut self,
        encoder: u64,
        writer: &mut Lane<'a>,
        limit: Recovery,
    ) -> Result<u64, String> {
        assert_eq!(encoder, writer.0);
        assert!(!self.live.input_enabled(None));
        assert_eq!(
            limit.deadline(),
            self.clock.get() + Duration::from_millis(4750)
        );
        self.trace.borrow_mut().push(Reprime(encoder));
        Ok(encoder)
    }

    fn abort(self, error: String) -> Result<(), String> {
        Err(error)
    }

    fn finish(
        self,
        encoder: u64,
        mut writer: Lane<'a>,
        capture: Result<(), FrameFailure>,
    ) -> Result<(), String> {
        assert!(!writer.2.input_enabled(None), "input during final drain");
        if capture.is_err() {
            cancel_failed_lane(
                &mut writer,
                Self::reset,
                || {
                    self.trace.borrow_mut().push(Close(encoder));
                    true
                },
                Self::release,
            )?;
        } else {
            self.trace.borrow_mut().push(Fin(encoder));
        }
        capture.map_err(FrameFailure::detail)
    }
}

fn replay(progress: u64, expire_through: u64) -> (Result<(), String>, LiveView, Vec<Effect>) {
    replay_at(
        union_core::session::ViewRate::Hz30,
        progress,
        expire_through,
    )
}

fn replay_at(
    rate: union_core::session::ViewRate,
    progress: u64,
    expire_through: u64,
) -> (Result<(), String>, LiveView, Vec<Effect>) {
    let expiries = [Expiry::Submitted, Expiry::Publishing, Expiry::Publishing];
    replay_expiries(rate, 1, progress, &expiries[..expire_through as usize])
}

fn replay_expiries(
    rate: union_core::session::ViewRate,
    first: u64,
    progress: u64,
    expiries: &[Expiry],
) -> (Result<(), String>, LiveView, Vec<Effect>) {
    let start = Instant::now();
    let clock = Cell::new(start);
    let live = Admission::new();
    assert!(live.activate());
    let trace = Trace::default();
    let mut view = LiveView::new();
    view.requested_fps = rate;
    let result = Replay {
        view: &mut view,
        trace: &trace,
        live: &live,
        start,
        clock: &clock,
        first,
        progress,
        expiries,
    }
    .drive(
        1,
        Lane(1, &trace, &live),
        &live,
        start + Duration::from_secs(60),
        || clock.get(),
    );
    (result, view, trace.into_inner())
}

#[test]
fn healthy_successor_without_timeout_finishes_without_another_restart() {
    let (result, view, trace) = replay(60, 1);
    result.unwrap();
    assert_eq!(
        trace,
        [Reset(1), Discard(1), Release(1), Advance(2), Fin(2)]
    );
    assert_eq!(view.complete_counts(), Some((62, 61)));
    assert_eq!(view.final_frames_published(), 60);
}

#[test]
fn sixty_hz_rearm_waits_for_a_full_second_of_successor_intervals() {
    use union_core::session::ViewRate::Hz60;
    let (result, view, trace) = replay_at(Hz60, 60, 2);
    assert!(result.is_err());
    assert!(!trace.contains(&Advance(3)));
    assert!(view.second_recovery.is_none());
    let (result, view, trace) = replay_at(Hz60, 61, 2);
    result.unwrap();
    assert!(trace.ends_with(&[Advance(3), Fin(3)]));
    assert_eq!(view.complete_counts(), Some((96, 95)));
    assert_eq!(view.final_frames_published(), 32);
}

#[test]
fn later_pending_timeout_retires_the_second_chain_and_restarts() {
    let (result, view, trace) = replay(60, 2);
    assert_eq!(
        trace,
        [
            Reset(1),
            Discard(1),
            Release(1),
            Advance(2),
            Reset(2),
            Close(2),
            Release(2),
            Advance(3),
            Fin(3)
        ],
        "{result:?}; {:?}",
        view.publish_failure
    );
    result.unwrap();
    assert_eq!(view.complete_counts(), Some((95, 94)));
    assert_eq!(view.final_frames_published(), 32);
    let first = view.recovery.unwrap();
    assert_eq!(
        (first.old_frames_published, first.successor_frames_published),
        (1, 60)
    );
    let second = view.second_recovery.unwrap();
    assert_eq!(
        (
            second.old_frames_published,
            second.successor_frames_published
        ),
        (60, 32)
    );
    let super::super::RecoveryTrigger::Publish(trigger) = second.trigger else {
        panic!("wrong trigger")
    };
    assert_eq!(trigger.stage, PublishFailureStage::TimerAfterPending);
    assert_eq!(trigger.publish_entry_slack_ns, Some(169_650_800));
    assert!(trigger.work_edge.is_none());
}

#[test]
fn short_progress_and_exhausted_budget_reset_without_fin_or_another_advance() {
    for (progress, through, terminal) in [(0, 2, 2), (30, 2, 2), (31, 3, 3)] {
        let (result, view, trace) = replay(progress, through);
        assert_eq!(result.unwrap_err(), "publish live AU: deadline");
        assert!(trace.ends_with(&[Reset(terminal), Close(terminal), Release(terminal)]));
        assert!(!trace.contains(&Advance(terminal + 1)));
        assert_eq!(view.second_recovery.is_some(), terminal == 3);
        assert_eq!(
            view.publish_failure.unwrap().stage,
            PublishFailureStage::TimerAfterPending
        );
        assert_eq!(view.complete_counts(), None);
    }
}

#[test]
fn submitted_successor_expiry_after_350_commits_can_retire() {
    use union_core::session::ViewRate::Hz60;
    let (result, view, trace) =
        replay_expiries(Hz60, 2400, 350, &[Expiry::Publishing, Expiry::Submitted]);
    result.unwrap();
    assert_eq!(
        trace,
        [
            Reset(1),
            Close(1),
            Release(1),
            Advance(2),
            Reset(2),
            Discard(2),
            Release(2),
            Advance(3),
            Fin(3),
        ]
    );
    // Before the final 32 frames: 2752 accepted, 2751 produced, 2750 published.
    assert_eq!(view.complete_counts(), Some((2752 + 32, 2751 + 32)));
    assert_eq!(view.frames_published, 2750 + 32);
    assert_eq!(view.final_frames_published(), 32);
    let first = view.recovery.unwrap();
    assert_eq!(
        (first.old_frames_published, first.successor_frames_published),
        (2400, 350)
    );
    let second = view.second_recovery.unwrap();
    assert_eq!(
        (
            second.old_frames_published,
            second.successor_frames_published
        ),
        (350, 32)
    );
    assert!(matches!(
        second.trigger,
        super::super::RecoveryTrigger::Encoder { .. }
    ));
    use union_core::video::VideoCodec;
    for (codec, label) in [(VideoCodec::H264, "H.264"), (VideoCodec::Hevc, "HEVC Main")] {
        assert!(
            second
                .trigger
                .recovery_error(2, codec, "close failed".into())
                .starts_with(&format!("generation 2 live hardware {label}:"))
        );
    }
}

#[test]
fn expired_first_successor_idr_spends_last_advance_without_replaying_or_restarting_the_clock() {
    use union_core::session::ViewRate::Hz60;
    for timer in [false, true] {
        let write = Expiry::BootstrapWrite { timer };
        let (result, mut view, trace) = replay_expiries(Hz60, 720, 0, &[Expiry::Publishing, write]);
        result.unwrap();
        assert_eq!(
            trace,
            [
                Reset(1),
                Close(1),
                Release(1),
                Advance(2),
                Reset(2),
                Close(2),
                Release(2),
                Advance(3),
                Fin(3)
            ]
        );
        assert_eq!(view.complete_counts(), Some((754, 754)));
        assert_eq!(view.final_frames_published(), 32);
        let first = view.recovery.as_ref().unwrap();
        assert_eq!(first.stage, RecoveryStage::GenerationPublished);
        assert_eq!(first.successor_frames_published, 0);
        let second = view.second_recovery.as_mut().unwrap();
        let super::super::RecoveryTrigger::Publish(failure) = &mut second.trigger else {
            panic!()
        };
        assert_eq!(failure.publish_entry_slack_ns, Some(160_404_900));
        if timer {
            failure.pending_au.as_mut().unwrap().sequence = 1;
        } else {
            failure.work_edge =
                Some(union_host_windows::writer::FirstAuPublishAgeEdge::AuFencedCommit);
        }
        assert_eq!(view.complete_counts(), None);
        let (result, view, trace) =
            replay_expiries(Hz60, 720, 0, &[Expiry::Publishing, write, write]);
        assert!(result.is_err());
        assert!(trace.ends_with(&[Reset(3), Close(3), Release(3)]));
        assert_eq!(view.complete_counts(), None);
    }
}

#[test]
fn clipboard_trial_replaces_only_the_unpublished_encoder_on_the_already_accepted_lane() {
    use union_core::session::ViewRate::Hz60;
    for repeat in [false, true] {
        let (result, view, trace) = replay_expiries(
            Hz60,
            541,
            623,
            &[
                Expiry::Submitted,
                Expiry::Submitted,
                Expiry::Bootstrap { repeat },
            ],
        );
        assert_eq!(
            &trace[..9],
            &[
                Reset(1),
                Discard(1),
                Release(1),
                Advance(2),
                Reset(2),
                Discard(2),
                Release(2),
                Advance(3),
                Reprime(3),
            ]
        );
        let second = view.second_recovery.as_ref().unwrap();
        assert_eq!(
            second
                .discarded_bootstrap
                .as_ref()
                .unwrap()
                .source_to_reservation_us,
            50_101
        );
        if repeat {
            assert_eq!(result.unwrap_err(), "bootstrap expired");
            assert_eq!(&trace[9..], &[Reset(3), Close(3), Release(3)]);
            assert_eq!(view.complete_counts(), None);
        } else {
            result.unwrap();
            assert_eq!(&trace[9..], &[Fin(3)]);
            assert_eq!(view.complete_counts(), Some((1167 + 32, 1164 + 32)));
            assert_eq!(view.final_frames_published(), 32);
            assert_eq!(second.bootstrap.as_ref().unwrap().avcc_bytes, Some(557_361));
        }
    }
    let (result, view, trace) = replay_expiries(
        Hz60,
        541,
        623,
        &[Expiry::Publishing, Expiry::Bootstrap { repeat: false }],
    );
    result.unwrap();
    assert!(trace.ends_with(&[Advance(2), Reprime(2), Fin(2)]));
    assert_eq!(view.complete_counts(), Some((1166, 1165)));
}

#[test]
fn private_replacement_cannot_outlive_the_recovery_or_control_owner() {
    use union_core::session::ViewRate::Hz60;
    for expiry in [Expiry::BootstrapAtDeadline, Expiry::BootstrapRevoked] {
        let (result, view, trace) = replay_expiries(Hz60, 541, 623, &[Expiry::Submitted, expiry]);
        assert_eq!(result.unwrap_err(), "bootstrap expired");
        assert!(trace.ends_with(&[Advance(2), Reset(2), Close(2), Release(2)]));
        assert!(view.recovery.unwrap().discarded_bootstrap.is_none());
    }
}

#[test]
fn encoder_discards_require_progress_and_never_spend_a_third_restart() {
    use union_core::session::ViewRate::Hz60;
    let both = [Expiry::Submitted; 2];
    for count in [0, 60] {
        let (result, view, trace) = replay_expiries(Hz60, 1, count, &both);
        assert_eq!(result.unwrap_err(), "submitted age");
        assert!(view.second_recovery.is_none());
        assert!(trace.ends_with(&[Reset(2), Close(2), Release(2)]));
    }
    let (result, view, trace) = replay_expiries(Hz60, 1, 61, &both);
    result.unwrap();
    assert!(trace.ends_with(&[Discard(2), Release(2), Advance(3), Fin(3)]));
    assert_eq!(view.complete_counts(), Some((96, 94)));
    let (result, _, trace) = replay_expiries(Hz60, 1, 61, &[Expiry::Submitted; 3]);
    assert_eq!(result.unwrap_err(), "submitted age");
    assert!(trace.ends_with(&[Reset(3), Close(3), Release(3)]));
    assert!(!trace.contains(&Advance(4)));
}

#[test]
fn second_restart_refuses_other_causes_revocation_and_original_stop() {
    let now = Instant::now();
    for (failure, revoked, expired) in [
        (FrameFailure::EntryExpiry, false, false),
        (
            FrameFailure::Terminal("hardware failure".into()),
            false,
            false,
        ),
        (FrameFailure::SubmittedAge("aged".into()), true, false),
        (FrameFailure::SubmittedAge("aged".into()), false, true),
        (FrameFailure::PendingExpiry, true, false),
        (FrameFailure::PendingExpiry, false, true),
    ] {
        let (_, mut view, _) = replay(60, 1);
        let live = Admission::new();
        assert!(live.activate());
        if revoked {
            live.revoke();
        }
        let stop = if expired { now } else { now + NS };
        assert!(
            failure
                .arm_recovery(&mut view, &live, 2, || now, stop)
                .is_none()
        );
        assert!(view.second_recovery.is_none());
    }
}

#[test]
fn successor_status_and_lane_must_match_the_original_video_only_session() {
    use crate::cli::Access;
    use union_core::{session::SessionInfo, video::VideoScope, wire::CAP_VIDEO};
    let session = [7; 16];
    for generation in [2, 3] {
        let status = union_net::HostStatus {
            info: SessionInfo {
                session,
                generation,
                capabilities: CAP_VIDEO,
            },
            lease_id: None,
            heartbeats: 0,
            last_ignored: None,
        };
        let scope = VideoScope {
            session_id: session,
            control_generation: generation,
            video_generation: generation,
        };
        check_host_status(Access::View, session, status, generation).unwrap();
        assert!(check_host_status(Access::Control, session, status, generation).is_err());
        let mut active = status;
        active.info.capabilities |= union_core::wire::CAP_INPUT;
        active.lease_id = Some(7);
        check_host_status(Access::Control, session, active, generation).unwrap();
        assert!(check_host_status(Access::View, session, active, generation).is_err());
        check_successor_scope(session, scope, generation).unwrap();
        assert!(check_host_status(Access::View, [8; 16], status, generation).is_err());
        assert!(check_successor_scope([8; 16], scope, generation).is_err());
        for wrong in [generation - 1, generation + 1] {
            assert!(check_host_status(Access::View, session, status, wrong).is_err());
            assert!(
                check_successor_scope(
                    session,
                    VideoScope {
                        control_generation: wrong,
                        ..scope
                    },
                    generation
                )
                .is_err()
            );
            assert!(
                check_successor_scope(
                    session,
                    VideoScope {
                        video_generation: wrong,
                        ..scope
                    },
                    generation
                )
                .is_err()
            );
        }
        let mut invalid = status;
        invalid.lease_id = Some(1);
        assert!(check_host_status(Access::View, session, invalid, generation).is_err());
        invalid.lease_id = None;
        invalid.info.capabilities = 0;
        assert!(check_host_status(Access::View, session, invalid, generation).is_err());
    }
}
