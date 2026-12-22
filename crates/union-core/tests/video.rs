use union_core::video::{
    AccessUnit, AuMeta, CodecConfig, ColorMatrix, ColorRange, ConfigMeta, FRAME_AGE_LIMIT_US,
    MAX_AU_BYTES, MAX_NALS, MAX_PARAMETER_SET_BYTES, Record, SendState, Submission, VideoError,
    VideoReceiver, VideoScope, VideoSender, annex_b_to_avcc,
};

// Header-level fixtures only; not pictures suitable for a hardware decoder.
const IDR: &[u8] = &[0, 0, 0, 2, 0x65, 0x80];
const INTER: &[u8] = &[0, 0, 0, 2, 0x41, 0x80];
const SPS: &[u8] = &[0x67, 0x64, 0, 0x28];
const PPS: &[u8] = &[0x68, 0x80];
const CONTROL: u64 = 20;
const CONFIG: u64 = 3;
const SESSION: [u8; 16] = [1; 16];

fn scope(video_generation: u64) -> VideoScope {
    VideoScope {
        session_id: SESSION,
        control_generation: CONTROL,
        video_generation,
    }
}

fn au_meta(generation: u64, sequence: u64, keyframe: bool) -> AuMeta {
    AuMeta {
        generation,
        sequence,
        config_id: CONFIG,
        capture_us: 0x0102_0304,
        duration_us: 0x0506,
        keyframe,
    }
}

fn au(generation: u64, sequence: u64, keyframe: bool) -> AccessUnit<'static> {
    AccessUnit::new(
        au_meta(generation, sequence, keyframe),
        if keyframe { IDR } else { INTER },
    )
    .unwrap()
}

fn config_meta(generation: u64) -> ConfigMeta {
    ConfigMeta {
        generation,
        config_id: CONFIG,
        width: 1920,
        height: 1080,
        range: ColorRange::Limited,
        matrix: ColorMatrix::Bt709,
    }
}

fn config(generation: u64) -> CodecConfig<'static> {
    CodecConfig::new(config_meta(generation), SPS, PPS).unwrap()
}

fn ticket_au(ticket: Submission, keyframe: bool) -> AccessUnit<'static> {
    AccessUnit::new(
        AuMeta {
            capture_us: ticket.capture_us(),
            ..au_meta(ticket.scope().video_generation, ticket.sequence(), keyframe)
        },
        if keyframe { IDR } else { INTER },
    )
    .unwrap()
}

#[test]
fn capture_slot_keeps_latest_unsubmitted_frame() {
    let active = scope(1);
    let mut sender = VideoSender::new(active).unwrap();
    sender.offer(active, 10, "first").unwrap();
    sender.offer(active, 11, "latest").unwrap();
    assert_eq!(
        sender.offer(active, 10, "out of order"),
        Err(VideoError::Timestamp)
    );
    let (ticket, image) = sender.submit(active, 12).unwrap().unwrap();
    assert_eq!(
        (ticket.sequence(), ticket.capture_us(), image),
        (0, 11, "latest")
    );
    assert_eq!(ticket.scope(), active);
    assert!(sender.submit(active, 12).unwrap().is_none());
}

#[test]
fn submitted_reference_frames_are_not_dropped() {
    let active = scope(1);
    let mut sender = VideoSender::new(active).unwrap();
    sender.install_config(active, config(1)).unwrap();
    sender.offer(active, 10, 'a').unwrap();
    let (a, 'a') = sender.submit(active, 10).unwrap().unwrap() else {
        panic!("lost a")
    };
    sender.offer(active, 11, 'b').unwrap();
    let (b, 'b') = sender.submit(active, 11).unwrap().unwrap() else {
        panic!("lost b")
    };
    sender.offer(active, 12, 'c').unwrap();
    sender.offer(active, 13, 'd').unwrap();
    assert!(sender.submit(active, 13).unwrap().is_none());
    assert_eq!(
        sender.finish_delivered(b, 13),
        Err(VideoError::WrongSequence)
    );
    assert_eq!(
        sender.check_output(b, ticket_au(b, false), 13),
        Err(VideoError::WrongSequence)
    );
    assert_eq!(
        sender.finish_delivered(a, 13),
        Err(VideoError::OutputUnchecked)
    );
    assert_eq!(sender.check_output(a, ticket_au(a, true), 13), Ok(()));
    assert_eq!(
        sender.check_output(b, ticket_au(b, false), 13),
        Err(VideoError::WrongSequence)
    );
    assert!(sender.submit(active, 13).unwrap().is_none());
    assert_eq!(sender.finish_delivered(a, 14), Ok(SendState::Running));
    let (d, 'd') = sender.submit(active, 14).unwrap().unwrap() else {
        panic!("lost d")
    };
    assert_eq!((a.sequence(), b.sequence(), d.sequence()), (0, 1, 2));
    assert_eq!(
        sender.finish_delivered(a, 14),
        Err(VideoError::WrongSequence)
    );
    assert_eq!(
        sender.finish_delivered(b, 14),
        Err(VideoError::OutputUnchecked)
    );
    sender.check_output(b, ticket_au(b, false), 14).unwrap();
    assert_eq!(sender.finish_delivered(b, 14), Ok(SendState::Running));
    sender.check_output(d, ticket_au(d, false), 14).unwrap();
    assert_eq!(sender.finish_delivered(d, 14), Ok(SendState::Running));
}

