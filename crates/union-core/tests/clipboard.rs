use union_core::clipboard::{Clipboard, Directions, FocusAction, Paste};
use union_core::lease::{LEASE_TIMEOUT_MS, Lease};
use union_core::session::{INITIAL_GENERATION, SessionInfo};
use union_core::wire::{CAP_INPUT, Control, MAX_CLIPBOARD_TEXT_BYTES};

const INFO: SessionInfo = SessionInfo {
    session: [1; 16],
    generation: INITIAL_GENERATION,
    capabilities: CAP_INPUT,
};
const BOTH: Directions = Directions {
    send: true,
    receive: true,
};

fn endpoint(counter: u64) -> Clipboard {
    Clipboard::connect(INFO, BOTH, counter).unwrap()
}

#[test]
fn connect_does_not_publish_stale_data() {
    let mut a = endpoint(8);
    let mut b = endpoint(42);
    assert!(a.observe(8, Some("stale")).is_none());
    let Some(FocusAction::Request(request)) = a.enter_focus(8, Some("stale")) else {
        panic!()
    };
    assert!(b.answer(request, 42, Some("also stale")).is_none());
    let Some(FocusAction::Offer(offer)) = a.enter_focus(9, Some("new")) else {
        panic!()
    };
    assert_eq!(offer.text, "new");
}

const TEXT: &str = "日本語\r\nمرحبا e\u{301} 𝄞";

#[test]
fn native_self_write_is_not_echoed() {
    let mut a = endpoint(1);
    let mut b = endpoint(11);
    let offer = a.observe(2, Some(TEXT)).unwrap();
    let ack = b.receive(&offer, |expected, text| {
        assert_eq!((expected, text), (11, TEXT));
        Some(17)
    });
    assert_eq!(
        ack,
        Some(Control::ClipboardAck {
            session: INFO.session,
            offer_id: offer.revision.id,
            accepted: true,
        })
    );
    assert!(
        a.acknowledge(INFO.generation, ack.unwrap(), 2, None)
            .is_none()
    );
    assert!(b.observe(17, Some(TEXT)).is_none());
    assert!(b.observe(17, Some(TEXT)).is_none());
    let Some(FocusAction::Request(request)) = a.enter_focus(2, Some(TEXT)) else {
        panic!()
    };
    assert!(b.answer(request, 17, Some(TEXT)).is_none());
}

#[test]
fn same_text_recopied_is_a_new_action() {
    let mut a = endpoint(3);
    let mut b = endpoint(u32::MAX as u64);
    let first = a.observe(4, Some(TEXT)).unwrap();
    b.receive(&first, |_, _| Some(0)).unwrap();
    // Re-copy before the notification from the remote write is processed.
    let second = b.observe(1, Some(TEXT)).unwrap();
    assert_eq!(second.text, TEXT);
    let third = b.observe(2, Some(TEXT)).unwrap();
    assert!(third.revision.id > second.revision.id);
    assert!(b.observe(2, Some(TEXT)).is_none());
}

#[test]
fn pending_remote_write_cannot_overwrite_new_local_copy() {
    for observed in [false, true] {
        let mut a = endpoint(11);
        let mut b = endpoint(9);
        let Some(FocusAction::Request(request)) = a.enter_focus(11, None) else {
            panic!()
        };
        let offer = b.answer(request, 10, Some(TEXT)).unwrap();
        if observed {
            a.observe(12, Some("local")).unwrap();
        }
        let ack = a.receive(&offer, |expected, _| {
            assert!(!observed, "snapshot invalidated before native write");
            // User advanced the counter to 12 before the native compare.
            (expected == 12).then_some(13)
        });
        assert!(matches!(
            ack,
            Some(Control::ClipboardAck {
                accepted: false,
                ..
            })
        ));
        assert!(a.receive(&offer, |_, _| panic!()).is_none());
        if !observed {
            assert_eq!(a.observe(12, Some("local")).unwrap().text, "local");
        }
    }
}

#[test]
fn pending_offer_cannot_cross_a_local_publication() {
    let mut a = endpoint(5);
    let mut b = endpoint(8);
    let offer = a.observe(6, Some("a")).unwrap();
    let other = b.observe(9, Some("b")).unwrap();
    for (endpoint, pending) in [(&mut b, offer), (&mut a, other)] {
        assert!(matches!(
            endpoint.receive(&pending, |_, _| panic!()),
            Some(Control::ClipboardAck {
                accepted: false,
                ..
            })
        ));
    }
}

