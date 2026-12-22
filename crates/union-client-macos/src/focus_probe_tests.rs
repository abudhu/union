use super::*;
use std::cell::Cell;
use union_core::wire::CAP_INPUT;

const OWNER: SessionInfo = SessionInfo {
    session: [3; 16],
    generation: 1,
    capabilities: CAP_INPUT,
};
const CONFIRMED: Observation = Observation {
    epoch: 5,
    gesture: true,
    inside: true,
    owned: true,
    exited: false,
    lost: false,
    drag: false,
    closed: false,
};
const EXITED: Observation = Observation {
    inside: false,
    exited: true,
    ..CONFIRMED
};

fn live(acknowledged_lease: bool) -> Option<LiveSession> {
    Some(LiveSession {
        info: OWNER,
        acknowledged_lease,
    })
}

fn begin_leave() -> Intent {
    let mut intent = Intent::new(FocusMode::Click, OWNER);
    assert!(intent.enter(CONFIRMED, live(false)));
    intent.observe(EXITED);
    assert!(intent.handoff.is_some());
    intent
}

#[test]
fn no_restore_on_no_change_or_ambiguous_owner() {
    for (outcome, owner) in [
        (FocusLeaveOutcome::NoChange, Some(OWNER)),
        (FocusLeaveOutcome::Ordered, None),
        (
            FocusLeaveOutcome::Ordered,
            Some(SessionInfo {
                generation: 2,
                ..OWNER
            }),
        ),
    ] {
        let mut intent = begin_leave();
        assert!(intent.settle(outcome, owner, EXITED).is_err());
        assert!(!intent.enter(CONFIRMED, live(false)));
    }
}

#[test]
fn actual_gesture_local_confirmation_and_current_ack_are_all_required() {
    let mut intent = Intent::new(FocusMode::Hover, OWNER);
    assert!(!intent.enter(
        Observation {
            gesture: false,
            ..CONFIRMED
        },
        live(false)
    ));
    assert!(!intent.enter(
        Observation {
            owned: false,
            ..CONFIRMED
        },
        live(false)
    ));
    assert!(!intent.ready(CONFIRMED, live(true)));
    assert!(
        !intent.enter(CONFIRMED, live(false)),
        "a broken confirmation cannot be revived"
    );
    let mut intent = Intent::new(FocusMode::Hover, OWNER);
    assert!(intent.enter(CONFIRMED, live(false)));
    assert!(!intent.ready(CONFIRMED, live(false)));
    assert!(!intent.ready(
        Observation {
            owned: false,
            ..CONFIRMED
        },
        live(true)
    ));
    assert!(intent.ready(CONFIRMED, live(true)));
}

#[test]
fn late_ack_after_drag_or_close_during_acquire_cannot_reopen_intent() {
    for veto in [
        Observation {
            drag: true,
            ..CONFIRMED
        },
        Observation {
            closed: true,
            ..CONFIRMED
        },
        Observation {
            lost: true,
            ..CONFIRMED
        },
    ] {
        let mut intent = Intent::new(FocusMode::Hover, OWNER);
        assert!(intent.enter(CONFIRMED, live(false)));
        intent.observe(veto);
        assert!(
            !intent.ready(CONFIRMED, live(true)),
            "late ack re-opened intent"
        );
        assert!(
            !intent
                .settle(FocusLeaveOutcome::Ordered, Some(OWNER), EXITED)
                .unwrap()
        );
    }
}

#[test]
fn drag_close_and_ownership_loss_during_write_veto_restore_even_after_a_clean_sample() {
    for veto in [
        Observation {
            drag: true,
            ..EXITED
        },
        Observation {
            closed: true,
            ..EXITED
        },
        Observation {
            lost: true,
            ..EXITED
        },
    ] {
        let mut intent = begin_leave();
        intent.observe(veto);
        assert!(
            !intent
                .settle(FocusLeaveOutcome::Ordered, Some(OWNER), EXITED)
                .unwrap(),
            "restore survived a pending-write veto"
        );
    }
}

#[tokio::test]
async fn a_pending_write_services_a_veto_before_settlement_without_retry() {
    let mut intent = begin_leave();
    let pending = Cell::new(0);
    let observations = Cell::new(0);
    let outcome = drive_write(
        poll_fn(|_| {
            if observations.get() == 0 {
                pending.set(pending.get() + 1);
                Poll::Pending
            } else {
                Poll::Ready(Ok(FocusLeaveOutcome::Ordered))
            }
        }),
        || {
            assert!(pending.get() > 0);
            if observations.get() == 0 {
                intent.observe(Observation {
                    drag: true,
                    ..EXITED
                });
            }
            observations.set(observations.get() + 1);
            Ok(())
        },
    )
    .await
    .unwrap();
    assert_eq!(
        observations.get(),
        2,
        "pending tick and fresh completion sample"
    );
    assert!(!intent.settle(outcome, Some(OWNER), EXITED).unwrap());
}

#[test]
fn matching_ordered_exit_is_eligible_for_one_immediate_native_check() {
    let mut intent = begin_leave();
    assert!(
        intent
            .settle(FocusLeaveOutcome::Ordered, Some(OWNER), EXITED)
            .unwrap()
    );
    assert!(
        intent
            .settle(FocusLeaveOutcome::Ordered, Some(OWNER), EXITED)
            .is_err()
    );
}

#[tokio::test]
async fn cleanup_transport_error_never_returns_an_ordered_outcome_or_retries() {
    let attempts = Cell::new(0);
    let result = drive_write::<FocusLeaveOutcome>(
        poll_fn(|_| {
            attempts.set(attempts.get() + 1);
            Poll::Ready(Err(SessionFailure::EndOfControl))
        }),
        || Ok(()),
    )
    .await;
    assert_eq!(result.unwrap_err(), "control stream ended");
    assert_eq!(attempts.get(), 1);
}