#[test]
fn output_gate_checks_metadata_before_observing_the_clock() {
    let active = scope(1);
    let mut sender = VideoSender::new(active).unwrap();
    sender.offer(active, 10, ()).unwrap();
    let (ticket, _) = sender.submit(active, 10).unwrap().unwrap();
    let head = ticket_au(ticket, true);
    assert_eq!(
        sender.check_output(ticket, head, u64::MAX),
        Err(VideoError::WrongConfig)
    );
    assert_eq!(
        sender.install_config(active, config(2)),
        Err(VideoError::WrongGeneration)
    );
    sender.install_config(active, config(1)).unwrap();
    let replacement = CodecConfig::new(
        ConfigMeta {
            config_id: CONFIG + 1,
            ..config_meta(1)
        },
        SPS,
        PPS,
    )
    .unwrap();
    assert_eq!(
        sender.install_config(active, replacement),
        Err(VideoError::WrongConfig)
    );

    let meta = head.meta();
    for (bad, expected) in [
        (
            AuMeta {
                generation: 2,
                ..meta
            },
            VideoError::WrongGeneration,
        ),
        (
            AuMeta {
                sequence: 1,
                ..meta
            },
            VideoError::WrongSequence,
        ),
        (
            AuMeta {
                capture_us: 11,
                ..meta
            },
            VideoError::WrongCaptureTime,
        ),
        (
            AuMeta {
                config_id: CONFIG + 1,
                ..meta
            },
            VideoError::WrongConfig,
        ),
    ] {
        let output = AccessUnit::new(bad, IDR).unwrap();
        assert_eq!(sender.check_output(ticket, output, u64::MAX), Err(expected));
    }
    assert_eq!(
        sender.check_output(ticket, ticket_au(ticket, false), 0),
        Err(VideoError::NeedIdr)
    );
    assert_eq!(
        sender.finish_delivered(ticket, u64::MAX),
        Err(VideoError::OutputUnchecked)
    );
    sender.check_output(ticket, head, 10).unwrap();
    sender.finish_delivered(ticket, 10).unwrap();
}

#[test]
fn delayed_sender_work_cannot_mutate_the_successor() {
    let old = scope(1);
    let active = scope(2);
    let foreign = VideoScope {
        session_id: [2; 16],
        ..active
    };
    let mut sender = VideoSender::new(old).unwrap();
    sender.offer(old, 10, 'a').unwrap();
    let (abandoned, _) = sender.submit(old, 10).unwrap().unwrap();
    sender.retire(old).unwrap();
    assert_eq!(sender.advance(active), Err(VideoError::Outstanding));
    sender.release_retired(abandoned).unwrap();
    assert_eq!(sender.advance(foreign), Err(VideoError::WrongSession));
    sender.advance(active).unwrap();

    sender.offer(active, 10, 'b').unwrap();
    let (head, _) = sender.submit(active, 10).unwrap().unwrap();
    let mut other = VideoSender::new(foreign).unwrap();
    other.offer(foreign, 10, ()).unwrap();
    let (foreign_ticket, _) = other.submit(foreign, 10).unwrap().unwrap();
    assert_eq!(head.sequence(), foreign_ticket.sequence());
    assert_eq!(head.capture_us(), foreign_ticket.capture_us());
    let output = ticket_au(head, true);
    sender.offer(active, 11, 'c').unwrap();
    for (source, ticket, error) in [
        (old, abandoned, VideoError::WrongGeneration),
        (foreign, foreign_ticket, VideoError::WrongSession),
    ] {
        assert_eq!(sender.install_config(source, config(2)), Err(error));
        assert_eq!(sender.offer(source, u64::MAX, 'x'), Err(error));
        assert_eq!(sender.poll(source, u64::MAX, true), Err(error));
        assert_eq!(sender.submit(source, u64::MAX), Err(error));
        assert_eq!(sender.check_output(ticket, output, u64::MAX), Err(error));
        assert_eq!(sender.finish_delivered(ticket, u64::MAX), Err(error));
        assert_eq!(sender.retire(source), Err(error));
        assert_eq!(sender.release_retired(ticket), Err(error));
    }
    sender.install_config(active, config(2)).unwrap();
    sender.check_output(head, output, 11).unwrap();
    sender.finish_delivered(head, 11).unwrap();
    let (next, image) = sender.submit(active, 11).unwrap().unwrap();
    assert_eq!((next.sequence(), image), (1, 'c'));
    sender
        .check_output(next, ticket_au(next, false), 11)
        .unwrap();
    sender.finish_delivered(next, 11).unwrap();
    sender.offer(active, 12, 'd').unwrap();
}

