use super::{Admission, FrameFailure, PublishError, PublishTiming, Recovery, recovery_error};
use crate::report::{LiveView, PublishFailureStage, RecoveryStage};
use std::{
    cell::Cell,
    future::{Future, poll_fn, ready},
    pin::pin,
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

const NS: Duration = Duration::from_nanos(1);

fn timing(frame_end: Instant) -> PublishTiming {
    PublishTiming {
        frame_end,
        after_copy: frame_end - 30 * NS,
        after_conversion: frame_end - 20 * NS,
    }
}

fn counting_now<'a>(at: &'a Cell<Instant>, reads: &'a Cell<usize>) -> impl Fn() -> Instant + 'a {
    move || {
        reads.set(reads.get() + 1);
        at.get()
    }
}

struct OnDrop<'a>(&'a Cell<u32>);

impl Drop for OnDrop<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get() + 1);
    }
}

#[test]
fn expired_at_entry_never_constructs_timer_or_polls_publish() {
    let end = Instant::now() + Duration::from_secs(1);
    let drops = Cell::new(0);
    let marker = OnDrop(&drops);
    let work = poll_fn(move |_| -> Poll<Result<(), &str>> {
        let _owned = &marker;
        panic!("work polled at expiry")
    });
    let mut failure = None;
    {
        let mut op = pin!(timing(end).publish(
            &mut failure,
            || end,
            |_| -> std::future::Ready<()> { panic!("timer made after entry expiry") },
            work,
        ));
        let Poll::Ready(Err(error)) = op.as_mut().poll(&mut Context::from_waker(Waker::noop()))
        else {
            panic!("expected immediate expiry");
        };
        assert_eq!(
            FrameFailure::from_publish(error).detail(),
            "publish live AU: deadline"
        );
    }
    assert_eq!(drops.get(), 1);
    assert_eq!(
        serde_json::to_value(failure.expect("entry expiry record")).unwrap(),
        serde_json::json!({
            "stage": "expired_at_entry",
            "after_copy_slack_ns": 30,
            "after_conversion_slack_ns": 20,
            "publish_entry_slack_ns": 0,
            "ready_late_slack_ns": null,
        })
    );
}

#[test]
fn ready_timer_before_first_work_poll_is_not_pending_work() {
    let end = Instant::now() + Duration::from_secs(1);
    let at = Cell::new(end - NS);
    let reads = Cell::new(0);
    let mut failure = None;
    {
        let mut op = pin!(timing(end).publish(
            &mut failure,
            counting_now(&at, &reads),
            |deadline| {
                assert_eq!(deadline, end);
                at.set(end);
                ready(())
            },
            poll_fn(|_| -> Poll<Result<(), ()>> { panic!("ready timer lost priority") }),
        ));
        assert_eq!(
            op.as_mut().poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Err(PublishError::Deadline)),
        );
    }
    let failure = failure.expect("timer expiry record");
    assert_eq!(failure.stage, PublishFailureStage::TimerBeforeFirstPoll);
    assert_eq!(failure.publish_entry_slack_ns, Some(1));
    assert_eq!(reads.get(), 1, "timer win reads only at wrapper entry");
}

