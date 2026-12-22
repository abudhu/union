use union_core::lease::{Key, MouseButton};
use union_core::wire::{
    CAP_BULK, CAP_INPUT, CAP_VIDEO, ClipboardFormat, Control, DragPhase, Header, Kind,
    MAX_CLIPBOARD_TEXT_BYTES, MAX_CONTROL_BODY, MAX_OFFER_FILE_BYTES, WireError, decode_control,
    encode_control,
};
const SESSION: [u8; 16] = [7; 16];

#[test]
fn deterministic_hostile_bytes_are_bounded_and_do_not_panic() {
    let mut seed = 0x5eed_u64;
    for len in 1..=MAX_CONTROL_BODY {
        for _ in 0..64 {
            let mut body = [0; MAX_CONTROL_BODY];
            for byte in &mut body[..len] {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                *byte = (seed >> 32) as u8;
            }
            if let Ok(message) = decode(&body[..len]) {
                let mut out = [0; MAX_CONTROL_BODY];
                let encoded = encode_control(&message, &mut out).unwrap();
                assert_eq!(decode(encoded), Ok(message));
            }
            let mut header = [0; 24];
            for byte in &mut header {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                *byte = (seed >> 32) as u8;
            }
            let _ = Header::decode(&header);
        }
    }
}

fn decode(body: &[u8]) -> Result<Control, WireError> {
    let h = Header::new(Kind::Control, 9, 0, body.len() as u32)?;
    decode_control(&h, body)
}
fn messages() -> [Control; 9] {
    [
        Control::Hello {
            version: 1,
            capabilities: CAP_VIDEO | CAP_INPUT,
        },
        Control::Heartbeat {
            session: SESSION,
            lease_id: 1,
        },
        Control::Acquire {
            session: SESSION,
            request_id: 2,
        },
        Control::AcquireAck {
            session: SESSION,
            request_id: 2,
            lease_id: 1,
        },
        Control::Release {
            session: SESSION,
            lease_id: 1,
        },
        Control::Key {
            session: SESSION,
            lease_id: 1,
            key: Key {
                scan: u16::MAX,
                extended: true,
            },
            pressed: true,
        },
        Control::Button {
            session: SESSION,
            lease_id: 1,
            button: MouseButton::X2,
            pressed: false,
        },
        Control::Pointer {
            session: SESSION,
            lease_id: u64::MAX,
            x: i32::MIN,
            y: i32::MAX,
        },
        Control::Pause { session: SESSION },
    ]
}

#[test]
fn stamped_paste_is_bounded_and_never_unscoped() {
    use union_core::wire::PasteStamp;
    let mut out = [0; MAX_CONTROL_BODY];
    let max = u64::MAX;
    for (source, target, id, lease_id) in [
        (max, max, max, max),
        (0, 1, 1, 1),
        (1, 0, 1, 1),
        (1, 1, 0, 1),
        (1, 1, 1, 0),
    ] {
        let message = Control::Paste {
            session: SESSION,
            lease_id,
            stamp: PasteStamp { source, target, id },
        };
        let encoded = encode_control(&message, &mut out);
        if id == max {
            assert_eq!(decode(encoded.unwrap()), Ok(message));
        } else {
            assert_eq!(encoded, Err(WireError::InvalidControl));
        }
    }
}

#[test]
fn closed_control_subset_roundtrips_with_fixed_buffers() {
    for message in messages() {
        let mut out = [0; MAX_CONTROL_BODY];
        let body = encode_control(&message, &mut out).unwrap();
        assert!(!body.is_empty() && body.len() <= MAX_CONTROL_BODY);
        assert_eq!(decode(body), Ok(message));
    }
}

#[test]
fn control_golden_bytes_pin_variant_and_field_order() {
    let mut out = [0; MAX_CONTROL_BODY];
    assert_eq!(encode_control(&messages()[0], &mut out).unwrap(), [0, 1, 3]);
    let mut expected = vec![8];
    expected.extend_from_slice(&SESSION);
    assert_eq!(encode_control(&messages()[8], &mut out).unwrap(), expected);
    let message = Control::Key {
        session: SESSION,
        lease_id: 1,
        key: Key {
            scan: 29,
            extended: true,
        },
        pressed: false,
    };
    let mut expected = vec![5];
    expected.extend_from_slice(&SESSION);
    expected.extend([1, 29, 1, 0]);
    assert_eq!(encode_control(&message, &mut out).unwrap(), expected);
}