#[test]
fn zero_session_cannot_bind_video_state() {
    let empty = VideoScope {
        session_id: [0; 16],
        ..scope(1)
    };
    assert_eq!(
        VideoSender::<()>::new(empty).unwrap_err(),
        VideoError::WrongSession
    );
    assert_eq!(
        VideoReceiver::new(empty).unwrap_err(),
        VideoError::WrongSession
    );
}

#[test]
fn clock_failure_keeps_tickets_until_ordered_quiesced_release() {
    let active = scope(1);
    let mut sender = VideoSender::new(active).unwrap();
    sender.install_config(active, config(1)).unwrap();
    sender.offer(active, 10, ()).unwrap();
    let (head, _) = sender.submit(active, 10).unwrap().unwrap();
    sender.offer(active, 11, ()).unwrap();
    let (tail, _) = sender.submit(active, 11).unwrap().unwrap();
    sender.offer(active, 12, ()).unwrap();
    assert_eq!(sender.release_retired(head), Err(VideoError::NotRetired));
    assert_eq!(
        sender.check_output(head, ticket_au(head, true), 10),
        Err(VideoError::Timestamp)
    );
    assert_eq!(sender.finish_delivered(head, 10), Err(VideoError::Retired));
    assert_eq!(sender.release_retired(tail), Err(VideoError::WrongSequence));
    assert_eq!(sender.advance(scope(2)), Err(VideoError::Outstanding));
    sender.release_retired(head).unwrap();
    assert_eq!(sender.release_retired(head), Err(VideoError::WrongSequence));
    assert_eq!(sender.advance(scope(2)), Err(VideoError::Outstanding));
    sender.release_retired(tail).unwrap();
    sender.advance(scope(2)).unwrap();
    assert!(sender.submit(scope(2), 12).unwrap().is_none());
}

fn avcc_of_size(size: usize) -> Vec<u8> {
    let mut bytes = vec![0x80; size];
    bytes[..4].copy_from_slice(&u32::try_from(size - 4).unwrap().to_be_bytes());
    bytes[4] = 0x65;
    bytes
}

#[test]
fn oversize_access_unit_is_rejected() {
    let bytes = avcc_of_size(MAX_AU_BYTES + 1);
    assert_eq!(
        AccessUnit::new(au_meta(1, 0, true), &bytes).err(),
        Some(VideoError::PayloadTooLarge)
    );
    let mut record = au(1, 0, true).prefix().to_vec();
    record[38..42].copy_from_slice(&u32::try_from(bytes.len()).unwrap().to_be_bytes());
    assert_eq!(Record::decode(&record), Err(VideoError::PayloadTooLarge));
}