#[test]
fn timer_after_observed_pending_uses_original_deadline_and_drops_same_publish() {
    let end = Instant::now() + Duration::from_secs(1);
    let at = Cell::new(end - 8 * NS);
    let reads = Cell::new(0);
    let polls = Cell::new(0);
    let drops = Cell::new(0);
    let marker = OnDrop(&drops);
    let poll_count = &polls;
    let work = poll_fn(move |_| -> Poll<Result<(), ()>> {
        let _owned = &marker;
        poll_count.set(poll_count.get() + 1);
        assert_eq!(poll_count.get(), 1, "repoll at the deadline");
        Poll::Pending
    });
    let mut failure = None;
    let pending_reads = {
        let mut op = pin!(timing(end).publish(
            &mut failure,
            counting_now(&at, &reads),
            |deadline| {
                assert_eq!(deadline, end);
                at.set(end - 5 * NS);
                let at_ref = &at;
                poll_fn(move |_| {
                    if at_ref.get() >= deadline {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                })
            },
            work,
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert_eq!(op.as_mut().poll(&mut cx), Poll::Pending);
        assert_eq!(polls.get(), 1);
        assert_eq!(drops.get(), 0);
        let pending_reads = reads.get();
        at.set(end);
        assert_eq!(
            op.as_mut().poll(&mut cx),
            Poll::Ready(Err(PublishError::PendingDeadline))
        );
        assert_eq!(polls.get(), 1);
        assert_eq!(drops.get(), 1);
        pending_reads
    };
    let failure = failure.expect("pending expiry record");
    assert_eq!(failure.stage, PublishFailureStage::TimerAfterPending);
    assert_eq!(failure.publish_entry_slack_ns, Some(8));
    assert_eq!(failure.ready_late_slack_ns, None);
    assert_eq!(pending_reads, 1, "Pending must not read the clock");
    assert_eq!(reads.get(), 1, "timer win reads only at wrapper entry");
}

#[test]
fn ready_result_keeps_success_error_and_late_completion_precedence() {
    let end = Instant::now() + Duration::from_secs(1);
    for (delta, result, want, stage) in [
        (None, Ok(7), Ok(7), None),
        (
            Some(Duration::ZERO),
            Ok(7),
            Err(PublishError::ReadyLate),
            Some(PublishFailureStage::ReadyLate),
        ),
        (
            Some(NS),
            Ok(7),
            Err(PublishError::ReadyLate),
            Some(PublishFailureStage::ReadyLate),
        ),
        (
            Some(NS),
            Err("observed work error"),
            Err(PublishError::Work("observed work error")),
            Some(PublishFailureStage::WorkError),
        ),
    ] {
        let at = Cell::new(end - NS);
        let reads = Cell::new(0);
        let mut failure = None;
        {
            let mut op = pin!(timing(end).publish(
                &mut failure,
                counting_now(&at, &reads),
                |_| std::future::pending(),
                poll_fn(|_| {
                    if let Some(delta) = delta {
                        at.set(end + delta);
                    }
                    Poll::Ready(result)
                }),
            ));
            assert_eq!(
                op.as_mut().poll(&mut Context::from_waker(Waker::noop())),
                Poll::Ready(want)
            );
        }
        assert_eq!(failure.as_ref().map(|r| r.stage), stage);
        assert_eq!(
            reads.get(),
            if result.is_ok() { 2 } else { 1 },
            "{stage:?}: read only at entry and, for Ok, the ready guard",
        );
        if let Some(failure) = failure {
            assert_eq!(
                failure.ready_late_slack_ns,
                match (stage, delta) {
                    (Some(PublishFailureStage::ReadyLate), Some(d)) if d.is_zero() => Some(0),
                    (Some(PublishFailureStage::ReadyLate), _) => Some(-1),
                    _ => None,
                },
            );
        }
    }
}

#[test]
fn dropping_pending_wrapper_cancels_once_without_a_failure_record() {
    let end = Instant::now() + Duration::from_secs(1);
    let drops = Cell::new(0);
    let marker = OnDrop(&drops);
    let mut failure = None;
    {
        let mut op = pin!(timing(end).publish(
            &mut failure,
            || end - NS,
            |_| std::future::pending(),
            poll_fn(move |_| -> Poll<Result<(), ()>> {
                let _owned = &marker;
                Poll::Pending
            }),
        ));
        assert_eq!(
            op.as_mut().poll(&mut Context::from_waker(Waker::noop())),
            Poll::Pending
        );
        assert_eq!(drops.get(), 0);
    }
    assert_eq!(drops.get(), 1);
    assert!(failure.is_none());
}

#[path = "successor_tests.rs"]
mod successor_tests;

#[test]
fn recovery_requires_lane_progress_and_is_capped_by_original_stop() {
    let now = Instant::now();
    let stop = now + Duration::from_secs(3);
    let ineligible = || panic!("ineligible lane sampled a restart clock");
    use union_core::session::ViewRate::{Hz30, Hz60};
    assert!(Recovery::arm(1, 0, Hz30, ineligible, stop).is_none());
    assert!(Recovery::arm(2, 30, Hz30, ineligible, stop).is_none());
    assert_eq!(
        Recovery::arm(2, 31, Hz30, || now, stop).unwrap().deadline(),
        stop
    );
    assert!(Recovery::arm(2, 60, Hz60, ineligible, stop).is_none());
    assert_eq!(
        Recovery::arm(2, 61, Hz60, || now, stop).unwrap().deadline(),
        stop
    );
    assert!(Recovery::arm(3, 61, Hz60, ineligible, stop).is_none());
    assert!(Recovery::arm(1, 60, Hz30, || stop, stop).is_none());
    assert_eq!(
        Recovery::arm(1, 60, Hz30, || now, stop).unwrap().deadline(),
        stop
    );
    assert_eq!(
        Recovery::arm(1, 60, Hz30, || now, now + Duration::from_secs(6))
            .unwrap()
            .deadline(),
        now + Duration::from_secs(5),
    );
}

#[test]
fn recovery_resets_then_quiesces_then_releases_before_advancing() {
    let now = Instant::now();
    let stop = now + Duration::from_secs(3);
    let recovery = Recovery(stop);
    for (reset, close, release, at, expected, cause) in [
        (
            false,
            false,
            false,
            now,
            2,
            Some("reset failed; close unverified"),
        ),
        (false, true, true, now, 2, Some("reset failed")),
        (true, false, true, now, 2, Some("close unverified")),
        (
            true,
            true,
            true,
            stop,
            2,
            Some("live video recovery deadline"),
        ),
        (true, true, false, now, 3, Some("release failed")),
        (true, true, true, now, 4, None),
    ] {
        let events = std::cell::RefCell::new(Vec::new());
        let retired = recovery.retire(
            &mut true,
            || at,
            |held| {
                assert!(*held);
                events.borrow_mut().push("reset");
                if reset {
                    Ok(())
                } else {
                    Err("reset failed".into())
                }
            },
            |deadline| {
                assert_eq!(deadline, stop);
                events.borrow_mut().push("verified native close");
                if close {
                    Ok(())
                } else {
                    Err("close unverified".into())
                }
            },
            |held| {
                assert!(*held);
                events.borrow_mut().push("release ticket");
                if release {
                    *held = false;
                    Ok(())
                } else {
                    Err("release failed".into())
                }
            },
        );
        let result = retired.and_then(|(retired, ())| {
            retired.request(now, || {
                events.borrow_mut().push("advance");
                Ok(())
            })
        });
        assert_eq!(
            &*events.borrow(),
            &[
                "reset",
                "verified native close",
                "release ticket",
                "advance"
            ][..expected]
        );
        assert_eq!(result.err().as_deref(), cause);
    }
}

#[test]
fn recovery_cutoff_is_rechecked_after_ticket_release_before_advance() {
    let now = Instant::now();
    let stop = now + Duration::from_secs(1);
    let (retired, ()) = Recovery(stop)
        .retire(&mut (), || now, |_| Ok(()), |_| Ok(()), |_| Ok(()))
        .unwrap();
    assert!(
        retired
            .request(stop, || panic!("advance at capture stop"))
            .is_err()
    );
}

#[test]
fn absent_publish_failure_remains_backward_compatible() {
    let report = LiveView::new();
    let legacy = serde_json::to_value(report).unwrap();
    assert!(legacy.get("publish_failure").is_none());
    assert!(legacy.get("recovery").is_none());
    let decoded = serde_json::from_value::<LiveView>(legacy).unwrap();
    assert!(decoded.publish_failure.is_none());
    assert!(decoded.recovery.is_none());
}

fn established_view(end: Instant) -> LiveView {
    let mut view = LiveView::new();
    {
        let mut op = pin!(timing(end).publish(
            &mut view.publish_failure,
            || end - NS,
            |_| std::future::pending(),
            ready(Ok::<_, &str>(())),
        ));
        assert_eq!(
            op.as_mut().poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Ok(()))
        );
    }
    view.frames_published += 1;
    view
}

#[test]
fn submitted_age_uses_ordered_recovery_without_repoll_or_output() {
    use super::{EncoderAdmission, wait_for_submitted_output};
    use union_net::VideoFailure;

    let end = Instant::now();
    let stop = end + Duration::from_secs(1);
    let live = Admission::new();
    assert!(live.activate());
    let mut view = established_view(end);
    let polled = Cell::new(0);
    let slept = Cell::new(0);
    let error = wait_for_submitted_output(
        || {
            if slept.get() == 0 {
                Ok(live.admit().unwrap())
            } else {
                Err(EncoderAdmission::<&str>::Writer(
                    VideoFailure::FrameAge.into(),
                ))
            }
        },
        || {
            assert_eq!(polled.replace(1), 0, "no repoll after refusal");
            Ok(None)
        },
        || {
            assert!(live.is_live(), "poll permit dropped before sleeping");
            assert_eq!(slept.replace(1), 0);
            Ok(())
        },
    )
    .unwrap_err();
    assert_eq!((polled.get(), slept.get()), (1, 1));
    let failure = FrameFailure::from_encode(error, |error| error.into_native(|_| "aged").into());
    let recovery = failure
        .arm_recovery(&mut view, &live, 1, || end, stop)
        .expect("post-ProcessInput FrameAge must retire the established lane");
    let step = Cell::new(0);
    let mut held = Some((1, 1, 40_000));
    let (retired, ()) = recovery
        .retire(
            &mut held,
            || end,
            |ticket| {
                assert_eq!(*ticket, Some((1, 1, 40_000)));
                assert_eq!(step.replace(1), 0);
                Ok(())
            },
            |deadline| {
                assert_eq!(deadline, stop);
                assert_eq!(step.replace(2), 1);
                Ok(())
            },
            |ticket| {
                assert_eq!(step.replace(3), 2);
                assert_eq!(ticket.take(), Some((1, 1, 40_000)));
                Ok(())
            },
        )
        .unwrap();
    retired
        .request(end, || {
            assert!(held.is_none());
            assert_eq!(step.replace(4), 3);
            Ok(())
        })
        .unwrap();
    assert_eq!(step.get(), 4);
    assert_eq!(view.frames_published, 1);
    assert!(view.publish_failure.is_none());
}

#[test]
fn only_typed_output_wait_age_can_arm_discard() {
    use super::{EncodeFailure, EncoderAdmission, wait_for_submitted_output};
    use union_host_windows::{stream::Event, writer::WriterError};
    use union_net::VideoFailure;

    let end = Instant::now();
    let stop = end + Duration::from_secs(1);
    let age = || EncoderAdmission::Writer(VideoFailure::FrameAge.into());
    let describe = |error: EncodeFailure<&str>| {
        error
            .into_native(|error| match error {
                WriterError::Transport(VideoFailure::FrameAge) => {
                    "outstanding video frame exceeded its age budget"
                }
                _ => "other writer error",
            })
            .to_owned()
    };
    let live = Admission::new();
    assert!(live.activate());
    // HaveOutput wins the event wait. The next native guard is outside the
    // classifier, even if it sees exactly the same writer error.
    wait_for_submitted_output(
        || Ok::<_, EncoderAdmission<&str>>(()),
        || Ok(Some(Event::HaveOutput)),
        || panic!("waited after observing HaveOutput"),
    )
    .unwrap();
    for (error, exterior) in [
        // These are the ordinary admission conversions used both before
        // ProcessInput and after HaveOutput, not the typed wait conversion.
        (
            age().into(),
            "outstanding video frame exceeded its age budget",
        ),
        (
            age().into(),
            "outstanding video frame exceeded its age budget",
        ),
        (
            wait_for_submitted_output(
                || Ok::<_, EncoderAdmission<&str>>(()),
                || Err("hardware MFT phase deadline expired"),
                || panic!("waited after poll error"),
            )
            .unwrap_err(),
            "hardware MFT phase deadline expired",
        ),
        (
            wait_for_submitted_output(
                || {
                    Err::<(), _>(EncoderAdmission::Native(
                        "authenticated control authority ended",
                    ))
                },
                || panic!("polled without authority"),
                || panic!("slept without authority"),
            )
            .unwrap_err(),
            "authenticated control authority ended",
        ),
        (
            wait_for_submitted_output(
                || {
                    Err::<(), _>(EncoderAdmission::Writer(WriterError::State(
                        "no matching ticket",
                    )))
                },
                || panic!("polled with a rejected ticket"),
                || panic!("slept with a rejected ticket"),
            )
            .unwrap_err(),
            "other writer error",
        ),
    ] {
        let mut view = established_view(end);
        let failure = FrameFailure::from_encode(error, describe);
        assert!(
            failure
                .arm_recovery(&mut view, &live, 1, || panic!("terminal cause armed"), stop)
                .is_none()
        );
        assert_eq!(failure.detail(), exterior);
        assert!(view.recovery.is_none());
    }

    // Exact age can be refused even at the first post-submit guard. No
    // assertion about unseen queued hardware events follows from this cut.
    for (generation, published, revoked, cap, expected) in [
        (1, 1, false, stop, true),
        (1, 0, false, stop, false),
        (2, 1, false, stop, false),
        (1, 1, true, stop, false),
        (1, 1, false, end, false),
    ] {
        let live = Admission::new();
        assert!(live.activate());
        let mut view = LiveView::new();
        view.frames_published = published;
        let error = wait_for_submitted_output(
            || Err::<(), _>(age()),
            || panic!("polled after first guard refused"),
            || panic!("slept after first guard refused"),
        )
        .unwrap_err();
        if revoked {
            live.revoke();
        }
        let failure = FrameFailure::from_encode(error, describe);
        assert_eq!(
            failure
                .arm_recovery(&mut view, &live, generation, || end, cap)
                .is_some(),
            expected
        );
        assert_eq!(view.recovery.is_some(), expected);
        assert_eq!(
            failure.detail(),
            "outstanding video frame exceeded its age budget"
        );
    }
}

#[test]
fn discard_close_and_release_refusals_never_advance() {
    use super::{EncoderAdmission, wait_for_submitted_output};
    use union_net::VideoFailure;

    let end = Instant::now();
    let stop = end + Duration::from_secs(1);
    for (fault, expected_calls) in [
        ("reset", 2),
        ("close", 2),
        ("late close", 2),
        ("release", 3),
        ("revoked", 3),
        ("late release", 3),
        ("none", 4),
    ] {
        let live = Admission::new();
        assert!(live.activate());
        let mut view = established_view(end);
        let error = wait_for_submitted_output(
            || {
                Err::<(), _>(EncoderAdmission::<&str>::Writer(
                    VideoFailure::FrameAge.into(),
                ))
            },
            || panic!("unexpected poll"),
            || panic!("unexpected sleep"),
        )
        .unwrap_err();
        let recovery = FrameFailure::from_encode(error, |_| "writer age".into())
            .arm_recovery(&mut view, &live, 1, || end, stop)
            .unwrap();
        let now = Cell::new(end);
        let calls = Cell::new(0);
        let mut ticket = Some((1, 1, 40_000));
        let result = recovery
            .retire(
                &mut ticket,
                || now.get(),
                |held| {
                    assert_eq!(*held, Some((1, 1, 40_000)));
                    assert_eq!(calls.replace(1), 0);
                    if fault == "reset" {
                        Err(fault.into())
                    } else {
                        Ok(())
                    }
                },
                |_| {
                    assert_eq!(calls.replace(2), 1);
                    if fault == "revoked" {
                        live.revoke();
                    }
                    if fault == "late close" {
                        now.set(stop);
                    }
                    if fault == "close" {
                        Err(fault.into())
                    } else {
                        Ok(())
                    }
                },
                |held| {
                    assert_eq!(*held, Some((1, 1, 40_000)));
                    assert_eq!(calls.replace(3), 2);
                    if fault == "release" {
                        return Err(fault.into());
                    }
                    if fault == "late release" {
                        now.set(stop);
                    }
                    *held = None;
                    Ok(())
                },
            )
            .and_then(|(retired, ())| {
                {
                    let _permit = retired.admit_restart(&live, || now.get())?;
                }
                retired.request(now.get(), || {
                    assert!(ticket.is_none());
                    assert_eq!(calls.replace(4), 3);
                    Ok(())
                })
            });
        assert_eq!(calls.get(), expected_calls, "{fault}");
        assert_eq!(result.is_ok(), fault == "none", "{fault}");
        assert_eq!(
            ticket.is_some(),
            matches!(fault, "reset" | "close" | "late close" | "release")
        );
    }
}

#[derive(Clone, Copy)]
enum Work {
    Unpolled,
    Pending,
    Ready(Result<(), &'static str>),
}

fn rejected_publish(
    view: &mut LiveView,
    end: Instant,
    expired_at_entry: bool,
    work: Work,
) -> FrameFailure {
    let at = Cell::new(if expired_at_entry { end + NS } else { end - NS });
    let drops = Cell::new(0);
    let polls = Cell::new(0);
    let marker = OnDrop(&drops);
    let at_ref = &at;
    let polls_ref = &polls;
    let work_future = poll_fn(move |_| {
        let _owned = &marker;
        polls_ref.set(polls_ref.get() + 1);
        match work {
            Work::Unpolled => panic!("unpolled work reached the writer"),
            Work::Pending => Poll::Pending,
            Work::Ready(result) => {
                at_ref.set(end);
                Poll::Ready(result)
            }
        }
    });
    let mut op = pin!(timing(end).publish(
        &mut view.publish_failure,
        || at.get(),
        |deadline| {
            assert_eq!(deadline, end, "original freshness cutoff");
            assert!(!expired_at_entry, "entry expiry never constructs a timer");
            if matches!(work, Work::Unpolled) {
                at.set(end);
            }
            let at_ref = &at;
            poll_fn(move |_| {
                if at_ref.get() >= deadline {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
        },
        work_future
    ));
    let mut cx = Context::from_waker(Waker::noop());
    if matches!(work, Work::Pending) {
        assert_eq!(op.as_mut().poll(&mut cx), Poll::Pending);
        assert_eq!((polls.get(), drops.get()), (1, 0));
        at.set(end);
    }
    let Poll::Ready(Err(error)) = op.as_mut().poll(&mut cx) else {
        panic!("expected publish failure");
    };
    assert_eq!(
        (polls.get(), drops.get()),
        (usize::from(!matches!(work, Work::Unpolled)), 1),
        "no work repoll; original work is dropped before the decision"
    );
    FrameFailure::from_publish(error)
}

#[test]
fn expired_produced_reference_enters_ordered_retirement_without_any_publish_poll() {
    let end = Instant::now() + Duration::from_secs(1);
    let now = end + NS;
    let live = Admission::new();
    assert!(live.activate());
    let mut view = established_view(end);
    let failure = rejected_publish(&mut view, end, true, Work::Unpolled);
    let diagnostic = view.publish_failure.as_ref().unwrap();
    assert_eq!(diagnostic.stage, PublishFailureStage::ExpiredAtEntry);
    assert_eq!(diagnostic.publish_entry_slack_ns, Some(-1));
    assert_eq!(view.frames_published, 1);
    let recovery = failure
        .arm_recovery(&mut view, &live, 1, || now, now + Duration::from_secs(7))
        .expect(
            "expired-at-entry validated reference must enter retirement on an established lane",
        );
    assert_eq!(recovery.deadline(), now + Duration::from_secs(5));
    assert!(view.publish_failure.is_none());
    let receipt = view.recovery.unwrap();
    assert_eq!(receipt.old_frames_published, 1);
    assert_eq!(receipt.successor_frames_published, 0);
    assert_eq!(receipt.stage, RecoveryStage::Triggered);
    let super::RecoveryTrigger::Publish(trigger) = receipt.trigger else {
        panic!("expected publish trigger")
    };
    assert_eq!(trigger.stage, PublishFailureStage::ExpiredAtEntry);
    assert_eq!(trigger.publish_entry_slack_ns, Some(-1));

    let turn = Cell::new(0);
    let mut held = Some((1, 1)); // (generation, sequence); real Order tested separately.
    let (retired, ()) = recovery
        .retire(
            &mut held,
            || now,
            |ticket| {
                assert_eq!(*ticket, Some((1, 1)));
                assert_eq!(turn.replace(1), 0);
                Ok(())
            },
            |deadline| {
                assert_eq!(deadline, recovery.deadline());
                assert_eq!(turn.replace(2), 1);
                Ok(())
            },
            |ticket| {
                assert_eq!(turn.replace(3), 2);
                assert_eq!(ticket.take(), Some((1, 1)));
                Ok(())
            },
        )
        .unwrap();
    retired
        .request(now, || {
            assert!(held.is_none());
            assert_eq!(turn.replace(4), 3);
            Ok(())
        })
        .unwrap();
    assert_eq!(turn.get(), 4);
    assert_eq!(
        view.frames_published, 1,
        "retirement did not commit the aged frame"
    );
}

#[test]
fn entry_expiry_remains_terminal_for_zero_successor_revoked_or_at_and_after_stop() {
    let end = Instant::now() + Duration::from_secs(1);
    let now = end + NS;
    for (generation, published, revoke, stop) in [
        (1, false, false, now + NS),
        (2, true, false, now + NS),
        (1, true, true, now + NS),
        (1, true, false, now),
        (1, true, false, now - NS),
    ] {
        let live = Admission::new();
        assert!(live.activate());
        let mut view = if published {
            established_view(end)
        } else {
            LiveView::new()
        };
        let failure = rejected_publish(&mut view, end, true, Work::Unpolled);
        if revoke {
            live.revoke();
        }
        assert!(
            failure
                .arm_recovery(&mut view, &live, generation, || now, stop)
                .is_none()
        );
        assert_eq!(failure.detail(), "publish live AU: deadline");
        assert_eq!(
            view.publish_failure.unwrap().stage,
            PublishFailureStage::ExpiredAtEntry
        );
        assert!(view.recovery.is_none());
    }
}

#[test]
fn inner_writer_age_restarts_only_established_output_and_preserves_pending_evidence() {
    use union_host_windows::writer::WriterError;
    use union_net::VideoFailure;
    let end = Instant::now() + Duration::from_secs(1);
    let live = Admission::new();
    assert!(live.activate());
    for (sequence, pending) in [(0, true), (3480, false), (3480, true)] {
        let mut view = established_view(end);
        view.frames_published = sequence;
        let mut work = Some(pending);
        let error = {
            let mut publish = pin!(timing(end).publish(
                &mut view.publish_failure,
                || end - Duration::from_nanos(202_327_800),
                |_| std::future::pending(),
                poll_fn(|_| {
                    if work.take() == Some(true) {
                        return Poll::Pending;
                    }
                    Poll::Ready(Err::<(), WriterError>(VideoFailure::FrameAge.into()))
                })
            ));
            let mut cx = Context::from_waker(Waker::noop());
            if pending {
                assert!(publish.as_mut().poll(&mut cx).is_pending());
            }
            let Poll::Ready(Err(error)) = publish.as_mut().poll(&mut cx) else {
                panic!("missing writer error")
            };
            error
        };
        let diagnostic = view.publish_failure.as_mut().unwrap();
        let failure = FrameFailure::from_publish(error.classify_age(sequence, diagnostic));
        assert_eq!(diagnostic.publish_entry_slack_ns, Some(202_327_800));
        let recovery =
            failure.arm_recovery(&mut view, &live, 1, || end, end + Duration::from_secs(2));
        if sequence == 0 {
            assert!(recovery.is_none());
            assert_eq!(
                view.publish_failure.unwrap().stage,
                PublishFailureStage::WorkError
            );
        } else {
            assert!(recovery.is_some());
            let super::RecoveryTrigger::Publish(trigger) = view.recovery.unwrap().trigger else {
                panic!("expected publish")
            };
            assert_eq!(
                trigger.stage,
                if pending {
                    PublishFailureStage::WriterFrameAgeAfterPending
                } else {
                    PublishFailureStage::WriterFrameAge
                }
            );
            assert_eq!(view.frames_published, 3480);
        }
    }
}

#[test]
fn pending_keeps_recovery_but_before_first_poll_work_errors_and_ready_late_do_not() {
    use PublishFailureStage::*;
    let end = Instant::now() + Duration::from_secs(1);
    let stop = end + Duration::from_secs(2);
    let live = Admission::new();
    assert!(live.activate());
    for (work, stage, detail, eligible) in [
        (
            Work::Pending,
            TimerAfterPending,
            "publish live AU: deadline",
            true,
        ),
        (
            Work::Unpolled,
            TimerBeforeFirstPoll,
            "publish live AU: deadline",
            false,
        ),
        (
            Work::Ready(Err("codec failure")),
            WorkError,
            "publish live AU: codec failure",
            false,
        ),
        (
            Work::Ready(Err("connection closed")),
            WorkError,
            "publish live AU: connection closed",
            false,
        ),
        (
            Work::Ready(Ok(())),
            ReadyLate,
            "publish live AU: late completion",
            false,
        ),
    ] {
        let mut view = established_view(end);
        let failure = rejected_publish(&mut view, end, false, work);
        assert_eq!(view.publish_failure.as_ref().unwrap().stage, stage);
        let recovery = failure.arm_recovery(
            &mut view,
            &live,
            1,
            || {
                assert!(eligible, "terminal paths must not enter recovery");
                end
            },
            stop,
        );
        if eligible {
            assert_eq!(recovery.unwrap().deadline(), stop);
            let super::RecoveryTrigger::Publish(trigger) = view.recovery.unwrap().trigger else {
                panic!("expected publish trigger")
            };
            assert_eq!(trigger.stage, stage);
            assert_eq!(
                recovery_error(1, stage, "reset failed".into()),
                "generation 1 publish live AU: deadline after Pending; recovery: reset failed"
            );
            assert!(view.publish_failure.is_none());
        } else {
            assert!(recovery.is_none() && view.recovery.is_none());
            assert_eq!(view.publish_failure.unwrap().stage, stage);
        }
        assert_eq!(failure.detail(), detail);
        assert_eq!(view.frames_published, 1);
    }
    let mut view = established_view(end);
    let failure = FrameFailure::from("native encode: failed validation".to_owned());
    assert!(
        failure
            .arm_recovery(
                &mut view,
                &live,
                1,
                || panic!("native error tried to recover"),
                stop
            )
            .is_none()
    );
    assert_eq!(failure.detail(), "native encode: failed validation");
}

#[test]
fn entry_expiry_preserves_trigger_when_retirement_fails_or_advance_expires() {
    let end = Instant::now() + Duration::from_secs(1);
    let now = end + NS;
    let stop = now + Duration::from_secs(2);
    let live = Admission::new();
    assert!(live.activate());
    for quiesced in [false, true] {
        let mut view = established_view(end);
        let failure = rejected_publish(&mut view, end, true, Work::Unpolled);
        let recovery = failure
            .arm_recovery(&mut view, &live, 1, || now, stop)
            .expect("entry-expiry diagnostic test requires retirement");
        let retired = recovery.retire(
            &mut (),
            || now,
            |_| Ok(()),
            |_| {
                if quiesced {
                    Ok(())
                } else {
                    Err("close unverified".into())
                }
            },
            |_| {
                assert!(quiesced, "unverified close cannot release the ticket");
                Ok(())
            },
        );
        let error = retired
            .and_then(|(retired, ())| {
                retired.request(stop, || panic!("advanced at the original stop"))
            })
            .unwrap_err();
        let recovery = view.recovery.unwrap();
        let super::RecoveryTrigger::Publish(ref trigger) = recovery.trigger else {
            panic!("expected publish trigger")
        };
        assert_eq!(trigger.stage, PublishFailureStage::ExpiredAtEntry);
        assert_eq!(trigger.publish_entry_slack_ns, Some(-1));
        assert_eq!(
            recovery.trigger.recovery_error(1, view.codec, error),
            format!(
                "generation 1 publish live AU: deadline expired at entry; recovery: {}",
                if quiesced {
                    "live video recovery deadline"
                } else {
                    "close unverified"
                },
            )
        );
    }
}