#[test]
fn a_counter_checkpoint_only_releases_the_matching_unshareable_copy() {
    let mut a = endpoint(3);
    let mut b = endpoint(8);
    let in_flight = b.observe(9, Some("older")).unwrap();
    assert!(a.observe(4, None).is_none());
    let Some(FocusAction::Request(first)) = a.enter_focus(4, None) else {
        panic!()
    };
    assert!(b.checkpoint_requested(first));
    assert!(!b.checkpoint_requested(first));
    assert!(a.observe(5, None).is_none());
    let Some(FocusAction::Request(second)) = a.enter_focus(5, None) else {
        panic!()
    };
    assert!(!a.checkpoint_ack(first.id));
    assert_eq!(
        a.receive(&in_flight, |_, _| panic!()),
        Some(ack(in_flight.revision.id, false))
    );
    assert!(a.checkpoint_ack(second.id));
    assert!(
        !a.synchronized(),
        "no permission to paste the previous value"
    );
    let after = b.observe(10, Some("newer")).unwrap();
    assert_eq!(
        a.receive(&after, |expected, text| {
            assert_eq!((expected, text), (5, "newer"));
            Some(6)
        }),
        Some(ack(after.revision.id, true))
    );
    assert!(a.synchronized());
    a.pause();
    assert!(!a.synchronized());
}

#[test]
fn oversize_or_nul_text_is_rejected() {
    let max = "é".repeat(MAX_CLIPBOARD_TEXT_BYTES as usize / 2);
    let mut a = endpoint(0);
    let mut b = endpoint(100);
    for (index, bad) in ["a\0b", &format!("{max}a")].into_iter().enumerate() {
        let counter = 2 * index as u64 + 1;
        assert!(a.observe(counter, Some(bad)).is_none());
        let mut offer = a.observe(counter + 1, Some(&max)).unwrap();
        offer.text = bad;
        assert!(matches!(
            b.receive(&offer, |_, _| panic!()),
            Some(Control::ClipboardAck {
                accepted: false,
                ..
            })
        ));
    }
    let offer = a.observe(5, Some(&max)).unwrap();
    assert!(matches!(
        b.receive(&offer, |_, text| {
            assert_eq!(text, max);
            Some(101)
        }),
        Some(Control::ClipboardAck { accepted: true, .. })
    ));
}

#[test]
fn empty_text_is_distinct_from_absent_text() {
    let mut a = endpoint(0);
    let mut b = endpoint(100);
    assert!(a.observe(1, None).is_none());
    let offer = a.observe(2, Some("")).unwrap();
    assert!(matches!(
        b.receive(&offer, |_, text| {
            assert_eq!(text, "");
            Some(101)
        }),
        Some(Control::ClipboardAck { accepted: true, .. })
    ));
    assert!(b.observe(101, Some("")).is_none());
}

#[test]
fn disconnect_discards_pending_offers() {
    let mut a = endpoint(1);
    let mut b = endpoint(7);
    let Some(FocusAction::Request(request)) = a.enter_focus(1, None) else {
        panic!()
    };
    let offer = b.answer(request, 8, Some(TEXT)).unwrap();
    a.disconnect();
    assert!(a.receive(&offer, |_, _| panic!()).is_none());
    assert!(a.observe(2, Some(TEXT)).is_none());
    assert!(a.enter_focus(2, Some(TEXT)).is_none());
    assert!(!a.resume(INFO, 2));
    let mut fresh = Clipboard::connect(
        SessionInfo {
            session: [2; 16],
            ..INFO
        },
        BOTH,
        3,
    )
    .unwrap();
    assert!(fresh.receive(&offer, |_, _| panic!()).is_none());
}