#[test]
fn codec_tags_bind_the_picture_and_survive_restart() {
    use union_core::video::VideoCodec;
    let active = scope(1);
    let hevc = |generation| {
        CodecConfig::hevc(
            config_meta(generation),
            &[64, 1, 8],
            &[66, 1, 8],
            &[68, 1, 8],
        )
        .unwrap()
    };
    let c = hevc(1);
    let idr = AccessUnit::hevc(au_meta(1, 0, true), &[0, 0, 0, 3, 38, 1, 0xac]).unwrap();
    let config_bytes = [
        c.prefix().as_slice(),
        &[0, 3],
        c.vps().unwrap(),
        c.sps(),
        c.pps(),
    ]
    .concat();
    let frame = [idr.prefix().as_slice(), idr.avcc()].concat();
    assert_eq!(Record::decode(&config_bytes), Ok(Record::Config(c)));
    assert_eq!(Record::decode(&frame), Ok(Record::AccessUnit(idr)));
    for bytes in [&config_bytes, &frame] {
        for n in 0..bytes.len() {
            assert!(Record::decode(&bytes[..n]).is_err());
        }
        let mut avc = bytes.clone();
        avc[0] -= 2;
        assert!(Record::decode(&avc).is_err());
    }

    let mut receiver = VideoReceiver::new(active).unwrap();
    let mut sender = VideoSender::new(active).unwrap();
    receiver.install_config(active, c).unwrap();
    sender.install_config(active, c).unwrap();
    sender.offer(active, idr.meta().capture_us, ()).unwrap();
    let now = idr.meta().capture_us;
    let (ticket, ()) = sender.submit(active, now).unwrap().unwrap();
    let wrong = au(1, 0, true);
    assert_eq!(
        sender.check_output(ticket, wrong, now),
        Err(VideoError::WrongConfig)
    );
    assert_eq!(receiver.accept(active, wrong), Err(VideoError::WrongConfig));
    sender.check_output(ticket, idr, now).unwrap();
    sender.finish_delivered(ticket, now).unwrap();
    receiver.accept(active, idr).unwrap();
    sender.retire(active).unwrap();
    receiver.retire(active).unwrap();
    let next = scope(2);
    sender.advance(next).unwrap();
    receiver.advance(next).unwrap();
    assert_eq!(receiver.codec(), Some(VideoCodec::Hevc));
    assert_eq!(
        sender.install_config(next, config(2)),
        Err(VideoError::WrongConfig)
    );
    assert_eq!(
        receiver.install_config(next, config(2)),
        Err(VideoError::WrongConfig)
    );
    sender.install_config(next, hevc(2)).unwrap();
    receiver.install_config(next, hevc(2)).unwrap();
}

#[test]
fn late_generation_is_discarded() {
    let old = scope(1);
    let active = scope(2);
    let foreign = VideoScope {
        session_id: [2; 16],
        ..active
    };
    let mut receiver = VideoReceiver::new(old).unwrap();
    receiver.install_config(old, config(1)).unwrap();
    receiver.accept(old, au(1, 0, true)).unwrap();
    receiver.retire(old).unwrap();
    assert_eq!(receiver.advance(foreign), Err(VideoError::WrongSession));
    receiver.advance(active).unwrap();
    assert_eq!(receiver.retire(old), Err(VideoError::WrongGeneration));
    assert_eq!(receiver.retire(foreign), Err(VideoError::WrongSession));

    // Both records have successor metadata; it cannot rebind the source lane.
    let current_config = config(2);
    let current_au = au(2, 0, true);
    for (source, error) in [
        (old, VideoError::WrongGeneration),
        (foreign, VideoError::WrongSession),
    ] {
        assert_eq!(receiver.install_config(source, current_config), Err(error));
        assert_eq!(receiver.accept(source, current_au), Err(error));
    }
    assert_eq!(
        receiver.accept(active, current_au),
        Err(VideoError::WrongConfig)
    );
    assert_eq!(
        receiver.install_config(active, config(1)),
        Err(VideoError::WrongGeneration)
    );
    receiver.install_config(active, current_config).unwrap();
    let later_capture = AccessUnit::new(
        AuMeta {
            capture_us: current_au.meta().capture_us + 1,
            ..current_au.meta()
        },
        IDR,
    )
    .unwrap();
    assert_eq!(
        receiver.accept(old, later_capture),
        Err(VideoError::WrongGeneration)
    );
    assert_eq!(
        receiver.accept(foreign, later_capture),
        Err(VideoError::WrongSession)
    );
    assert_eq!(
        receiver.accept(active, au(1, 0, true)),
        Err(VideoError::WrongGeneration)
    );
    assert_eq!(
        receiver.accept(active, au(3, 0, true)),
        Err(VideoError::WrongGeneration)
    );
    receiver.accept(active, current_au).unwrap();
    receiver.accept(active, au(2, 1, false)).unwrap();
}

