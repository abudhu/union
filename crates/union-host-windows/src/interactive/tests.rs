use super::*;
use union_core::lease::MouseButton;

const LAYOUT: Layout = Layout {
    monitor: PixelBounds {
        left: -1024,
        top: 100,
        right: 0,
        bottom: 1124,
    },
    desktop: PixelBounds {
        left: -1024,
        top: -924,
        right: 1024,
        bottom: 1124,
    },
};
const CTRL: HeldInput = HeldInput::Key(Key {
    scan: 0x1d,
    extended: true,
});
const KEY: HeldInput = HeldInput::Key(Key {
    scan: 0x1e,
    extended: false,
});
const BUTTON: HeldInput = HeldInput::Button(MouseButton::X2);
const POINT: InputEvent = InputEvent::Pointer { x: 512, y: 1023 };
const AT: NormalizedPointer = NormalizedPointer { x: 16384, y: 65535 };

fn up(input: HeldInput) -> Record {
    Record::Physical {
        input,
        down: false,
        repeat: false,
        at: None,
    }
}

#[test]
fn stale_paste_never_becomes_a_repeat_or_literal_v_before_physical_release() {
    let paste = |id| {
        InputEvent::Paste(union_core::wire::PasteStamp {
            source: 3,
            target: 2,
            id,
        })
    };
    for accepted in [false, true] {
        let mut press = PastePress::default();
        assert_eq!(press.admit(paste(1), || accepted), accepted);
        assert!(press.admit(InputEvent::Up(CTRL), || true));
        assert!(!press.admit(InputEvent::Down(V), || true));
        assert!(!press.admit(paste(2), || true));
        assert!(!press.admit(paste(1), || true));
        assert!(press.admit(InputEvent::Up(V), || true));
        assert!(press.admit(paste(2), || true));
        assert!(press.admit(paste(2), || true));
    }
}

#[test]
fn stamped_paste_requires_held_control_and_owes_one_physical_v_up() {
    let mut ledger = Ledger::default();
    let paste = InputEvent::Paste(union_core::wire::PasteStamp {
        source: 1,
        target: 1,
        id: 1,
    });
    let v = HeldInput::Key(Key {
        scan: 0x2f,
        extended: false,
    });
    assert!(ledger.apply(paste, LAYOUT, |_| panic!("no Control down")));
    assert!(ledger.apply(InputEvent::Up(v), LAYOUT, |_| panic!("unmatched up")));
    assert!(ledger.apply(InputEvent::Down(CTRL), LAYOUT, |_| true));
    let mut records = Vec::new();
    for _ in 0..2 {
        assert!(ledger.apply(paste, LAYOUT, |r| {
            records.push(r);
            true
        }));
    }
    assert!(ledger.release(|r| {
        records.push(r);
        true
    }));
    assert_eq!(
        records,
        [
            Record::Physical {
                input: v,
                down: true,
                repeat: false,
                at: None
            },
            Record::Physical {
                input: v,
                down: true,
                repeat: true,
                at: None
            },
            up(v),
            up(CTRL),
        ]
    );
}

#[test]
fn control_escape_requests_start_once_and_never_leaks_a_bare_escape() {
    let mut ledger = Ledger::default();
    let mut records = Vec::new();
    for event in [
        InputEvent::Down(CTRL),
        InputEvent::Down(ESCAPE),
        InputEvent::Down(ESCAPE),
        InputEvent::Up(CTRL),
        // Still the same physical press. A literal Escape would close Start.
        InputEvent::Down(ESCAPE),
        InputEvent::Up(ESCAPE),
        InputEvent::Down(ESCAPE),
        InputEvent::Up(ESCAPE),
    ] {
        assert!(ledger.apply(event, LAYOUT, |record| {
            records.push(record);
            true
        }));
    }
    let down = |input| Record::Physical {
        input,
        down: true,
        repeat: false,
        at: None,
    };
    assert_eq!(
        records,
        [
            down(CTRL),
            Record::Start,
            up(CTRL),
            down(ESCAPE),
            up(ESCAPE)
        ]
    );
    assert_eq!(ledger.starts, 1);
    assert_eq!(ledger.counts(), (4, 0, 0), "Start is not an INPUT record");
}

