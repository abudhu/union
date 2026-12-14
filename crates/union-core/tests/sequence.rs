use union_core::wire::{Header, Kind, ReceiveOrder, SendSequence, WireError};

#[test]
fn send_sequence_exhaustion_never_wraps() {
    let mut seq = SendSequence::new(0);
    assert_eq!(seq.reserve(), Ok(0));
    assert_eq!(seq.reserve(), Ok(1));
    let mut seq = SendSequence::new(u64::MAX - 1);
    assert_eq!(seq.reserve(), Ok(u64::MAX - 1));
    assert_eq!(seq.reserve(), Ok(u64::MAX));
    assert_eq!(seq.reserve(), Err(WireError::SequenceExhausted));
    assert_eq!(seq.reserve(), Err(WireError::SequenceExhausted));
}

#[test]
fn stale_sequence_and_wrong_generation_or_stream_kind_are_rejected() {
    let mut rx = ReceiveOrder::new(Kind::Control, 9);
    let h = Header::new(Kind::Control, 9, 2, 1).unwrap();
    assert_eq!(rx.accept(&h), Ok(()));
    assert_eq!(rx.accept(&h), Err(WireError::StaleSequence));
    let mut next = h;
    next.sequence = 3;
    for generation in [8, 10] {
        next.generation = generation;
        assert_eq!(rx.accept(&next), Err(WireError::WrongGeneration));
    }
    next.generation = 9;
    next.kind = Kind::Video;
    assert_eq!(rx.accept(&next), Err(WireError::WrongKind));
    next.kind = Kind::Control;
    next.payload_len = 0;
    assert_eq!(rx.accept(&next), Err(WireError::EmptyPayload));
    next.payload_len = 1;
    assert_eq!(rx.accept(&next), Ok(()));
    next.sequence = 0;
    assert_eq!(rx.accept(&next), Err(WireError::StaleSequence));
}

#[test]
fn final_receive_sequence_does_not_accept_wraparound() {
    let mut rx = ReceiveOrder::new(Kind::Video, 7);
    assert_eq!(
        rx.accept(&Header::new(Kind::Video, 7, u64::MAX, 1).unwrap()),
        Ok(())
    );
    assert_eq!(
        rx.accept(&Header::new(Kind::Video, 7, 0, 1).unwrap()),
        Err(WireError::StaleSequence)
    );
    let mut fresh = ReceiveOrder::new(Kind::Video, 8);
    assert_eq!(
        fresh.accept(&Header::new(Kind::Video, 8, 0, 1).unwrap()),
        Ok(())
    );
}
