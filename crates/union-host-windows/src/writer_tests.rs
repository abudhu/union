use super::*;
use union_core::video::CodecConfig;

#[test]
fn discarded_successor_requires_expired_unpublished_input_and_a_new_capture() {
    let stamp = |capture_us| Stamp {
        capture_us,
        duration_us: 16_667,
    };
    let order = |generation| {
        Order::new(VideoScope {
            session_id: [7; 16],
            control_generation: generation,
            video_generation: generation,
        })
        .unwrap()
    };
    let end = 100 + FRAME_AGE_LIMIT_US;
    for generation in [2, 3] {
        let mut next = order(generation);
        next.begin(stamp(100), 100).unwrap();
        assert!(next.discard_bootstrap(end).is_err());
        next.discard_bootstrap(end + 1).unwrap();
        assert!(next.begin(stamp(100), 100).is_err());
        assert_eq!(next.begin(stamp(end + 2), end + 2).unwrap(), 0);
        assert!(
            next.discard_bootstrap(end * 3).is_err(),
            "one replacement only"
        );

        let mut published = order(generation);
        published.begin(stamp(100), 100).unwrap();
        published.start_publish(101).unwrap();
        assert!(published.discard_bootstrap(end + 1).is_err());

        let mut retired = order(generation);
        retired.begin(stamp(100), 100).unwrap();
        retired.cancel().unwrap();
        assert!(retired.discard_bootstrap(end + 1).is_err());
    }
    let mut initial = order(1);
    initial.begin(stamp(100), 100).unwrap();
    assert!(initial.discard_bootstrap(end + 1).is_err());
}

#[test]
fn expired_bootstrap_keeps_native_slot_and_cannot_replay_or_submit() {
    let mut order = Order::new(VideoScope {
        session_id: [1; 16],
        control_generation: 1,
        video_generation: 1,
    })
    .unwrap();
    let stamp = Stamp {
        capture_us: 100,
        duration_us: 33_333,
    };
    order.begin(stamp, stamp.capture_us).unwrap();
    let on_time = stamp.capture_us + FRAME_AGE_LIMIT_US;
    order.start_publish(on_time).unwrap();
    assert!(matches!(
        order.reserve(on_time + 1),
        Err(WriterError::Transport(VideoFailure::FrameAge))
    ));
    assert!(
        order.ticket().is_err(),
        "timed-out bootstrap cannot start its AU"
    );
    assert!(
        order.start_publish(on_time).is_err(),
        "cannot replay even at an eligible clock value"
    );
    let next = Stamp {
        capture_us: on_time + 1,
        ..stamp
    };
    assert!(order.begin(next, next.capture_us).is_err());
    assert!(order.release_after_native_close().is_err());
    order.cancel().unwrap();
    let held = order
        .pending
        .expect("native ownership held during retirement");
    assert_eq!(held.stamp.capture_us, stamp.capture_us);
    assert!(held.publishing && held.ticket.is_none());
    order.release_after_native_close().unwrap();
    assert!(order.pending.is_none());
    assert!(
        order.begin(next, next.capture_us).is_err(),
        "retired binding remains unusable"
    );
}

#[test]
fn one_slot_keeps_original_age_and_retired_head_until_native_close() {
    let scope = VideoScope {
        session_id: [1; 16],
        control_generation: 1,
        video_generation: 1,
    };
    let stamp = |capture_us| Stamp {
        capture_us,
        duration_us: 33_333,
    };
    let mut aging = Order::new(scope).unwrap();
    assert!(aging.begin(stamp(100), 99).is_err());
    assert_eq!(aging.begin(stamp(100), 100).unwrap(), 0);
    assert!(aging.begin(stamp(101), 101).is_err());
    assert!(aging.check_submission(100 + FRAME_AGE_LIMIT_US).is_ok());
    assert!(matches!(
        aging.start_publish(101 + FRAME_AGE_LIMIT_US),
        Err(WriterError::Transport(VideoFailure::FrameAge))
    ));
    assert!(aging.pending.unwrap().ticket.is_none());
    aging.cancel().unwrap();
    aging.release_after_native_close().unwrap();

    retire_next_reference_after_bootstrap(scope, true);
}

#[test]
fn unpolled_expired_reference_holds_exact_ticket_and_cannot_continue_old_lane() {
    retire_next_reference_after_bootstrap(
        VideoScope {
            session_id: [1; 16],
            control_generation: 1,
            video_generation: 1,
        },
        false,
    );
}