#[test]
fn only_a_fresh_escape_with_control_alone_requests_start() {
    let shift = HeldInput::Key(Key {
        scan: 0x2a,
        extended: false,
    });
    for held in [
        vec![],
        vec![CTRL, shift],
        vec![CTRL, KEY],
        vec![CTRL, BUTTON],
        vec![ESCAPE, CTRL],
    ] {
        let mut ledger = Ledger {
            held,
            ..Ledger::default()
        };
        assert!(ledger.apply(InputEvent::Down(ESCAPE), LAYOUT, |record| {
            matches!(record, Record::Physical { input: ESCAPE, .. })
        }));
        assert_eq!(ledger.starts, 0);
    }
}

#[test]
fn refused_or_released_start_owes_nothing_and_does_not_swallow_the_next_escape() {
    for outcome in [Delivery::Suspended, Delivery::Failed, Delivery::Accepted] {
        let mut ledger = Ledger::default();
        assert!(ledger.apply(InputEvent::Down(CTRL), LAYOUT, |_| true));
        assert_eq!(
            ledger.apply_guarded(InputEvent::Down(ESCAPE), LAYOUT, |_| outcome),
            outcome
        );
        assert_eq!(ledger.starts, u64::from(outcome == Delivery::Accepted));
        assert!(ledger.release(|record| record == up(CTRL)));
        assert_eq!(ledger.counts(), (1, 1, 0));
        assert!(ledger.apply(InputEvent::Down(ESCAPE), LAYOUT, |record| {
            matches!(record, Record::Physical { input: ESCAPE, .. })
        }));
        assert_eq!(ledger.counts(), (2, 1, 1), "a real press, not swallowed");
    }
}

#[test]
fn release_lost_to_an_elevated_window_is_repeated_once_when_input_works_again() {
    for by_lease in [false, true] {
        let mut ledger = Ledger::default();
        for input in [KEY, CTRL] {
            assert!(ledger.apply(InputEvent::Down(input), LAYOUT, |_| true));
        }
        // Windows accepts these ups and drops them.
        if by_lease {
            assert!(ledger.release(|_| true));
        } else {
            for input in [KEY, CTRL] {
                assert!(ledger.apply(InputEvent::Up(input), LAYOUT, |_| true));
            }
        }
        assert_eq!(ledger.releases(), (0, 2));
        let counts = ledger.counts();
        // Key state is not evidence while the elevated window has focus.
        ledger.confirm(|| false, |_| panic!("unreadable"), |_| panic!("dropped"));
        assert_eq!(ledger.releases(), (0, 2));
        let mut sent = Vec::new();
        ledger.confirm(
            || true,
            |input| input == CTRL,
            |record| {
                sent.push(record);
                true
            },
        );
        assert_eq!(sent, [up(CTRL)], "never repeat a release Windows applied");
        assert_eq!(ledger.releases(), (1, 0));
        assert_eq!(ledger.counts(), counts);
        // A local press of the same key afterwards is not ours to release.
        ledger.confirm(|| true, |_| true, |_| panic!("already settled"));
    }
}

// The host refuses a fresh press of a key that already reads as down, except
// for a repeat. Our own lost release must not look like someone else's hold.
#[test]
fn a_press_over_our_own_lost_release_is_not_treated_as_a_local_hold() {
    let press = |ledger: &mut Ledger, expected| {
        assert!(ledger.apply(InputEvent::Down(CTRL), LAYOUT, |record| {
            matches!(record, Record::Physical { down: true, repeat, .. } if repeat == expected)
        }));
    };
    let mut ledger = Ledger::default();
    press(&mut ledger, false);
    assert!(ledger.apply(InputEvent::Up(CTRL), LAYOUT, |_| true));
    press(&mut ledger, true);
    assert_eq!(ledger.counts(), (3, 0, 1));
    // Once settled, a down belongs to someone else again.
    assert!(ledger.apply(InputEvent::Up(CTRL), LAYOUT, |_| true));
    ledger.confirm(|| true, |_| false, |_| panic!("observed up"));
    press(&mut ledger, false);
}

