use super::*;
use union_core::lease::{HeldInput, MouseButton};

const OWNED: LocalFocus = LocalFocus {
    inside_video: true,
    owned_episode: Some(LocalFocusEpisode(1)),
    native_drag: false,
};
const NEXT: LocalFocus = LocalFocus {
    owned_episode: Some(LocalFocusEpisode(2)),
    ..OWNED
};
const NONE: Modifiers = Modifiers::NONE;
const MOVE: Event = Event::Pointer { x: -10, y: 7 };
const SHIFT_DOWN: Event = Event::Key {
    code: 0x38,
    pressed: true,
};

fn grant(now: Instant) -> Watchdog {
    Watchdog {
        lease: 7,
        confirmed: now,
        outstanding: None,
    }
}

fn active(now: Instant) -> Route {
    let mut route = Route::default();
    assert!(route.enter(OWNED, None));
    route.grant = Some(grant(now));
    route
}

#[test]
fn coalesces_only_adjacent_motion_and_preserves_both_click_positions() {
    let now = Instant::now();
    let mut route = active(now);
    let button = MouseButton::Right;
    for event in [
        MOVE,
        Event::Pointer { x: -1, y: 2 },
        Event::Button {
            button,
            pressed: true,
            x: 3,
            y: 4,
        },
        Event::Button {
            button,
            pressed: false,
            x: 5,
            y: 6,
        },
        MOVE,
        Event::Pointer { x: -7, y: 8 },
    ] {
        assert!(route.submit(OWNED, NONE, event, None, now));
    }
    let input = HeldInput::Button(button);
    assert!(route.queue.pending.iter().copied().eq([
        InputEvent::Pointer { x: 3, y: 4 },
        InputEvent::Down(input),
        InputEvent::Pointer { x: 5, y: 6 },
        InputEvent::Up(input),
        InputEvent::Pointer { x: -7, y: 8 },
    ]));
}

#[test]
fn pre_ack_and_unmatched_edges_never_become_held_or_replayed() {
    let now = Instant::now();
    let mut route = Route::default();
    let key = |pressed| Event::Key { code: 0, pressed };
    let repeat = Event::Repeat { code: 0 };
    assert!(route.enter(OWNED, None));
    assert!(!route.submit(OWNED, NONE, key(true), None, now));
    route.grant = Some(grant(now));
    assert!(!route.submit(OWNED, NONE, repeat, None, now));
    assert!(!route.submit(OWNED, NONE, key(false), None, now));
    assert!(!route.submit(
        OWNED,
        NONE,
        Event::Button {
            button: MouseButton::Left,
            pressed: false,
            x: 1,
            y: 2,
        },
        None,
        now,
    ));
    assert!(route.queue.pending.is_empty());
    assert!(route.submit(OWNED, NONE, key(true), None, now));
    assert!(route.submit(OWNED, NONE, repeat, None, now));
    assert!(route.submit(OWNED, NONE, key(false), None, now));
    assert!(!route.submit(OWNED, NONE, repeat, None, now));
    assert!(route.ready(now));
    let mut events = route.queue.pending.iter();
    assert!(matches!(events.next(), Some(InputEvent::Down(_))));
    assert!(matches!(events.next(), Some(InputEvent::Down(_))));
    assert!(matches!(events.next(), Some(InputEvent::Up(_))));
    assert!(events.next().is_none());
}