#[test]
fn pause_and_generation_cuts_rebaseline_both_directions() {
    for generation in [INFO.generation, INFO.generation + 1] {
        let mut a = endpoint(1);
        let mut b = endpoint(9);
        let old = b.observe(10, Some(TEXT)).unwrap();
        let Some(FocusAction::Request(request)) = a.enter_focus(1, None) else {
            panic!()
        };
        a.pause();
        b.pause();
        assert!(b.answer(request, 11, Some(TEXT)).is_none());
        assert!(a.observe(2, Some(TEXT)).is_none());
        assert!(a.enter_focus(2, Some(TEXT)).is_none());
        assert!(a.receive(&old, |_, _| panic!()).is_none());
        assert!(!a.resume(
            SessionInfo {
                generation: 0,
                ..INFO
            },
            3
        ));
        assert!(!a.resume(
            SessionInfo {
                session: [2; 16],
                ..INFO
            },
            3
        ));
        let next = SessionInfo { generation, ..INFO };
        assert!(a.resume(next, 3));
        assert!(b.resume(next, 11));
        assert!(a.observe(3, Some("paused")).is_none());
        assert!(b.observe(11, Some("paused")).is_none());
        assert!(a.receive(&old, |_, _| panic!()).is_none());
        assert!(b.answer(request, 11, Some(TEXT)).is_none());
        let Some(FocusAction::Request(fresh)) = a.enter_focus(3, None) else {
            panic!()
        };
        let offer = b.answer(fresh, 12, Some(TEXT)).unwrap();
        assert!(matches!(
            a.receive(&offer, |counter, _| {
                assert_eq!(counter, 3);
                Some(4)
            }),
            Some(Control::ClipboardAck { accepted: true, .. })
        ));
    }
}

#[test]
fn directions_are_independent_and_default_off() {
    let mut off = Clipboard::connect(INFO, Directions::default(), 0).unwrap();
    let mut send = Clipboard::connect(
        INFO,
        Directions {
            send: true,
            receive: false,
        },
        0,
    )
    .unwrap();
    let mut recv = Clipboard::connect(
        INFO,
        Directions {
            send: false,
            receive: true,
        },
        1,
    )
    .unwrap();
    assert!(off.observe(1, Some(TEXT)).is_none());
    assert!(off.enter_focus(1, Some(TEXT)).is_none());
    assert!(recv.observe(2, Some(TEXT)).is_none());
    assert!(send.enter_focus(0, None).is_none());
    let Some(FocusAction::Request(request)) = recv.enter_focus(2, None) else {
        panic!()
    };
    assert!(off.answer(request, 2, Some(TEXT)).is_none());
    assert!(recv.answer(request, 3, Some(TEXT)).is_none());
    let offer = send.answer(request, 1, Some(TEXT)).unwrap();
    assert_eq!(
        off.receive(&offer, |_, _| panic!()),
        Some(ack(offer.revision.id, false))
    );
    assert!(off.receive(&offer, |_, _| panic!()).is_none());
    assert!(matches!(
        recv.receive(&offer, |_, _| Some(3)),
        Some(Control::ClipboardAck { accepted: true, .. })
    ));
}

#[test]
fn declined_reverse_offer_does_not_strand_the_permitted_direction() {
    let mut a = Clipboard::connect(
        INFO,
        Directions {
            send: true,
            receive: false,
        },
        1,
    )
    .unwrap();
    let mut b = endpoint(7);
    let reverse = b.observe(8, Some("private")).unwrap();
    assert_eq!(b.paste(8, Some(1)), Paste::Wait);
    let refusal = a.receive(&reverse, |_, _| panic!()).unwrap();
    assert_eq!(refusal, ack(reverse.revision.id, false));
    assert!(b.acknowledge(1, refusal, 8, Some(1)).is_none());
    let Some(FocusAction::Request(request)) = b.enter_focus(8, None) else {
        panic!()
    };
    let permitted = a.answer(request, 2, Some(TEXT)).unwrap();
    let result = b.receive(&permitted, |expected, text| {
        assert_eq!((expected, text), (8, TEXT));
        Some(9)
    });
    assert_eq!(result, Some(ack(permitted.revision.id, true)));
    assert!(b.observe(9, Some(TEXT)).is_none());
}

#[test]
fn unsupported_local_change_also_guards_against_in_flight_overwrite() {
    let mut a = endpoint(1);
    let mut b = endpoint(9);
    let pending = b.observe(10, Some(TEXT)).unwrap();
    assert!(a.observe(2, None).is_none());
    let rejected = a.receive(&pending, |_, _| panic!()).unwrap();
    assert_eq!(rejected, ack(pending.revision.id, false));
    assert!(b.acknowledge(INFO.generation, rejected, 10, None).is_none());
    // A fresh focus snapshot authorizes a new request for the current offer.
    let Some(FocusAction::Request(request)) = a.enter_focus(2, None) else {
        panic!()
    };
    let fresh = b.answer(request, 10, Some(TEXT)).unwrap();
    assert_eq!(
        a.receive(&fresh, |expected, _| {
            assert_eq!(expected, 2);
            Some(3)
        }),
        Some(ack(fresh.revision.id, true))
    );
}