fn retire_next_reference_after_bootstrap(scope: VideoScope, polled: bool) {
    let stamp = |capture_us| Stamp {
        capture_us,
        duration_us: 33_333,
    };
    let mut order = Order::new(scope).unwrap();
    order.begin(stamp(100), 100).unwrap();
    let config = CodecConfig::new(
        union_core::video::ConfigMeta {
            generation: 1,
            config_id: 1,
            width: 640,
            height: 352,
            range: union_core::video::ColorRange::Limited,
            matrix: union_core::video::ColorMatrix::Bt709,
        },
        &[0x67, 1, 2, 3],
        &[0x68, 4],
    )
    .unwrap();
    // Simulate the config writer completing; no network or native activity.
    order.sender.install_config(scope, config).unwrap();
    order.start_publish(101).unwrap();
    let head = order.reserve(102).unwrap();
    assert_eq!(
        (head.sequence(), head.capture_us(), head.scope()),
        (0, 100, scope)
    );
    let au = |capture_us| {
        AccessUnit::new(
            union_core::video::AuMeta {
                generation: 1,
                sequence: 0,
                config_id: 1,
                capture_us,
                duration_us: 33_333,
                keyframe: true,
            },
            &[0, 0, 0, 2, 0x65, 1],
        )
        .unwrap()
    };
    assert!(
        order.match_output(au(102)).is_err(),
        "cannot restamp at output"
    );
    order.match_output(au(100)).unwrap();
    order.sender.check_output(head, au(100), 102).unwrap();
    order.sender.finish_delivered(head, 102).unwrap();
    order.delivered().unwrap();
    assert!(order.begin(stamp(100), 103).is_err());
    assert_eq!(order.begin(stamp(103), 103).unwrap(), 1);
    let next = order.pending.unwrap().ticket.unwrap();
    assert_eq!(
        (next.sequence(), next.capture_us(), next.scope()),
        (1, 103, scope)
    );
    order.check_submission(104).unwrap();
    if polled {
        let sent = order.start_publish(103 + FRAME_AGE_LIMIT_US).unwrap();
        let frame = AccessUnit::new(
            union_core::video::AuMeta {
                sequence: 1,
                capture_us: 103,
                keyframe: false,
                ..au(100).meta()
            },
            &[0, 0, 0, 2, 0x41, 1],
        )
        .unwrap();
        let limit = 103 + FRAME_AGE_LIMIT_US;
        order.sender.check_output(next, frame, limit).unwrap();
        let expired = order
            .sender
            .check_output(next, frame, limit + 1)
            .unwrap_err();
        assert_eq!(expired, VideoError::Retired);
        assert!(matches!(
            sent.au_failure(expired.into(), || Ok(limit + 1)),
            WriterError::Transport(VideoFailure::FrameAge)
        ));
        assert!(matches!(
            sent.au_failure(expired.into(), || Ok(limit)),
            WriterError::Transport(VideoFailure::Codec(VideoError::Retired))
        ));
        assert!(matches!(
            sent.au_failure(VideoError::WrongSequence.into(), || panic!(
                "unrelated error"
            )),
            WriterError::Transport(VideoFailure::Codec(VideoError::WrongSequence))
        ));
        assert!(
            order.start_publish(103 + FRAME_AGE_LIMIT_US).is_err(),
            "no replay after an interrupted publish"
        );
    } else {
        assert!(matches!(
            order.check_submission(104 + FRAME_AGE_LIMIT_US),
            Err(WriterError::Transport(VideoFailure::FrameAge))
        ));
    }
    assert!(order.begin(stamp(104), 104 + FRAME_AGE_LIMIT_US).is_err());
    assert!(
        order.release_after_native_close().is_err(),
        "must first retire"
    );
    order.cancel().unwrap();
    assert!(order.check_submission(104 + FRAME_AGE_LIMIT_US).is_err());
    let successor = VideoScope {
        control_generation: 2,
        video_generation: 2,
        ..scope
    };
    assert_eq!(
        order.sender.advance(successor),
        Err(VideoError::Outstanding)
    );
    assert_eq!(order.pending.unwrap().ticket, Some(next));
    assert_eq!(order.pending.unwrap().publishing, polled);
    assert_eq!(order.next, 1, "abandoned reference never committed");
    order.release_after_native_close().unwrap();
    order.sender.advance(successor).unwrap();
    assert!(
        order
            .begin(stamp(105 + FRAME_AGE_LIMIT_US), 105 + FRAME_AGE_LIMIT_US)
            .is_err(),
        "this binding is one-shot"
    );
}