#[test]
fn unconfirmed_release_survives_lost_focus_or_refusal_but_not_a_new_press() {
    let mut ledger = Ledger::default();
    for event in [InputEvent::Down(CTRL), InputEvent::Up(CTRL)] {
        assert!(ledger.apply(event, LAYOUT, |_| true));
    }
    let reachable = std::cell::Cell::new(true);
    ledger.confirm(
        || reachable.replace(false),
        |_| false,
        |_| panic!("observed up"),
    );
    assert_eq!(ledger.releases(), (0, 1), "focus moved during the check");
    ledger.confirm(|| true, |_| true, |_| false);
    assert_eq!(ledger.releases(), (0, 1), "refused");
    assert!(ledger.apply(InputEvent::Down(CTRL), LAYOUT, |_| true));
    assert_eq!(ledger.releases(), (0, 0));
    ledger.confirm(|| true, |_| true, |_| panic!("the new press is held"));
    assert_eq!(ledger.counts().2, 1);
}

#[test]
fn desktop_switch_allows_only_clean_custody_and_requires_new_layout_proof() {
    let mut ledger = Ledger::default();
    assert!(ledger.apply(POINT, LAYOUT, |_| true));
    let mut access = Access::Ready;
    let refused = access.check(Some(false), false, || true);
    assert_eq!(refused, Delivery::Suspended);
    assert!(access.settle(refused, &mut ledger));
    assert_eq!(access, Access::Paused);
    assert!(ledger.pointer.is_none());
    assert_eq!(access.check(Some(true), false, || true), Delivery::Accepted);
    assert_eq!(access, Access::Ready);
    for (io, matches) in [(None, true), (Some(false), false), (Some(true), false)] {
        let mut access = Access::Paused;
        let failure = access.check(io, false, || matches);
        assert_eq!(failure, Delivery::Failed);
        assert!(!access.settle(failure, &mut ledger));
        assert_eq!(access.check(Some(true), false, || true), Delivery::Failed);
    }
}

#[test]
fn a_press_that_opens_a_prompt_is_let_go_only_back_on_the_ordinary_desktop() {
    for input in [CTRL, BUTTON] {
        let mut ledger = Ledger::default();
        ledger.held.push(input);
        let mut access = Access::Ready;
        let refused = access.check(Some(false), false, || true);
        assert!(access.settle(refused, &mut ledger));
        assert_eq!(access, Access::Paused);
        assert!(ledger.release(|_| panic!("no up on another desktop")));
        assert_eq!(ledger.counts(), (0, 0, 0));
        ledger.confirm(|| false, |_| panic!("unreadable"), |_| panic!("paused"));
        assert_eq!(ledger.releases(), (0, 1));
        let mut sent = Vec::new();
        ledger.confirm(
            || true,
            |_| true,
            |record| {
                sent.push(record);
                true
            },
        );
        assert_eq!(sent, [up(input)]);
        assert_eq!(ledger.releases(), (1, 0));
    }
    // Half a Unicode unit cannot be observed later.
    let mut ledger = Ledger {
        packet: Some(65),
        ..Ledger::default()
    };
    let mut access = Access::Ready;
    let refused = access.check(Some(false), false, || true);
    assert!(!access.settle(refused, &mut ledger));
    assert_eq!(access, Access::Lost);
    assert!(!ledger.release(|_| access.check(Some(true), true, || true) == Delivery::Accepted));
    assert_eq!(ledger.counts(), (0, 0, 1));
    // One observed switch vetoes the rest of a cleanup, even after a return.
    let mut access = Access::Ready;
    for input in [false, true] {
        assert_eq!(
            access.check(Some(input), true, || true),
            Delivery::Suspended
        );
    }
    let mut access = Access::Stopped;
    assert_eq!(access.check(Some(false), true, || true), Delivery::Failed);
    assert_eq!(access, Access::Lost);
}