#[test]
fn clipboard_paste_stamps_only_admitted_physical_down_and_repeat() {
    let now = Instant::now();
    let mut route = active(now);
    let ctrl = Modifiers::RIGHT_CONTROL;
    let key = |code, pressed| Event::Key { code, pressed };
    let repeat = Event::Repeat { code: 0x09 };
    let first = PasteStamp {
        source: 5,
        target: 9,
        id: 11,
    };
    let next = PasteStamp { id: 12, ..first };
    assert!(route.submit(OWNED, ctrl, key(0x3e, true), None, now));
    // A newly received ACK cannot turn a repeat of a blocked V into a down.
    assert!(!route.submit(OWNED, ctrl, repeat, Some(first), now));
    assert!(route.submit(OWNED, ctrl, key(0x09, true), Some(first), now));
    assert!(!route.submit(OWNED, ctrl, key(0x09, true), Some(next), now));
    assert!(route.submit(OWNED, ctrl, repeat, Some(next), now));
    assert!(route.submit(OWNED, NONE, key(0x3e, false), None, now));
    assert!(route.submit(OWNED, NONE, key(0x09, false), None, now));
    assert!(!route.submit(OWNED, NONE, key(0x09, false), None, now));
    let physical = |scan, extended| HeldInput::Key(union_core::lease::Key { scan, extended });
    assert!(route.queue.pending.iter().copied().eq([
        InputEvent::Down(physical(0x1d, true)),
        InputEvent::Paste(first),
        InputEvent::Paste(next),
        InputEvent::Up(physical(0x1d, true)),
        InputEvent::Up(physical(0x2f, false)),
    ]));
    assert!(!route.queue.neutral_hover());
    route.queue.pending.clear();
    assert!(route.queue.neutral_hover());
}

#[test]
fn clipboard_stamp_cannot_bypass_a_focus_cut() {
    let now = Instant::now();
    let mut route = active(now);
    let ctrl = Modifiers::LEFT_CONTROL;
    let press = |code| Event::Key {
        code,
        pressed: true,
    };
    let stamp = PasteStamp {
        source: 2,
        target: 3,
        id: 1,
    };
    assert!(route.submit(OWNED, ctrl, press(0x3b), None, now));
    assert!(route.submit(OWNED, ctrl, press(0x09), Some(stamp), now));
    route.suspend_picture();
    assert!(route.queue.pending.is_empty());
    assert_eq!(route.quiet, None);
    assert!(!route.submit(OWNED, ctrl, press(0x09), Some(stamp), now));
}

#[test]
fn modifier_disagreement_invalidates_queued_input() {
    let now = Instant::now();
    let mut route = active(now);
    assert!(route.submit(OWNED, Modifiers::LEFT_SHIFT, SHIFT_DOWN, None, now));
    assert!(route.submit(OWNED, Modifiers::LEFT_SHIFT, MOVE, None, now));
    assert!(!route.submit(OWNED, Modifiers::RIGHT_SHIFT, MOVE, None, now));
    assert!(route.queue.pending.is_empty());
    assert!(!route.ready(now));
    assert!(route.enter(NEXT, None));
    route.grant = Some(grant(now));
    assert!(!route.submit(NEXT, Modifiers::LEFT_SHIFT, MOVE, None, now));
    assert!(!route.ready(now));
}

#[test]
fn immediate_loss_is_sticky_and_old_episode_cannot_route_on_reentry() {
    let now = Instant::now();
    for loss in [
        LocalFocus {
            inside_video: false,
            ..OWNED
        },
        LocalFocus {
            owned_episode: None,
            ..OWNED
        },
        LocalFocus {
            native_drag: true,
            ..OWNED
        },
        NEXT,
    ] {
        let mut route = active(now);
        assert!(route.submit(OWNED, NONE, MOVE, None, now));
        route.observe(loss);
        route.observe(OWNED);
        assert!(!route.ready(now));
        assert!(route.queue.pending.is_empty());
        assert!(!route.enter(OWNED, None));
        assert!(route.enter(NEXT, None));
        assert!(!route.submit(NEXT, NONE, MOVE, None, now));
        route.grant = Some(grant(now));
        assert!(!route.submit(OWNED, NONE, MOVE, None, now));
        assert!(!route.ready(now));
    }
}

