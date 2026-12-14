use union_core::lease::{Key, MouseButton};
use union_core::wire::{
    CAP_INPUT, CAP_VIDEO, Control, Header, Kind, MAX_CONTROL_BODY, WireError, decode_control,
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
fn malformed_extra_and_attacker_length_bodies_are_rejected() {
    assert_eq!(decode(&[]), Err(WireError::EmptyPayload));
    for bytes in [
        &[255][..],
        &[9][..],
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