#[test]
fn a_prompt_accepts_only_an_answer_and_cleanup_never_completes_one() {
    let key = |scan, extended| HeldInput::Key(Key { scan, extended });
    let left = HeldInput::Button(MouseButton::Left);
    for event in [
        POINT,
        InputEvent::Down(left),
        InputEvent::Up(left),
        InputEvent::Down(key(0x1c, false)),
        InputEvent::Up(ESCAPE),
        InputEvent::Down(key(0x0f, false)),
    ] {
        assert!(answers_prompt(event), "{event:?}");
    }
    for event in [
        InputEvent::Down(KEY),
        InputEvent::Up(CTRL),
        InputEvent::Down(BUTTON),
        InputEvent::Down(HeldInput::Button(MouseButton::Right)),
        InputEvent::Down(key(0x39, false)),
        InputEvent::Text('y'),
        InputEvent::Wheel { dx: 0, dy: 120 },
        InputEvent::Paste(union_core::wire::PasteStamp {
            source: 0,
            target: 1,
            id: 1,
        }),
    ] {
        assert!(!answers_prompt(event), "{event:?}");
    }
    let mut ledger = Ledger::default();
    let mut sent = Vec::new();
    for event in [POINT, InputEvent::Down(left)] {
        assert!(ledger.apply(event, LAYOUT, |record| {
            sent.push(prompt_input(record, LAYOUT).unwrap());
            true
        }));
    }
    assert!(ledger.release(|record| {
        sent.push(prompt_input(record, LAYOUT).unwrap());
        true
    }));
    let corner = LAYOUT.point(0, 0).unwrap();
    assert_ne!(corner, AT);
    assert_eq!(
        sent,
        [
            Input::Move(AT),
            Input::Left { at: AT, down: true },
            Input::Left {
                at: corner,
                down: false
            },
        ]
    );
}

#[test]
fn capture_switch_between_cleanup_edges_keeps_the_remaining_debt() {
    let live = crate::report::live_boundary::Admission::new();
    assert!(live.activate());
    let epoch = live.desktop_epoch();
    let mut ledger = Ledger::default();
    ledger.held.extend([CTRL, KEY, BUTTON]);
    let mut access = Access::Ready;
    let mut sent = Vec::new();
    assert!(!ledger.release(|record| {
        if !access.cleanup_current(live.desktop_blocked(Some(epoch))) {
            return false;
        }
        sent.push(record);
        live.pause_desktop();
        assert!(live.reopen_desktop(live.desktop_epoch()));
        true
    }));
    assert_eq!(sent, [up(BUTTON)]);
    assert_eq!(ledger.held, [CTRL, KEY]);
    assert_eq!(access, Access::Paused);
    assert!(!access.cleanup_current(false));
    assert!(access.settle(Delivery::Suspended, &mut ledger));
    assert_eq!(ledger.counts().2, 0);
    assert_eq!(ledger.releases(), (0, 3));
}

#[test]
fn desktop_return_compares_recent_settled_moves_only_and_counts_real_edges() {
    use std::time::Duration;
    use tokio::time::Instant;
    let mut probe = ReturnProbe::default();
    for epoch in [0, 1, 2, 4, 6] {
        probe.begin(epoch);
        probe.inserted(Record::Move(AT));
        if epoch == 1 {
            probe.sample(LAYOUT.desktop, Instant::now(), || {
                panic!("not a returned ordinary desktop")
            });
            assert_eq!(probe.effects.moves, 0);
            continue;
        }
        assert_eq!(probe.effects.moves, 1, "new desktop resets the evidence");
        let sent = probe.target.unwrap().1;
        probe.sample(LAYOUT.desktop, sent, || panic!("too early"));
        let settled = sent + Duration::from_millis(100);
        probe.sample(LAYOUT.desktop, settled, || Some((-511, 1122)));
        probe.sample(LAYOUT.desktop, settled, || panic!("one sample per target"));
        for position in [Some((0, 1123)), None] {
            probe.inserted(Record::Move(AT));
            let now = probe.target.unwrap().1 + Duration::from_millis(16);
            probe.sample(LAYOUT.desktop, now, || position);
        }
        probe.inserted(Record::Move(AT));
        let expired = probe.target.unwrap().1 + Duration::from_millis(250);
        probe.sample(LAYOUT.desktop, expired, || panic!("expired target"));
        for input in [KEY, BUTTON] {
            probe.inserted(Record::Physical {
                input,
                down: true,
                repeat: false,
                at: None,
            });
            probe.inserted(up(input));
        }
        probe.inserted(Record::Unicode {
            unit: 65,
            down: true,
        });
        probe.inserted(Record::Unicode {
            unit: 65,
            down: false,
        });
        let e = probe.effects;
        assert_eq!((e.moves, e.button_downs, e.keyboard_downs), (4, 1, 2));
        assert_eq!(
            (e.cursor_near, e.cursor_elsewhere, e.cursor_unavailable),
            (1, 1, 1)
        );
    }
}