#[test]
fn lab_text_and_wheel_have_exact_tags_and_bounded_payloads() {
    let text = |scalar| Control::Text {
        session: SESSION,
        lease_id: 1,
        scalar,
    };
    let wheel = |dx, dy| Control::Wheel {
        session: SESSION,
        lease_id: 1,
        dx,
        dy,
    };
    let mut out = [0; MAX_CONTROL_BODY];
    for (message, tag, tail) in [
        (text(0x10000), 19, [0x80, 0x80, 4]),
        (wheel(-120, 1), 20, [0xef, 1, 2]),
    ] {
        let bytes = [&[tag][..], &SESSION, &[1], &tail].concat();
        assert_eq!(encode_control(&message, &mut out).unwrap(), bytes);
        assert_eq!(decode(&bytes), Ok(message));
        assert!(decode(&bytes[..bytes.len() - 1]).is_err());
    }
    for message in [text(32), text(0x10ffff), wheel(12000, -12000), wheel(0, 1)] {
        assert_eq!(
            decode(encode_control(&message, &mut out).unwrap()),
            Ok(message)
        );
    }
    for message in [
        text(0),
        text(10),
        text(0x7f),
        text(0x9f),
        text(0xd800),
        text(0x110000),
        wheel(0, 0),
        wheel(12001, 0),
        wheel(0, -12001),
        wheel(i32::MIN, i32::MAX),
    ] {
        assert_eq!(
            encode_control(&message, &mut out),
            Err(WireError::InvalidControl)
        );
        let unchecked = postcard::to_slice(&message, &mut out).unwrap();
        assert_eq!(decode(unchecked), Err(WireError::InvalidControl));
    }
}

#[test]
fn desktop_pause_receipt_has_its_own_tag_and_requires_a_real_lease() {
    use union_core::wire::InputReceipt;
    let mut out = [0; MAX_CONTROL_BODY];
    let message = |lease| Control::InputReceipt {
        session: SESSION,
        receipt: InputReceipt::DesktopPaused(lease, 91),
    };
    let mut frame = vec![18];
    frame.extend_from_slice(&SESSION);
    frame.extend([2, 42, 91]);
    assert_eq!(encode_control(&message(42), &mut out).unwrap(), frame);
    assert_eq!(decode(&frame), Ok(message(42)));
    frame[18] = 0;
    assert_eq!(decode(&frame), Err(WireError::InvalidControl));
    assert_eq!(
        encode_control(&message(0), &mut out),
        Err(WireError::InvalidControl)
    );
    let idle = Control::InputReceipt {
        session: SESSION,
        receipt: InputReceipt::DesktopUnavailable(91),
    };
    frame.remove(18);
    frame[17] = 3;
    assert_eq!(encode_control(&idle, &mut out).unwrap(), frame);
    assert_eq!(decode(&frame), Ok(idle));
}

fn b2_golden() -> [(Control, Vec<u8>); 8] {
    let instance = [5; 16];
    let session_body = |tag, tail: &[u8]| [&[tag][..], &SESSION, tail].concat();
    [
        (
            Control::Open {
                version: 1,
                instance,
                capabilities: CAP_VIDEO | CAP_BULK,
            },
            [&[9, 1][..], &instance, &[5]].concat(),
        ),
        (
            Control::Welcome {
                version: 1,
                instance,
                session: SESSION,
                capabilities: CAP_VIDEO,
            },
            [&[10, 1][..], &instance, &SESSION, &[1]].concat(),
        ),
        (
            Control::CancelAcquire {
                session: SESSION,
                request_id: 129,
            },
            session_body(11, &[0x81, 1]),
        ),
        (
            Control::ClipboardOffer {
                session: SESSION,
                offer_id: 7,
                format: ClipboardFormat::Files,
                bytes: 42,
            },
            session_body(12, &[7, 1, 42]),
        ),
        (
            Control::ClipboardAck {
                session: SESSION,
                offer_id: 7,
                accepted: false,
            },
            session_body(13, &[7, 0]),
        ),
        (
            Control::TransferAuthorize {
                session: SESSION,
                offer_id: 7,
                ticket_id: 9,
            },
            session_body(14, &[7, 9]),
        ),
        (
            Control::DragState {
                session: SESSION,
                ticket_id: 9,
                phase: DragPhase::Ready,
            },
            session_body(15, &[9, 1]),
        ),
        (
            Control::GenerationChanged {
                session: SESSION,
                generation: 129,
            },
            session_body(16, &[0x81, 1]),
        ),
    ]
}