#[test]
fn crossed_spontaneous_offer_does_not_consume_the_focus_reply() {
    for (counter, text) in [(8, "first"), (9, "newer")] {
        let mut a = endpoint(1);
        let mut b = endpoint(7);
        let spontaneous = b.observe(8, Some("first")).unwrap();
        let Some(FocusAction::Request(request)) = a.enter_focus(1, None) else {
            panic!()
        };
        let reply = b.answer(request, counter, Some(text)).unwrap();
        let first = a.receive(&spontaneous, |_, _| Some(2)).unwrap();
        assert!(b.acknowledge(1, first, counter, None).is_none());
        let latest = a
            .receive(&reply, |expected, value| {
                assert_eq!((expected, value), (2, text));
                Some(3)
            })
            .unwrap();
        assert_eq!(latest, ack(reply.revision.id, true));
        assert!(b.acknowledge(1, latest, counter, None).is_none());
        let Paste::Request(paste) = b.paste(counter, Some(12)) else {
            panic!()
        };
        assert!(a.authorize_paste(paste, 3, Some(12)));
    }
}

#[test]
fn only_the_requested_reply_can_replace_an_unsupported_local_copy() {
    let mut a = endpoint(1);
    let mut b = endpoint(7);
    let old = b.observe(8, Some(TEXT)).unwrap();
    assert!(a.observe(2, None).is_none());
    let Some(FocusAction::Request(request)) = a.enter_focus(2, None) else {
        panic!()
    };
    assert_eq!(
        a.receive(&old, |_, _| panic!()),
        Some(ack(old.revision.id, false))
    );
    let reply = b.answer(request, 8, Some(TEXT)).unwrap();
    assert_eq!(
        a.receive(&reply, |_, _| Some(3)),
        Some(ack(reply.revision.id, true))
    );
}

#[test]
fn newer_focus_request_can_supersede_a_pending_reply_without_inheriting_a_paste() {
    let mut a = endpoint(0);
    let mut b = endpoint(3);
    let Some(FocusAction::Request(one)) = a.enter_focus(0, None) else {
        panic!()
    };
    let first = b.answer(one, 4, Some(TEXT)).unwrap();
    assert_eq!(b.paste(4, Some(8)), Paste::Wait);
    let Some(FocusAction::Request(two)) = a.enter_focus(0, None) else {
        panic!()
    };
    let second = b.answer(two, 4, Some(TEXT)).unwrap();
    assert_eq!(
        a.receive(&first, |_, _| panic!()),
        Some(ack(first.revision.id, false))
    );
    let ok = a.receive(&second, |_, _| Some(1)).unwrap();
    assert_eq!(ok, ack(second.revision.id, true));
    assert!(b.acknowledge(1, ok, 4, Some(8)).is_none());
}

#[test]
fn superseded_focus_request_and_stale_revisions_never_write() {
    let mut a = endpoint(0);
    let mut b = endpoint(3);
    let Some(FocusAction::Request(first)) = a.enter_focus(0, None) else {
        panic!()
    };
    let stale = b.answer(first, 4, Some(TEXT)).unwrap();
    let Some(FocusAction::Request(second)) = a.enter_focus(0, None) else {
        panic!()
    };
    let mut fresh = b.answer(second, 5, Some("fresh")).unwrap();
    assert_eq!(
        a.receive(&stale, |_, _| panic!()),
        Some(ack(stale.revision.id, false))
    );
    fresh.revision.generation += 1;
    assert!(a.receive(&fresh, |_, _| panic!()).is_none());
    fresh.revision.generation -= 1;
    assert_eq!(
        a.receive(&fresh, |_, _| Some(1)),
        Some(ack(fresh.revision.id, true))
    );
    assert!(a.receive(&stale, |_, _| panic!()).is_none());
    assert!(a.receive(&fresh, |_, _| panic!()).is_none());
}

fn ack(offer_id: u64, accepted: bool) -> Control {
    Control::ClipboardAck {
        session: INFO.session,
        offer_id,
        accepted,
    }
}

