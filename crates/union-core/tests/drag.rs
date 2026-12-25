use std::num::NonZeroU64;
use union_core::{
    clipboard::Directions,
    drag::{Binding, Drag, Event, Gesture, Origin, Outcome, Position, Signal},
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

fn both(origin: Origin) -> Drag {
    Drag::new(
        [1; 16],
        7,
        Directions {
            send: true,
            receive: true,
        },
        origin,
    )
}

#[test]
fn drag_copy_requires_peer_release_after_native_ready_and_actual_outcome() {
    let (mut src, mut dst) = (both(Origin::Host), both(Origin::Client));
    let sent = src.offer(gesture(41), id(1)).unwrap();
    assert!(dst.inbound(src.outbound(0).unwrap(), 0));
    let binding = dst.binding().unwrap();
    assert_eq!(binding.source, sent.gesture);
    assert!(
        dst.approve(
            Binding {
                offer: id(2),
                ..binding
            },
            gesture(5)
        )
        .is_none()
    );
    assert!(!dst.begin_native());
    let received = dst.approve(binding, gesture(5)).unwrap();
    assert!(!dst.matches(received, sent.gesture));
    assert!(dst.matches(received, gesture(5)));
    assert!(dst.begin_native());
    assert!(!dst.request_drop());
    assert!(!src.native_ready());
    let position = Position { x: 7, y: 8 };
    assert!(!src.position(position));
    assert!(!dst.inbound(
        Signal {
            binding,
            event: Event::Position(position)
        },
        2
    ));
    assert!(!dst.apply_position(|_| panic!("Finder must use its local gesture")));
    assert!(dst.native_ready());
    let ready = dst.outbound(3).unwrap();
    assert_eq!(ready.event, Event::Ready(None));
    assert!(src.inbound(ready, 3));
    assert!(!dst.request_drop());
    assert!(src.release(None));
    assert!(!src.release(None));
    let release = src.outbound(4).unwrap();
    assert!(!dst.inbound(release, 3));
    assert!(dst.inbound(release, 4));
    assert!(!dst.inbound(release, 5));
    assert!(dst.request_drop());
    assert!(!dst.request_drop());
    assert_eq!(src.take_outcome(sent), None);
    assert!(dst.finish(Outcome::Failed));
    let completion = dst.outbound(5).unwrap();
    assert!(!src.inbound(completion, 4));
    assert!(src.inbound(completion, 5));
    assert!(!src.inbound(completion, 6));
    assert_eq!(src.take_outcome(sent), Some(Outcome::Failed));
    assert_eq!(src.take_outcome(sent), None);
    assert!(src.offer(sent.gesture, id(2)).is_none());
    assert!(!dst.inbound(
        Signal {
            binding: Binding {
                offer: id(2),
                ..binding
            },
            event: Event::Bind
        },
        6
    ));
    let second = src.offer(gesture(42), id(2)).unwrap();
    assert!(dst.inbound(src.outbound(6).unwrap(), 6));
    let second_binding = dst.binding().unwrap();
    assert_eq!(second_binding.source, second.gesture);
    assert!(dst.approve(second_binding, received.gesture).is_none());
    assert!(dst.approve(second_binding, gesture(6)).is_some());
}

#[test]
fn drag_copy_binds_origin_generation_session_and_offer() {
    let mut dst = both(Origin::Host);
    let binding = Binding {
        source: gesture(9),
        offer: id(2),
        origin: Origin::Client,
    };
    for invalid in [
        Binding {
            origin: Origin::Host,
            ..binding
        },
        Binding {
            source: Gesture {
                session: [2; 16],
                ..binding.source
            },
            ..binding
        },
        Binding {
            source: Gesture {
                generation: 6,
                ..binding.source
            },
            ..binding
        },
    ] {
        assert!(!dst.inbound(
            Signal {
                binding: invalid,
                event: Event::Bind
            },
            0
        ));
    }
    let mut send_only = Drag::new(
        [1; 16],
        7,
        Directions {
            send: true,
            receive: false,
        },
        Origin::Host,
    );
    let open = Signal {
        binding,
        event: Event::Bind,
    };
    assert!(!send_only.inbound(open, 0));
    assert!(dst.inbound(open, 0));
    assert!(!dst.inbound(open, 1));
    assert!(!dst.inbound(
        Signal {
            event: Event::Release,
            ..open
        },
        1
    ));
    assert!(dst.approve(binding, gesture(1)).is_some());
    assert!(dst.begin_native());
    assert!(dst.inbound(
        Signal {
            event: Event::Position(Position { x: 7, y: 8 }),
            ..open
        },
        1
    ));
    assert!(dst.apply_position(|_| true));
    assert!(dst.native_ready());
    assert!(dst.outbound(2).is_some());
    for invalid in [
        Binding {
            origin: Origin::Host,
            ..binding
        },
        Binding {
            offer: id(3),
            ..binding
        },
        Binding {
            source: gesture(10),
            ..binding
        },
    ] {
        assert!(!dst.inbound(
            Signal {
                binding: invalid,
                event: Event::Release
            },
            3
        ));
        assert!(!dst.request_drop());
    }
}

#[test]
fn windows_readiness_requires_a_position_applied_for_this_offer() {
    for send_position in [false, true] {
        let (mut src, mut dst) = (both(Origin::Client), both(Origin::Host));
        src.offer(gesture(41), id(1)).unwrap();
        assert!(dst.inbound(src.outbound(0).unwrap(), 0));
        let binding = dst.binding().unwrap();
        assert!(dst.approve(binding, gesture(2)).is_some());
        assert!(dst.begin_native());
        if send_position {
            assert!(src.position(Position { x: 7, y: 8 }));
            assert!(dst.inbound(src.outbound(1).unwrap(), 1));
        }
        assert!(!dst.native_ready());
        assert!(dst.outbound(1).is_none());
        assert!(!src.inbound(
            Signal {
                binding,
                event: Event::Ready(None)
            },
            2
        ));
        assert!(!src.source_ready());
        assert!(!src.release(Some(Position { x: 7, y: 8 })));
        assert!(dst.inbound(src.outbound(2).unwrap(), 2));
        assert!(!dst.request_drop());
    }
}

#[test]
fn a_new_windows_offer_cannot_reuse_the_previous_offers_applied_position() {
    let (mut src, mut dst) = (both(Origin::Client), both(Origin::Host));
    let initial = src.offer(gesture(41), id(1)).unwrap();
    assert!(dst.inbound(src.outbound(0).unwrap(), 0));
    assert!(dst.approve(dst.binding().unwrap(), gesture(2)).is_some());
    assert!(dst.begin_native());
    let position = Position { x: 7, y: 8 };
    assert!(src.position(position));
    assert!(dst.inbound(src.outbound(1).unwrap(), 1));
    assert!(dst.apply_position(|received| received == position));
    assert!(dst.native_ready());
    let old_ready = dst.outbound(2).unwrap();
    assert_eq!(old_ready.event, Event::Ready(Some(1)));
    assert!(src.inbound(old_ready, 2));
    assert!(src.release(Some(position)));
    assert!(dst.inbound(src.outbound(3).unwrap(), 3));
    assert!(dst.request_drop());
    assert!(dst.finish(Outcome::Copied));
    assert!(src.inbound(dst.outbound(4).unwrap(), 4));
    assert_eq!(src.take_outcome(initial), Some(Outcome::Copied));

    src.offer(gesture(42), id(2)).unwrap();
    assert!(dst.inbound(src.outbound(5).unwrap(), 5));
    let current = dst.binding().unwrap();
    assert!(dst.approve(current, gesture(3)).is_some());
    assert!(dst.begin_native());
    assert!(!dst.apply_position(|_| panic!("previous offer replay")));
    assert!(!dst.native_ready());
    assert!(!src.inbound(old_ready, 6));
    assert!(!src.inbound(
        Signal {
            binding: current,
            ..old_ready
        },
        6
    ));
    assert!(!src.source_ready());
}

#[test]
fn drag_copy_early_release_cancels_and_cannot_replay_after_late_ready() {
    let (mut src, mut dst) = (both(Origin::Client), both(Origin::Host));
    let sent = src.offer(gesture(8), id(1)).unwrap();
    assert!(dst.inbound(src.outbound(0).unwrap(), 0));
    let binding = dst.binding().unwrap();
    assert!(dst.approve(binding, gesture(12)).is_some());
    assert!(dst.begin_native());
    assert!(src.position(Position { x: 7, y: 8 }));
    assert!(dst.inbound(src.outbound(1).unwrap(), 1));
    assert!(dst.apply_position(|_| true));
    assert!(dst.native_ready());
    assert!(!src.release(Some(Position { x: 7, y: 8 })));
    assert!(src.cancelled());
    assert!(!src.inbound(dst.outbound(2).unwrap(), 2));
    assert!(dst.inbound(src.outbound(3).unwrap(), 3));
    assert!(dst.cancelled());
    assert!(!dst.inbound(
        Signal {
            binding,
            event: Event::Release
        },
        3
    ));
    assert!(!dst.request_drop());
    assert_eq!(src.take_outcome(sent), None);
}

#[test]
fn drag_copy_ignores_ready_crossing_new_motion_and_retires_a_rejected_target() {
    let (mut src, mut dst) = (both(Origin::Client), both(Origin::Host));
    src.offer(gesture(4), id(1)).unwrap();
    assert!(dst.inbound(src.outbound(0).unwrap(), 0));
    dst.approve(dst.binding().unwrap(), gesture(2)).unwrap();
    assert!(dst.begin_native());
    assert!(src.position(Position { x: 3, y: 4 }));
    assert!(dst.inbound(src.outbound(1).unwrap(), 1));
    assert!(dst.apply_position(|_| true));
    assert!(dst.native_ready());
    let previous = dst.outbound(2).unwrap();
    assert_eq!(previous.event, Event::Ready(Some(1)));
    assert!(src.position(Position { x: 7, y: 8 }));
    let moved = src.outbound(2).unwrap();
    assert!(src.inbound(previous, 2));
    assert!(!src.source_ready());
    assert!(dst.inbound(moved, 2));
    assert!(!dst.native_ready());
    assert!(!dst.apply_position(|_| false));
    assert!(dst.cancelled());
    assert!(src.inbound(dst.outbound(3).unwrap(), 3));
    assert!(src.cancelled());
    assert!(!src.release(Some(Position { x: 7, y: 8 })));
}

#[test]
fn final_drop_must_still_be_at_the_acknowledged_point() {
    let point = Position { x: 3, y: 4 };
    for (origin, drop_at) in [
        (Origin::Client, None),
        (Origin::Client, Some(Position { x: 3, y: 5 })),
        (Origin::Host, Some(point)),
    ] {
        let mut src = both(origin);
        let mut dst = both(if origin == Origin::Client {
            Origin::Host
        } else {
            Origin::Client
        });
        src.offer(gesture(4), id(1)).unwrap();
        assert!(dst.inbound(src.outbound(0).unwrap(), 0));
        dst.approve(dst.binding().unwrap(), gesture(2)).unwrap();
        assert!(dst.begin_native());
        if origin == Origin::Client {
            assert!(src.position(point));
            assert!(dst.inbound(src.outbound(1).unwrap(), 1));
            assert!(dst.apply_position(|p| p == point));
        }
        assert!(dst.native_ready());
        assert!(src.inbound(dst.outbound(2).unwrap(), 2));
        assert!(src.source_ready());
        assert!(!src.release(drop_at));
        assert!(!src.release((origin == Origin::Client).then_some(point)));
        assert!(dst.inbound(src.outbound(3).unwrap(), 3));
        assert!(dst.cancelled());
        assert!(!dst.request_drop());
    }
}

#[test]
fn drag_copy_never_skips_an_unsent_or_unapplied_position_on_release() {
    for queued_at_source in [false, true] {
        let (mut src, mut dst) = (both(Origin::Client), both(Origin::Host));
        src.offer(gesture(4), id(1)).unwrap();
        assert!(dst.inbound(src.outbound(0).unwrap(), 0));
        dst.approve(dst.binding().unwrap(), gesture(2)).unwrap();
        assert!(dst.begin_native());
        assert!(src.position(Position { x: 3, y: 4 }));
        assert!(dst.inbound(src.outbound(1).unwrap(), 1));
        assert!(dst.apply_position(|_| true));
        assert!(dst.native_ready());
        assert!(src.inbound(dst.outbound(2).unwrap(), 2));
        let position = Position { x: 7, y: 8 };
        assert!(src.position(position));
        if queued_at_source {
            assert!(!src.release(Some(position)));
            assert_eq!(src.outbound(3).unwrap().event, Event::Cancel);
        } else {
            assert!(dst.inbound(src.outbound(3).unwrap(), 3));
            assert!(!src.source_ready());
            assert!(!dst.native_ready());
            assert!(!dst.request_drop());
            assert!(dst.apply_position(|latest| latest == position));
            assert!(dst.native_ready());
            assert!(src.inbound(dst.outbound(4).unwrap(), 4));
            assert!(src.source_ready());
            assert!(src.release(Some(position)));
            assert!(dst.inbound(src.outbound(5).unwrap(), 5));
            assert!(dst.request_drop());
        }
    }
}