#[test]
fn pointer_warning_requires_settled_misses_and_never_crosses_a_lease_or_desktop() {
    let mut probe = ReturnProbe::default();
    let sample = |probe: &mut ReturnProbe, x| {
        probe.inserted(Record::Move(AT));
        let now = probe.target.unwrap().1 + std::time::Duration::from_millis(20);
        probe.sample(LAYOUT.desktop, now, || Some((x, 1123)));
    };
    for reset in 0..3 {
        for _ in 0..2 {
            sample(&mut probe, 500);
            assert!(!probe.unconfirmed());
        }
        sample(&mut probe, 500);
        assert!(probe.unconfirmed());
        match reset {
            0 => sample(&mut probe, -512),
            1 => probe.release(),
            _ => probe.begin(2),
        }
        assert!(!probe.unconfirmed());
    }
}

#[test]
fn pointer_uses_selected_monitor_and_never_clamps_outside_it() {
    let mut ledger = Ledger::default();
    let mut records = Vec::new();
    for event in [POINT, InputEvent::Down(BUTTON)] {
        assert!(ledger.apply(event, LAYOUT, |record| {
            records.push(record);
            true
        }));
    }
    assert_eq!(
        records,
        [
            Record::Move(AT),
            Record::Physical {
                input: BUTTON,
                down: true,
                repeat: false,
                at: Some(AT),
            },
        ]
    );
    for (x, y) in [(-1, 0), (0, -1), (1024, 0), (0, 1024), (0, i32::MAX)] {
        assert!(!ledger.apply(InputEvent::Pointer { x, y }, LAYOUT, |_| panic!()));
    }
    assert!(!ledger.apply(InputEvent::Up(BUTTON), LAYOUT, |_| panic!()));
    assert!(ledger.release(|record| record == up(BUTTON)));
    assert_eq!(ledger.counts(), (2, 1, 0));
}

#[test]
fn wheel_is_signed_and_a_partial_pair_is_not_replayed() {
    let mut ledger = Ledger::default();
    let mut wheel = Vec::new();
    let event = InputEvent::Wheel { dx: -37, dy: 120 };
    assert!(ledger.apply(POINT, LAYOUT, |_| true));
    assert!(!ledger.apply(event, LAYOUT, |record| {
        wheel.push(record);
        wheel.len() == 1
    }));
    assert_eq!(
        wheel,
        [
            Record::Wheel {
                at: AT,
                horizontal: false,
                delta: 120,
            },
            Record::Wheel {
                at: AT,
                horizontal: true,
                delta: -37,
            },
        ]
    );
    assert!(ledger.release(|_| panic!()));
    assert_eq!(ledger.counts(), (2, 0, 0));
    assert!(!ledger.apply(event, LAYOUT, |_| panic!()));
    for (dx, dy) in [(0, 0), (0, 12_001), (-12_001, 120), (65_656, 0)] {
        assert!(ledger.apply(POINT, LAYOUT, |_| true));
        assert!(!ledger.apply(InputEvent::Wheel { dx, dy }, LAYOUT, |_| panic!()));
    }
}

#[test]
fn the_elevated_helper_accepts_every_record_the_host_would_insert() {
    use union_host_windows::elevated::Request;
    let mut ledger = Ledger::default();
    let mut actions = Vec::new();
    let mut insert = |record: Record| {
        actions.push(record.action().unwrap());
        true
    };
    let key = |scan, extended| HeldInput::Key(Key { scan, extended });
    for event in [
        POINT,
        InputEvent::Down(BUTTON),
        POINT,
        InputEvent::Up(BUTTON),
        POINT,
        InputEvent::Wheel {
            dx: -12_000,
            dy: 12_000,
        },
        InputEvent::Down(key(0x2a, false)),
        InputEvent::Down(key(0x53, true)),
        InputEvent::Text('😀'),
        InputEvent::Up(key(0x53, true)),
        POINT,
        InputEvent::Down(BUTTON),
    ] {
        assert!(ledger.apply(event, LAYOUT, &mut insert), "{event:?}");
    }
    // Cleanup carries no position.
    assert!(ledger.release(&mut insert));
    assert_eq!(actions.len(), 18);
    for action in actions {
        let request = Request::Insert(action);
        assert_eq!(Request::decode(request.encode()), Some(request));
    }
    assert_eq!(Record::Start.action(), None);
}