#[test]
fn only_exact_successful_write_ack_releases_one_paste() {
    let mut a = endpoint(12);
    let mut b = endpoint(24);
    let first = a.observe(13, Some(TEXT)).unwrap();
    assert_eq!(a.paste(13, Some(7)), Paste::Wait);
    let second = a.observe(14, Some(TEXT)).unwrap();
    assert_eq!(a.paste(14, Some(7)), Paste::Wait);
    let accepted = b.receive(&second, |_, _| Some(26)).unwrap();
    assert!(
        a.acknowledge(1, ack(first.revision.id, true), 14, Some(7))
            .is_none()
    );
    assert!(a.acknowledge(2, accepted, 14, Some(7)).is_none());
    assert!(
        a.acknowledge(
            1,
            Control::ClipboardAck {
                session: [4; 16],
                offer_id: second.revision.id,
                accepted: true
            },
            14,
            Some(7)
        )
        .is_none()
    );
    let queued = a.acknowledge(1, accepted, 14, Some(7)).unwrap();
    assert!(b.authorize_paste(queued, 26, Some(7)));
    assert!(!b.authorize_paste(queued, 26, Some(7)), "duplicate gesture");
    assert!(a.acknowledge(1, accepted, 14, Some(7)).is_none());
    let Paste::Request(again) = a.paste(14, Some(7)) else {
        panic!()
    };
    assert!(b.authorize_paste(again, 26, Some(7)));
    let reverse = b.observe(27, Some("reverse")).unwrap();
    assert!(matches!(
        a.receive(&reverse, |expected, text| {
            assert_eq!((expected, text), (14, "reverse"));
            Some(20)
        }),
        Some(Control::ClipboardAck { accepted: true, .. })
    ));
    assert!(a.observe(20, Some("reverse")).is_none());
}

#[test]
fn destination_rechecks_the_installed_revision_counter_and_live_lease() {
    for cause in 0..6 {
        let mut src = endpoint(1);
        let mut dst = endpoint(8);
        let offer = src.observe(2, Some(TEXT)).unwrap();
        let written = dst.receive(&offer, |_, _| Some(9)).unwrap();
        assert!(src.acknowledge(1, written, 2, None).is_none());
        let Paste::Request(request) = src.paste(2, Some(12)) else {
            panic!()
        };
        let mut counter = 9;
        let mut lease = Some(12);
        match cause {
            0 => counter = 10, // Notification has not arrived yet.
            1 => {
                counter = 10;
                assert!(dst.observe(counter, None).is_none());
            }
            2 => lease = Some(13),
            3 => lease = None,
            4 => dst.pause(),
            _ => {
                let newer = src.observe(3, Some("another")).unwrap();
                assert!(dst.receive(&newer, |_, _| Some(10)).is_some());
                counter = 10;
            }
        }
        assert!(!dst.authorize_paste(request, counter, lease));
        assert!(!dst.authorize_paste(request, 9, Some(12)));
    }
}

#[test]
fn refused_or_stale_write_cannot_unlock_paste() {
    for (accepted, counter, current) in [
        (false, 2, Some(7)),
        (true, 3, Some(7)),
        (true, 2, Some(8)),
        (true, 2, None),
    ] {
        let mut a = endpoint(1);
        let id = a.observe(2, Some(TEXT)).unwrap().revision.id;
        assert_eq!(a.paste(2, Some(7)), Paste::Wait);
        assert!(
            a.acknowledge(1, ack(id, accepted), counter, current)
                .is_none()
        );
        assert!(a.acknowledge(1, ack(id, true), 2, Some(7)).is_none());
        if !accepted {
            assert_eq!(a.paste(2, Some(7)), Paste::Denied);
        }
    }
}

#[test]
fn expiry_focus_loss_and_session_cuts_cancel_pending_paste() {
    for cut in 0..5 {
        let mut a = endpoint(1);
        let mut lease = Lease::new(7, 0).unwrap();
        let id = a.observe(2, Some(TEXT)).unwrap().revision.id;
        assert_eq!(a.paste(2, None), Paste::Denied);
        assert_eq!(a.paste(2, Some(0)), Paste::Denied);
        assert_eq!(a.paste(2, Some(7)), Paste::Wait);
        match cut {
            0 => a.leave_focus(),
            1 => a.pause(),
            2 => a.disconnect(),
            3 => {
                a.pause();
                assert!(a.resume(INFO, 2));
            }
            _ => {
                assert!(lease.expire(LEASE_TIMEOUT_MS).is_empty());
            }
        }
        let live = lease
            .validate(7, if cut == 4 { LEASE_TIMEOUT_MS } else { 1 })
            .ok()
            .map(|_| 7);
        assert!(a.acknowledge(1, ack(id, true), 2, live).is_none());
    }
}