#[test]
fn b2_control_golden_and_exact_lengths() {
    let mut out = [0; MAX_CONTROL_BODY];
    for (message, mut expected) in b2_golden() {
        assert_eq!(encode_control(&message, &mut out).unwrap(), expected);
        assert_eq!(decode(&expected), Ok(message));
        for len in 1..expected.len() {
            assert!(decode(&expected[..len]).is_err());
        }
        expected.push(0);
        assert_eq!(decode(&expected), Err(WireError::TrailingControlBytes));
    }
}

#[test]
fn b2_control_rejects_bad_shapes_on_send_and_receive() {
    let id = [1; 16];
    let mut out = [0; MAX_CONTROL_BODY];
    let offer = |session, offer_id, format, bytes| Control::ClipboardOffer {
        session,
        offer_id,
        format,
        bytes,
    };
    let invalid = WireError::InvalidControl;
    for (message, error) in [
        (
            Control::Open {
                version: 2,
                instance: id,
                capabilities: 0,
            },
            WireError::UnsupportedVersion,
        ),
        (
            Control::Welcome {
                version: 2,
                instance: id,
                session: SESSION,
                capabilities: 0,
            },
            WireError::UnsupportedVersion,
        ),
        (
            Control::Open {
                version: 1,
                instance: [0; 16],
                capabilities: 0,
            },
            invalid,
        ),
        (
            Control::Open {
                version: 1,
                instance: id,
                capabilities: 8,
            },
            invalid,
        ),
        (
            Control::Welcome {
                version: 1,
                instance: id,
                session: [0; 16],
                capabilities: 0,
            },
            invalid,
        ),
        (
            Control::Welcome {
                version: 1,
                instance: id,
                session: SESSION,
                capabilities: 8,
            },
            invalid,
        ),
        (
            Control::CancelAcquire {
                session: SESSION,
                request_id: 0,
            },
            invalid,
        ),
        (offer([0; 16], 1, ClipboardFormat::Files, 1), invalid),
        (offer(SESSION, 0, ClipboardFormat::Files, 1), invalid),
        (offer(SESSION, 1, ClipboardFormat::Utf8, 0), invalid),
        (
            offer(
                SESSION,
                1,
                ClipboardFormat::Utf8,
                MAX_CLIPBOARD_TEXT_BYTES + 1,
            ),
            invalid,
        ),
        (
            offer(SESSION, 1, ClipboardFormat::Files, MAX_OFFER_FILE_BYTES + 1),
            invalid,
        ),
        (
            Control::ClipboardAck {
                session: SESSION,
                offer_id: 0,
                accepted: true,
            },
            invalid,
        ),
        (
            Control::TransferAuthorize {
                session: SESSION,
                offer_id: 0,
                ticket_id: 9,
            },
            invalid,
        ),
        (
            Control::TransferAuthorize {
                session: SESSION,
                offer_id: 7,
                ticket_id: 0,
            },
            invalid,
        ),
        (
            Control::DragState {
                session: SESSION,
                ticket_id: 0,
                phase: DragPhase::Cancelled,
            },
            invalid,
        ),
        (
            Control::GenerationChanged {
                session: SESSION,
                generation: 0,
            },
            invalid,
        ),
    ] {
        assert_eq!(
            encode_control(&message, &mut out),
            Err(error),
            "{message:?}"
        );
        let unchecked = postcard::to_slice(&message, &mut out).unwrap();
        assert_eq!(decode(unchecked), Err(error), "{message:?}");
    }
    for (format, bytes) in [
        (ClipboardFormat::Utf8, MAX_CLIPBOARD_TEXT_BYTES),
        (ClipboardFormat::Files, MAX_OFFER_FILE_BYTES),
    ] {
        let offer = offer(SESSION, u64::MAX, format, bytes);
        let body = encode_control(&offer, &mut out).unwrap();
        assert_eq!(decode(body), Ok(offer));
    }
    for (entry, field, bad_tag) in [(3, 18, 2), (6, 18, 4)] {
        let mut bytes = b2_golden()[entry].1.clone();
        bytes[field] = bad_tag;
        assert_eq!(decode(&bytes), Err(WireError::MalformedControl));
    }
}