#[test]
fn congestion_restarts_with_idr() {
    let old = scope(7);
    let active = scope(8);
    let mut sender = VideoSender::new(old).unwrap();
    let mut receiver = VideoReceiver::new(old).unwrap();
    sender.install_config(old, config(7)).unwrap();
    sender.offer(old, 10, 'a').unwrap();
    let (a, _) = sender.submit(old, 10).unwrap().unwrap();
    sender.check_output(a, ticket_au(a, true), 10).unwrap();
    sender.offer(old, 11, 'b').unwrap();
    assert_eq!(sender.poll(old, 11, true), Ok(SendState::Draining));
    assert!(sender.submit(old, 11).unwrap().is_none());
    let deadline = 10 + FRAME_AGE_LIMIT_US;
    assert_eq!(sender.check_output(a, ticket_au(a, true), deadline), Ok(()));
    assert!(sender.submit(old, deadline).unwrap().is_none());
    assert_eq!(
        sender.check_output(a, ticket_au(a, true), deadline + 1),
        Err(VideoError::Retired)
    );
    assert_eq!(sender.poll(old, deadline + 1, true), Ok(SendState::Retired));
    assert!(sender.submit(old, deadline + 1).unwrap().is_none());
    assert_eq!(sender.advance(active), Err(VideoError::Outstanding));
    assert_eq!(
        sender.finish_delivered(a, deadline + 1),
        Err(VideoError::Retired)
    );
    sender.release_retired(a).unwrap();
    sender.advance(active).unwrap();
    assert!(sender.submit(active, deadline + 1).unwrap().is_none());
    sender.offer(active, deadline + 1, 'c').unwrap();
    let (c, _) = sender.submit(active, deadline + 1).unwrap().unwrap();
    assert_eq!((c.scope(), c.sequence()), (active, 0));
    assert_eq!(
        sender.finish_delivered(a, deadline + 1),
        Err(VideoError::WrongGeneration)
    );
    assert_eq!(
        sender.check_output(c, ticket_au(c, true), deadline + 1),
        Err(VideoError::WrongConfig)
    );
    sender.install_config(active, config(8)).unwrap();
    sender
        .check_output(c, ticket_au(c, true), deadline + 1)
        .unwrap();
    sender.finish_delivered(c, deadline + 1).unwrap();

    receiver.retire(old).unwrap();
    receiver.advance(active).unwrap();
    assert_eq!(
        receiver.accept(active, au(8, 0, true)),
        Err(VideoError::WrongConfig)
    );
    assert_eq!(
        receiver.install_config(active, config(7)),
        Err(VideoError::WrongGeneration)
    );
    receiver.install_config(active, config(8)).unwrap();
    assert_eq!(
        receiver.accept(active, au(8, 0, false)),
        Err(VideoError::NeedIdr)
    );
    receiver.accept(active, au(8, 0, true)).unwrap();
    receiver.accept(active, au(8, 1, false)).unwrap();
}

#[test]
fn video_records_have_stable_bytes_and_borrow_their_bodies() {
    let a = au(1, 2, true);
    let mut bytes = a.prefix().to_vec();
    bytes.extend_from_slice(a.avcc());
    assert_eq!(
        bytes,
        [
            2, // tag
            0, 0, 0, 0, 0, 0, 0, 1, // generation
            0, 0, 0, 0, 0, 0, 0, 2, // sequence
            0, 0, 0, 0, 0, 0, 0, 3, // config ID
            0, 0, 0, 0, 1, 2, 3, 4, // capture time
            0, 0, 5, 6, // duration
            1, // IDR
            0, 0, 0, 6, // payload length
            0, 0, 0, 2, 0x65, 0x80,
        ]
    );
    let decoded = Record::decode(&bytes).unwrap();
    assert_eq!(decoded, Record::AccessUnit(a));
    let Record::AccessUnit(decoded) = decoded else {
        unreachable!()
    };
    assert_eq!(decoded.avcc().as_ptr(), bytes[42..].as_ptr());

    let c = config(1);
    let mut bytes = c.prefix().to_vec();
    bytes.extend_from_slice(c.sps());
    bytes.extend_from_slice(c.pps());
    assert_eq!(
        bytes,
        [
            1, // tag
            0, 0, 0, 0, 0, 0, 0, 1, // generation
            0, 0, 0, 0, 0, 0, 0, 3, // config ID
            0x07, 0x80, 0x04, 0x38, // dimensions
            1, 1, // range/matrix
            0, 4, 0, 2, // lengths
            0x67, 0x64, 0, 0x28, 0x68, 0x80,
        ]
    );
    let decoded = Record::decode(&bytes).unwrap();
    assert_eq!(decoded, Record::Config(c));
    let Record::Config(decoded) = decoded else {
        unreachable!()
    };
    assert_eq!(decoded.sps().as_ptr(), bytes[27..].as_ptr());
    assert_eq!(decoded.pps().as_ptr(), bytes[31..].as_ptr());
}

