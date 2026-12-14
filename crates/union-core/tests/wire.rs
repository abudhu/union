use union_core::wire::{HEADER_LEN, Header, Kind, WireError};

#[test]
fn header_golden_bytes_are_big_endian_and_exactly_24_bytes() {
    assert_eq!(HEADER_LEN, 24);
    let h = Header::new(
        Kind::Video,
        0x0102030405060708,
        0x1112131415161718,
        0x00010203,
    )
    .unwrap();
    let golden = [
        0, 1, 0, 2, 1, 2, 3, 4, 5, 6, 7, 8, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0, 1,
        2, 3,
    ];
    assert_eq!(h.encode().unwrap(), golden);
    assert_eq!(Header::decode(&golden), Ok(h));
}

#[test]
fn fixed_parser_rejects_short_long_and_unknown_fields() {
    let bytes = Header::new(Kind::Control, 0, 0, 1)
        .unwrap()
        .encode()
        .unwrap();
    for len in 0..24 {
        assert_eq!(Header::decode(&bytes[..len]), Err(WireError::HeaderLength));
    }
    let mut long = bytes.to_vec();
    long.push(0);
    assert_eq!(Header::decode(&long), Err(WireError::HeaderLength));
    let mut bad = bytes;
    bad[1] = 2;
    assert_eq!(Header::decode(&bad), Err(WireError::UnsupportedVersion));
    for kind in [0_u16, 5, u16::MAX] {
        let mut bad = bytes;
        bad[2..4].copy_from_slice(&kind.to_be_bytes());
        assert_eq!(Header::decode(&bad), Err(WireError::UnknownKind));
    }
}

#[test]
fn payload_caps_and_empty_policy_apply_on_send_and_receive() {
    for (kind, max) in [
        (Kind::Control, 65536),
        (Kind::File, 65536),
        (Kind::Audio, 65536),
        (Kind::Video, 4194304),
    ] {
        let h = Header::new(kind, 1, 0, max).unwrap();
        assert_eq!(Header::decode(&h.encode().unwrap()), Ok(h));
        assert_eq!(
            Header::new(kind, 1, 0, max + 1),
            Err(WireError::PayloadTooLarge)
        );
        assert_eq!(Header::new(kind, 1, 0, 0), Err(WireError::EmptyPayload));
        let mut forged = h;
        forged.payload_len = max + 1;
        assert_eq!(forged.encode(), Err(WireError::PayloadTooLarge));
        let mut raw = h.encode().unwrap();
        raw[20..24].copy_from_slice(&(max + 1).to_be_bytes());
        assert_eq!(Header::decode(&raw), Err(WireError::PayloadTooLarge));
        raw[20..24].copy_from_slice(&0_u32.to_be_bytes());
        assert_eq!(Header::decode(&raw), Err(WireError::EmptyPayload));
        raw[20..24].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(Header::decode(&raw), Err(WireError::PayloadTooLarge));
    }
    let mut h = Header::new(Kind::File, 0, 0, 1).unwrap();
    h.version = 0;
    assert_eq!(h.validate(), Err(WireError::UnsupportedVersion));
    assert_eq!(h.encode(), Err(WireError::UnsupportedVersion));
}