#[test]
fn utf16_partial_insertion_owes_only_the_unmatched_unit() {
    let expected = [
        Record::Unicode {
            unit: 0xd834,
            down: true,
        },
        Record::Unicode {
            unit: 0xd834,
            down: false,
        },
        Record::Unicode {
            unit: 0xdd1e,
            down: true,
        },
        Record::Unicode {
            unit: 0xdd1e,
            down: false,
        },
    ];
    for accepted in 0..=4 {
        let mut ledger = Ledger::default();
        let mut attempted = Vec::new();
        let complete = ledger.apply(InputEvent::Text('\u{1d11e}'), LAYOUT, |record| {
            attempted.push(record);
            attempted.len() <= accepted
        });
        assert_eq!(complete, accepted == 4);
        assert_eq!(attempted, &expected[..(accepted + 1).min(4)]);
        assert_eq!(ledger.counts(), (accepted as u64, 0, accepted % 2));
        assert!(ledger.release(|record| record == expected[accepted]));
        assert_eq!(ledger.counts(), (accepted as u64, (accepted % 2) as u64, 0));
    }
}

#[test]
fn repeats_keep_one_debt_and_cleanup_continues_past_refused_up() {
    let mut ledger = Ledger::default();
    let mut accepted = Vec::new();
    for event in [
        InputEvent::Down(KEY),
        InputEvent::Down(CTRL),
        InputEvent::Down(CTRL),
        InputEvent::Down(KEY),
        POINT,
        InputEvent::Down(BUTTON),
        InputEvent::Down(BUTTON),
    ] {
        assert!(ledger.apply(event, LAYOUT, |record| {
            accepted.push(record);
            true
        }));
    }
    assert_eq!(
        accepted[2],
        Record::Physical {
            input: KEY,
            down: true,
            repeat: true,
            at: None,
        }
    );
    assert_eq!(ledger.counts(), (5, 0, 3));
    let mut releases = Vec::new();
    assert!(!ledger.release(|record| {
        releases.push(record);
        record != up(KEY)
    }));
    assert_eq!(releases, [up(BUTTON), up(KEY), up(CTRL)]);
    assert_eq!(ledger.counts(), (5, 2, 1));
    assert_eq!(ledger.held, [KEY]);
}

#[test]
fn media_cut_abandons_the_suffix_and_only_drains_an_inserted_prefix() {
    for cut in 0..4 {
        let mut ledger = Ledger::default();
        let mut attempts = 0;
        let result = ledger.apply_guarded(InputEvent::Text('\u{1d11e}'), LAYOUT, |_| {
            attempts += 1;
            if attempts > cut {
                Delivery::Suspended
            } else {
                Delivery::Accepted
            }
        });
        assert_eq!(result, Delivery::Suspended);
        assert_eq!(attempts, cut + 1);
        assert_eq!(ledger.counts(), (cut, 0, (cut % 2) as usize));
        assert!(ledger.release(|r| matches!(r, Record::Unicode { down: false, .. })));
        assert_eq!(ledger.counts(), (cut, cut % 2, 0));
        assert_eq!(
            ledger.apply_guarded(POINT, LAYOUT, |_| Delivery::Accepted),
            Delivery::Accepted
        );
        assert_eq!(
            ledger.apply_guarded(POINT, LAYOUT, |_| Delivery::Failed),
            Delivery::Failed
        );
    }
}

#[test]
fn only_confirmed_physical_edges_change_custody() {
    let mut ledger = Ledger::default();
    for (scan, extended) in [(0, false), (0x9d, false), (0xe01d, false), (0x5b, true)] {
        let input = HeldInput::Key(Key { scan, extended });
        assert!(!ledger.apply(InputEvent::Down(input), LAYOUT, |_| panic!()));
    }
    assert!(!ledger.apply(InputEvent::Down(KEY), LAYOUT, |_| false));
    assert!(ledger.apply(InputEvent::Up(KEY), LAYOUT, |_| panic!()));
    assert!(ledger.apply(InputEvent::Down(KEY), LAYOUT, |_| true));
    assert!(!ledger.apply(InputEvent::Up(KEY), LAYOUT, |_| false));
    assert_eq!(ledger.counts(), (1, 0, 1));
    assert!(ledger.release(|record| record == up(KEY)));
    assert!(ledger.apply(InputEvent::Down(CTRL), LAYOUT, |_| true));
    assert!(ledger.apply(InputEvent::Up(CTRL), LAYOUT, |record| record == up(CTRL)));
    assert!(ledger.release(|_| panic!()));
    assert_eq!(ledger.counts(), (3, 1, 0));
}