#[test]
fn wire_lengths_tags_flags_and_color_are_closed() {
    let a = au(1, 0, false);
    let c = config(1);
    let mut frame = [a.prefix().as_slice(), a.avcc()].concat();
    let mut cfg = [c.prefix().as_slice(), c.sps(), c.pps()].concat();
    for bytes in [&mut frame, &mut cfg] {
        for n in 0..bytes.len() {
            assert_eq!(Record::decode(&bytes[..n]), Err(VideoError::Length));
        }
        bytes.push(0);
        assert_eq!(Record::decode(bytes), Err(VideoError::Length));
        bytes.pop();
    }
    frame[37] = 2;
    assert_eq!(Record::decode(&frame), Err(VideoError::UnsupportedFlags));
    frame[0] = 0;
    assert_eq!(Record::decode(&frame), Err(VideoError::UnsupportedRecord));
    cfg[21] = 0;
    assert_eq!(Record::decode(&cfg), Err(VideoError::UnsupportedColor));
    cfg[21] = 2;
    cfg[22] = 0;
    assert_eq!(Record::decode(&cfg), Err(VideoError::UnsupportedColor));
    cfg[22] = 2;
    let mut meta = c.meta();
    meta.range = ColorRange::Full;
    meta.matrix = ColorMatrix::Bt601;
    assert_eq!(
        Record::decode(&cfg),
        Ok(Record::Config(CodecConfig::new(meta, SPS, PPS).unwrap()))
    );
}

#[test]
fn exact_avcc_payload_ceiling_does_not_count_record_prefix() {
    let bytes = avcc_of_size(MAX_AU_BYTES);
    let a = AccessUnit::new(au_meta(1, 0, true), &bytes).unwrap();
    let record = [a.prefix().as_slice(), a.avcc()].concat();
    assert!(record.len() > MAX_AU_BYTES);
    assert_eq!(Record::decode(&record), Ok(Record::AccessUnit(a)));
}

#[test]
fn avcc_checks_nal_boundaries_headers_and_idr_consistency() {
    let key = au_meta(1, 0, true);
    assert_eq!(AccessUnit::new(key, &IDR[..3]), Err(VideoError::Length));
    assert_eq!(AccessUnit::new(key, &IDR[..5]), Err(VideoError::Length));
    assert_eq!(AccessUnit::new(key, &[0; 4]), Err(VideoError::InvalidNal));
    assert_eq!(
        AccessUnit::new(key, &[0, 0, 0, 1, 0x65]),
        Err(VideoError::InvalidNal)
    );
    assert_eq!(
        AccessUnit::new(key, &[0, 0, 0, 2, 0xe5, 0x80]),
        Err(VideoError::InvalidNal)
    );
    assert_eq!(
        AccessUnit::new(key, &[0, 0, 0, 2, 0x05, 0x80]),
        Err(VideoError::InvalidNal)
    );
    assert_eq!(
        AccessUnit::new(key, &[0, 0, 0, 2, 0x26, 0x80]),
        Err(VideoError::InvalidNal)
    );
    assert_eq!(
        AccessUnit::new(key, &[0, 0, 0, 2, 0x68, 0x80]),
        Err(VideoError::UnsupportedNal)
    );
    assert_eq!(
        AccessUnit::new(key, &[0, 0, 0, 2, 0x06, 0x80]),
        Err(VideoError::MissingPicture)
    );
    assert_eq!(AccessUnit::new(key, INTER), Err(VideoError::IdrMismatch));
    assert_eq!(
        AccessUnit::new(au_meta(1, 0, false), IDR),
        Err(VideoError::IdrMismatch)
    );
    assert_eq!(
        AccessUnit::new(key, &[IDR, INTER].concat()),
        Err(VideoError::IdrMismatch)
    );
    assert!(AccessUnit::new(key, &IDR.repeat(MAX_NALS)).is_ok());
    assert_eq!(
        AccessUnit::new(key, &IDR.repeat(MAX_NALS + 1)),
        Err(VideoError::TooManyNals)
    );
}