#[tokio::test(start_paused = true)]
async fn idle_pause_drops_authority_and_never_rearms_held_or_pending_input() {
    let now = Instant::now();
    for (modifiers, event) in [
        (
            NONE,
            Event::Button {
                button: MouseButton::Left,
                pressed: true,
                x: 53,
                y: 2,
            },
        ),
        (Modifiers::LEFT_SHIFT, SHIFT_DOWN),
        (NONE, Event::Text('e')),
    ] {
        let mut route = active(now);
        assert!(route.submit(OWNED, modifiers, event, None, now));
        if !matches!(event, Event::Text(_)) {
            route.queue.pending.clear(); // sent, but still held
        }
        route.suspend_picture();
        assert!(route.quiet.is_none());
        assert!(route.queue.neutral_hover());
        assert!(route.queue.pending.is_empty());
        assert!(!route.ready(now));
    }
    let mut route = active(now);
    route.suspend_picture();
    assert_eq!(route.quiet, OWNED.owned_episode);
    assert!(!route.ready(now));
    route.retire_generation(false);
    assert!(route.quiet.is_none());
    let mut route = active(now);
    tokio::time::advance(FLOOR).await;
    route.suspend_picture();
    assert!(
        route.quiet.is_none(),
        "lease watchdog expiry is not idle hover"
    );
}

#[tokio::test(start_paused = true)]
async fn paired_turnover_keeps_only_live_neutral_intent_and_never_a_release_target() {
    let now = Instant::now();
    for reset_first in [false, true] {
        let mut route = active(now);
        assert!(route.submit(OWNED, NONE, MOVE, None, now));
        if reset_first {
            route.suspend_picture();
        }
        route.ordered = Some((LocalFocusEpisode(1), 7));
        route.retire_generation(true);
        route.suspend_picture();
        assert_eq!(route.quiet, OWNED.owned_episode);
        assert_eq!(route.ordered, None);
        assert_eq!(route.episode(), None);
        assert!(!route.ready(now));
        assert!(route.queue.pending.is_empty());
        assert!(route.enter(NEXT, Some(Renewal::Restart)));
        assert!(!route.submit(NEXT, NONE, MOVE, None, now));
        assert!(route.queue.pending.is_empty());
    }

    let mut pending = Route::default();
    assert!(pending.enter(OWNED, None));
    pending.retire_generation(true);
    assert_eq!(pending.quiet, None);

    for click in [&[true][..], &[true, false][..]] {
        let mut route = active(now);
        for &pressed in click {
            assert!(route.submit(
                OWNED,
                NONE,
                Event::Button {
                    button: MouseButton::Left,
                    pressed,
                    x: 1,
                    y: 2,
                },
                None,
                now,
            ));
        }
        route.retire_generation(true);
        assert_eq!(route.quiet, None, "even a complete pending click vetoes");
        assert!(route.queue.pending.is_empty());
    }
    let mut held = active(now);
    assert!(held.submit(OWNED, Modifiers::LEFT_SHIFT, SHIFT_DOWN, None, now));
    held.queue.pending.clear();
    held.retire_generation(true);
    assert_eq!(held.quiet, None);
    let mut expired = active(now);
    tokio::time::advance(FLOOR).await;
    expired.retire_generation(true);
    assert_eq!(expired.quiet, None);
}

