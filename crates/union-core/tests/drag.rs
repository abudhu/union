use std::num::NonZeroU64;
use union_core::{
    clipboard::Directions,
    drag::{Drag, Gesture, LocalDirection, Ticket},
};

fn id(serial: u64) -> NonZeroU64 {
    NonZeroU64::new(serial).unwrap()
}

fn gesture(serial: u64) -> Gesture {
    Gesture {
        session: [1; 16],
        generation: 7,
        serial: id(serial),
    }
}

fn ticket(serial: u64, direction: LocalDirection) -> Ticket {
    Ticket {
        gesture: gesture(serial),
        offer: id(serial),
        direction,
    }
}

fn both() -> Drag {
    Drag::new(
        [1; 16],
        7,
        Directions {
            send: true,
            receive: true,
        },
    )
}

#[test]
fn drag_copy_requires_the_exact_local_approval_and_original_gesture() {
    let t = ticket(1, LocalDirection::Receive);
    let mut drag = both();
    assert!(drag.offer(t));
    assert!(!drag.approve(Ticket { offer: id(2), ..t }));
    assert!(!drag.verified(t));
    assert!(!drag.begin_native(t, t.gesture));
    assert!(drag.approve(t));
    assert!(drag.verified(t));
    assert!(!drag.begin_native(t, gesture(2)));
    assert!(drag.begin_native(t, t.gesture));
    assert!(!drag.request_drop(t, gesture(2)));
    assert!(drag.request_drop(t, t.gesture));
    assert!(!drag.request_drop(t, t.gesture));
    assert!(drag.finish(t));
    assert!(!drag.finish(t));
    assert!(!drag.offer(t));
}

#[test]
fn drag_copy_rejects_disabled_old_and_cross_admission_offers() {
    let incoming = ticket(1, LocalDirection::Receive);
    let mut drag = Drag::new(
        [1; 16],
        7,
        Directions {
            send: true,
            receive: false,
        },
    );
    assert!(!drag.offer(incoming));
    let outgoing = Ticket {
        direction: LocalDirection::Send,
        ..incoming
    };
    assert!(!drag.offer(Ticket {
        gesture: Gesture {
            session: [2; 16],
            ..outgoing.gesture
        },
        ..outgoing
    }));
    assert!(!drag.offer(Ticket {
        gesture: Gesture {
            generation: 6,
            ..outgoing.gesture
        },
        ..outgoing
    }));
    assert!(drag.offer(outgoing));
    assert!(!drag.offer(ticket(2, LocalDirection::Send)));
    drag.cancel();
    assert!(!drag.offer(outgoing));
    assert!(drag.offer(ticket(2, LocalDirection::Send)));
}

#[test]
fn drag_copy_leave_pause_escape_disconnect_and_premature_drop_cannot_commit_late() {
    for (event, timing) in [
        ("leave", 0),
        ("pause", 1),
        ("escape", 2),
        ("disconnect", 3),
        ("promise failure", 3),
        ("layout change", 2),
        ("early drop", 1),
    ] {
        let t = ticket(1, LocalDirection::Receive);
        let mut drag = both();
        assert!(drag.offer(t));
        if timing >= 1 {
            assert!(drag.approve(t));
        }
        if timing >= 2 {
            assert!(drag.verified(t));
            assert!(drag.begin_native(t, t.gesture));
        }
        if timing >= 3 {
            assert!(drag.request_drop(t, t.gesture));
        }
        if event == "early drop" {
            assert!(!drag.request_drop(t, t.gesture));
        } else {
            drag.cancel();
        }
        assert!(!drag.approve(t));
        assert!(!drag.verified(t));
        assert!(!drag.begin_native(t, t.gesture));
        assert!(!drag.request_drop(t, t.gesture));
        assert!(!drag.finish(t));
        assert!(!drag.offer(t));
    }
}