#[test]
fn annex_b_conversion_is_explicit_and_checks_both_sizes() {
    // Leading zeros, 3-/4-byte prefixes, escaped byte sequence and trailing zeros.
    let annex_b = [
        0, 0, 0, 0, 1, 9, 0xf0, 0, 0, 1, 0x65, 0, 0, 3, 1, 0x80, 0, 0,
    ];
    let avcc = annex_b_to_avcc(&annex_b, true).unwrap();
    assert_eq!(
        avcc,
        [0, 0, 0, 2, 9, 0xf0, 0, 0, 0, 6, 0x65, 0, 0, 3, 1, 0x80]
    );
    assert!(AccessUnit::new(au_meta(1, 0, true), &avcc).is_ok());
    assert_eq!(annex_b_to_avcc(IDR, true), Err(VideoError::AnnexBPrefix));
    assert_eq!(
        annex_b_to_avcc(&[0, 0, 1, 0, 0, 1, 0x65, 0x80], true),
        Err(VideoError::InvalidNal)
    );
    assert_eq!(
        annex_b_to_avcc(&[0, 0, 1, 0x65, 0x80, 0, 0, 1], true),
        Err(VideoError::InvalidNal)
    );
    assert_eq!(
        annex_b_to_avcc(&[0, 0, 1, 0x41, 0x80], true),
        Err(VideoError::IdrMismatch)
    );
    let mut max = avcc_of_size(MAX_AU_BYTES);
    max[..4].copy_from_slice(&[0, 0, 0, 1]);
    assert_eq!(annex_b_to_avcc(&max, true).unwrap().len(), MAX_AU_BYTES);
    max.remove(0);
    max.push(0x80); // input still fits; the four-byte AVCC length expands it
    assert_eq!(
        annex_b_to_avcc(&max, true),
        Err(VideoError::PayloadTooLarge)
    );
    max.push(0x80);
    assert_eq!(
        annex_b_to_avcc(&max, true),
        Err(VideoError::PayloadTooLarge)
    );
}

#[test]
fn config_checks_both_parameter_sets_and_dimensions() {
    let meta = config_meta(1);
    assert_eq!(
        CodecConfig::new(meta, &SPS[..3], PPS),
        Err(VideoError::InvalidNal)
    );
    assert_eq!(
        CodecConfig::new(meta, SPS, &[0x08, 0x80]),
        Err(VideoError::InvalidNal)
    );
    assert_eq!(
        CodecConfig::new(meta, SPS, SPS),
        Err(VideoError::UnsupportedNal)
    );
    let mut sps = SPS.to_vec();
    sps.resize(MAX_PARAMETER_SET_BYTES, 0x80);
    let mut pps = PPS.to_vec();
    pps.resize(MAX_PARAMETER_SET_BYTES, 0x80);
    let c = CodecConfig::new(meta, &sps, &pps).unwrap();
    assert_eq!(
        Record::decode(&[c.prefix().as_slice(), &sps, &pps].concat()),
        Ok(Record::Config(c))
    );
    sps.push(0x80);
    assert_eq!(
        CodecConfig::new(meta, &sps, PPS),
        Err(VideoError::PayloadTooLarge)
    );
    pps.push(0x80);
    assert_eq!(
        CodecConfig::new(meta, SPS, &pps),
        Err(VideoError::PayloadTooLarge)
    );
    for width in [0, 1919] {
        assert_eq!(
            CodecConfig::new(ConfigMeta { width, ..meta }, SPS, PPS),
            Err(VideoError::Dimensions)
        );
    }
}

#[test]
fn receiver_scope_config_sequence_and_host_timestamps_cannot_be_reset_by_data() {
    let active = scope(1);
    let mut receiver = VideoReceiver::new(active).unwrap();
    let wrong_control = VideoScope {
        control_generation: CONTROL + 1,
        ..active
    };
    let next = VideoScope {
        video_generation: 2,
        ..wrong_control
    };
    assert_eq!(receiver.advance(next), Err(VideoError::NotRetired));
    assert_eq!(
        receiver.install_config(wrong_control, config(1)),
        Err(VideoError::WrongControl)
    );
    receiver.install_config(active, config(1)).unwrap();
    let new_config = CodecConfig::new(
        ConfigMeta {
            config_id: CONFIG + 1,
            ..config_meta(1)
        },
        SPS,
        PPS,
    )
    .unwrap();
    assert_eq!(
        receiver.install_config(active, new_config),
        Err(VideoError::WrongConfig)
    );
    let wrong = AccessUnit::new(
        AuMeta {
            config_id: CONFIG + 1,
            ..au_meta(1, 0, true)
        },
        IDR,
    )
    .unwrap();
    assert_eq!(receiver.accept(active, wrong), Err(VideoError::WrongConfig));
    assert_eq!(
        receiver.accept(active, au(1, 1, true)),
        Err(VideoError::WrongSequence)
    );
    assert_eq!(
        receiver.accept(wrong_control, au(1, 0, true)),
        Err(VideoError::WrongControl)
    );
    receiver.accept(active, au(1, 0, true)).unwrap();
    assert_eq!(
        receiver.accept(active, au(1, 0, true)),
        Err(VideoError::WrongSequence)
    );
    let old = AccessUnit::new(
        AuMeta {
            capture_us: 0,
            ..au_meta(1, 1, true)
        },
        IDR,
    )
    .unwrap();
    assert_eq!(receiver.accept(active, old), Err(VideoError::Timestamp));
    // A real later IDR is an ordinary ordered frame, not a reset.
    receiver.accept(active, au(1, 1, true)).unwrap();
    receiver.accept(active, au(1, 2, false)).unwrap();
    receiver.retire(active).unwrap();
    assert_eq!(
        receiver.accept(active, au(1, 3, false)),
        Err(VideoError::Retired)
    );
    assert_eq!(receiver.advance(scope(3)), Err(VideoError::WrongGeneration));
    assert_eq!(
        receiver.advance(VideoScope {
            control_generation: CONTROL - 1,
            ..scope(2)
        }),
        Err(VideoError::WrongControl)
    );
    receiver.advance(next).unwrap();
    assert_eq!(
        receiver.install_config(active, config(2)),
        Err(VideoError::WrongControl)
    );
    receiver.install_config(next, config(2)).unwrap();
    receiver.accept(next, au(2, 0, true)).unwrap();
}