#[tokio::test(start_paused = true)]
async fn drag_requires_a_matching_owned_press_and_never_resumes_as_motion() {
    let now = Instant::now();
    let button = MouseButton::Right;
    for held in [None, Some(MouseButton::Left), Some(button)] {
        let mut route = active(now);
        if let Some(button) = held {
            assert!(route.submit(
                OWNED,
                NONE,
                Event::Button {
                    button,
                    pressed: true,
                    x: 3,
                    y: 4
                },
                None,
                now
            ));
            route.queue.pending.clear();
        }
        assert_eq!(
            route.submit(OWNED, NONE, Event::Drag { button, x: 5, y: 6 }, None, now),
            held == Some(button)
        );
        if held == Some(button) {
            assert!(matches!(
                route.queue.pending.back(),
                Some(InputEvent::Pointer { x: 5, y: 6 })
            ));
        } else {
            assert!(!route.ready(now));
            assert!(route.queue.pending.is_empty());
        }
        route.suspend_picture();
        assert!(route.quiet.is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn only_neutral_motion_can_be_discarded_during_a_picture_gap() {
    let now = Instant::now();
    let mut route = active(now);
    let wheel = Event::Wheel {
        x: 8,
        y: 7,
        dx: 0,
        dy: 120,
    };
    for event in [MOVE, wheel, MOVE] {
        assert!(route.submit(OWNED, NONE, event, None, now));
    }
    route.suspend_picture();
    assert_eq!(route.quiet, OWNED.owned_episode);
    assert!(!route.ready(now));
    assert!(route.enter(NEXT, Some(Renewal::Picture)));
    assert!(!route.ready(now));
    assert!(route.queue.pending.is_empty());
    route.suspend_picture();
    assert_eq!(route.quiet, NEXT.owned_episode);

    let mut route = active(now);
    for pressed in [true, false] {
        assert!(route.submit(OWNED, NONE, Event::Key { code: 0, pressed }, None, now));
    }
    assert!(route.submit(OWNED, NONE, wheel, None, now));
    route.suspend_picture();
    assert!(route.quiet.is_none(), "a completed key pair is not motion");

    let mut route = Route::default();
    assert!(route.enter(OWNED, None));
    route.suspend_picture();
    assert!(route.quiet.is_none(), "no initial grant to resume");
    let mut route = active(now);
    route.suspend_picture();
    assert!(route.enter(NEXT, Some(Renewal::Picture)));
    tokio::time::advance(FLOOR).await;
    route.suspend_picture();
    assert!(route.quiet.is_none(), "an expired acquire is not a gap");
}

#[tokio::test(start_paused = true)]
async fn consecutive_entry_does_not_inherit_a_neutral_hover_without_native_renewal() {
    let mut route = active(Instant::now());
    route.suspend_picture();
    assert!(route.enter(NEXT, None));
    route.suspend_picture();
    assert!(route.quiet.is_none());

    let mut route = active(Instant::now());
    assert!(!route.enter(NEXT, Some(Renewal::Picture)));
    assert!(!route.ready(Instant::now()));
    assert!(route.quiet.is_none());
}

#[test]
fn pause_veto_precedes_permission() {
    let now = Instant::now();
    let mut route = Route::default();
    assert!(route.enter(OWNED, None));
    assert!(!route.submit(
        OWNED,
        Modifiers::LEFT_OPTION | Modifiers::RIGHT_CONTROL,
        Event::Key {
            code: 0x35,
            pressed: true,
        },
        None,
        now,
    ));
    assert!(route.episode().is_none());
}

#[test]
fn overflow_cannot_leave_a_partial_click_or_an_open_route() {
    let now = Instant::now();
    let mut route = active(now);
    for n in 0..events::CAPACITY - 1 {
        let event = Event::Key {
            code: 0,
            pressed: n % 2 == 0,
        };
        assert!(route.submit(OWNED, NONE, event, None, now));
    }
    assert!(!route.submit(
        OWNED,
        NONE,
        Event::Button {
            button: MouseButton::Left,
            pressed: true,
            x: 9,
            y: 11,
        },
        None,
        now,
    ));
    assert!(!route.ready(now));
    assert!(route.queue.pending.is_empty());
    assert!(!route.enter(OWNED, None));
}

#[test]
fn renewal_belongs_to_one_outstanding_send_and_cannot_revive_expiry() {
    let start = Instant::now();
    let mut watch = grant(start);
    let sent = start + RENEW_INTERVAL;
    watch.outstanding = Some(sent);
    watch.renewed(6, sent);
    assert_eq!(watch.wake(), start + FLOOR);
    watch.renewed(7, sent + Duration::from_millis(50));
    assert_eq!(watch.cutoff(), sent + FLOOR);
    assert_eq!(watch.wake(), sent + RENEW_INTERVAL);
    watch.renewed(7, sent + Duration::from_millis(70));
    assert_eq!(watch.cutoff(), sent + FLOOR);
    watch.outstanding = Some(watch.wake());
    watch.renewed(7, sent + FLOOR);
    assert_eq!(watch.cutoff(), sent + FLOOR);
}