#[test]
fn malformed_extra_and_attacker_length_bodies_are_rejected() {
    assert_eq!(decode(&[]), Err(WireError::EmptyPayload));
    for bytes in [
        &[255][..],
        &[17][..],
        &[0, 128][..],
        &[0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255][..],
    ] {
        assert_eq!(decode(bytes), Err(WireError::MalformedControl));
    }
    let mut out = [0; MAX_CONTROL_BODY];
    for message in messages() {
        let body = encode_control(&message, &mut out).unwrap().to_vec();
        for len in 1..body.len() {
            assert!(decode(&body[..len]).is_err());
        }
        let mut extra = body;
        extra.push(0);
        assert_eq!(decode(&extra), Err(WireError::TrailingControlBytes));
    }
    assert_eq!(
        decode(&[255; MAX_CONTROL_BODY + 1]),
        Err(WireError::PayloadTooLarge)
    );
    let mut bad_button = vec![6];
    bad_button.extend(SESSION);
    bad_button.extend([1, 5, 0]);
    assert_eq!(decode(&bad_button), Err(WireError::MalformedControl));
    let mut bad_bool = vec![5];
    bad_bool.extend(SESSION);
    bad_bool.extend([1, 29, 2, 0]);
    assert_eq!(decode(&bad_bool), Err(WireError::MalformedControl));
}

#[test]
fn semantic_limits_apply_to_send_and_receive() {
    let mut out = [0; MAX_CONTROL_BODY];
    for message in [
        Control::Hello {
            version: 1,
            capabilities: 4,
        },
        Control::Heartbeat {
            session: SESSION,
            lease_id: 0,
        },
        Control::Pause { session: [0; 16] },
        Control::Acquire {
            session: SESSION,
            request_id: 0,
        },
        Control::AcquireAck {
            session: SESSION,
            request_id: 1,
            lease_id: 0,
        },
    ] {
        assert_eq!(
            encode_control(&message, &mut out),
            Err(WireError::InvalidControl)
        );
        let unchecked = postcard::to_slice(&message, &mut out).unwrap();
        assert_eq!(decode(unchecked), Err(WireError::InvalidControl));
    }
    assert_eq!(decode(&[0, 1, 4]), Err(WireError::InvalidControl));
    assert_eq!(
        encode_control(
            &Control::Hello {
                version: 2,
                capabilities: 0
            },
            &mut out
        ),
        Err(WireError::UnsupportedVersion)
    );
    assert_eq!(decode(&[0, 2, 0]), Err(WireError::UnsupportedVersion));
    assert_eq!(
        encode_control(&messages()[0], &mut [0; 2]),
        Err(WireError::BufferTooSmall)
    );
}

#[test]
fn header_is_revalidated_and_must_match_body() {
    let body = [0, 1, 3];
    let mut h = Header::new(Kind::File, 0, 0, 3).unwrap();
    assert_eq!(decode_control(&h, &body), Err(WireError::WrongKind));
    h.kind = Kind::Control;
    h.payload_len = 2;
    assert_eq!(decode_control(&h, &body), Err(WireError::LengthMismatch));
    h.payload_len = 3;
    h.version = 2;
    assert_eq!(
        decode_control(&h, &body),
        Err(WireError::UnsupportedVersion)
    );
}