#[test]
fn generation_and_timestamps_fail_closed_at_their_edges() {
    let last = scope(u64::MAX);
    let mut receiver = VideoReceiver::new(last).unwrap();
    receiver.install_config(last, config(u64::MAX)).unwrap();
    receiver.retire(last).unwrap();
    assert_eq!(
        receiver.advance(scope(0)),
        Err(VideoError::GenerationExhausted)
    );
    assert_eq!(
        receiver.accept(last, au(u64::MAX, 0, true)),
        Err(VideoError::Retired)
    );

    let mut sender = VideoSender::<()>::new(last).unwrap();
    sender.retire(last).unwrap();
    assert_eq!(
        sender.advance(scope(0)),
        Err(VideoError::GenerationExhausted)
    );
    assert_eq!(sender.offer(last, 0, ()), Err(VideoError::Retired));

    let meta = AuMeta {
        capture_us: u64::MAX - 1,
        duration_us: 1,
        ..au_meta(1, 0, true)
    };
    assert!(AccessUnit::new(meta, IDR).is_ok());
    assert_eq!(
        AccessUnit::new(
            AuMeta {
                capture_us: u64::MAX,
                ..meta
            },
            IDR
        ),
        Err(VideoError::Timestamp)
    );
    assert_eq!(
        AccessUnit::new(
            AuMeta {
                duration_us: 0,
                ..meta
            },
            IDR
        ),
        Err(VideoError::Timestamp)
    );
}

#[test]
fn clock_is_local_and_checked_on_submit_and_completion() {
    let active = scope(1);
    let mut sender = VideoSender::new(active).unwrap();
    sender.install_config(active, config(1)).unwrap();
    let first = u64::MAX - FRAME_AGE_LIMIT_US;
    sender.offer(active, first, 'a').unwrap();
    let (a, _) = sender.submit(active, first).unwrap().unwrap();
    assert_eq!(sender.poll(active, u64::MAX, true), Ok(SendState::Draining));
    sender
        .check_output(a, ticket_au(a, true), u64::MAX)
        .unwrap();
    assert_eq!(
        sender.finish_delivered(a, u64::MAX),
        Ok(SendState::Draining)
    );
    assert_eq!(sender.poll(active, u64::MAX, false), Ok(SendState::Running));
    assert_eq!(
        sender.submit(active, u64::MAX - 1),
        Err(VideoError::Timestamp)
    );
    sender.advance(scope(2)).unwrap();
    assert_eq!(
        sender.poll(scope(2), u64::MAX - 1, false),
        Err(VideoError::Timestamp)
    );

    let mut sender = VideoSender::new(active).unwrap();
    sender.offer(active, 11, 'b').unwrap();
    assert_eq!(sender.submit(active, 10), Err(VideoError::Timestamp));
    assert_eq!(sender.poll(active, 11, false), Ok(SendState::Retired));

    let mut sender = VideoSender::new(active).unwrap();
    sender.install_config(active, config(1)).unwrap();
    sender.offer(active, 0, 'c').unwrap();
    let (c, _) = sender.submit(active, 0).unwrap().unwrap();
    sender.check_output(c, ticket_au(c, true), 0).unwrap();
    sender.offer(active, 1, 'd').unwrap();
    assert_eq!(
        sender.finish_delivered(c, FRAME_AGE_LIMIT_US + 1),
        Err(VideoError::Retired)
    );
    sender.release_retired(c).unwrap();
    sender.advance(scope(2)).unwrap();
    assert!(
        sender
            .submit(scope(2), FRAME_AGE_LIMIT_US + 1)
            .unwrap()
            .is_none()
    );
}
