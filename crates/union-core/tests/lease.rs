use union_core::lease::{HeldInput, Key, LEASE_TIMEOUT_MS, Lease, LeaseError, MouseButton};

const K: HeldInput = HeldInput::Key(Key {
    scan: 0x1d,
    extended: true,
});
const B: HeldInput = HeldInput::Button(MouseButton::Left);

#[test]
fn ledger_membership_supports_native_release_filtering() {
    let mut lease = Lease::new(1, 0).unwrap();
    assert!(!lease.is_held(K));
    lease.press(1, 1, K).unwrap();
    assert!(lease.is_held(K));
    assert!(!lease.is_held(B));
    assert_eq!(lease.release(1, 2, K), Ok(true));
    assert!(!lease.is_held(K));
    lease.press(1, 3, B).unwrap();
    assert!(lease.is_held(B));
    assert_eq!(lease.release_all(), vec![B]);
    assert!(!lease.is_held(B));
}

#[test]
fn exact_deadline_and_missed_timer_cannot_admit_input() {
    assert_eq!(LEASE_TIMEOUT_MS, 1000);
    let mut lease = Lease::new(1, 10).unwrap();
    assert_eq!(lease.press(1, 10, K), Ok(true));
    assert_eq!(lease.validate(1, 1009), Ok(()));
    assert_eq!(lease.press(1, 1010, B), Err(LeaseError::Expired));
    assert_eq!(lease.expire(1010), vec![K]);
    assert!(lease.expire(1011).is_empty());
    assert_eq!(lease.press(1, 1011, B), Err(LeaseError::Dead));
}

#[test]
fn failed_heartbeat_preserves_cleanup_and_cannot_revive() {
    let mut lease = Lease::new(4, 0).unwrap();
    lease.press(4, 1, K).unwrap();
    assert_eq!(lease.heartbeat(4, 1000), Err(LeaseError::Expired));
    assert_eq!(lease.heartbeat(4, 1001), Err(LeaseError::Dead));
    assert_eq!(lease.release_all(), vec![K]);
    assert!(lease.release_all().is_empty());
}

#[test]
fn live_renewal_and_stale_id_are_independent() {
    let mut lease = Lease::new(7, 50).unwrap();
    lease.press(7, 51, K).unwrap();
    assert_eq!(lease.heartbeat(6, 999999), Err(LeaseError::WrongId));
    assert_eq!(lease.press(6, 52, B), Err(LeaseError::WrongId));
    assert_eq!(lease.release(6, 52, K), Err(LeaseError::WrongId));
    assert_eq!(lease.heartbeat(7, 1000), Ok(()));
    assert!(lease.expire(1050).is_empty());
    assert!(lease.expire(1999).is_empty());
    assert_eq!(lease.expire(2000), vec![K]);
}

#[test]
fn duplicate_presses_and_releases_are_idempotent() {
    let mut lease = Lease::new(1, 0).unwrap();
    assert_eq!(lease.press(1, 1, K), Ok(true));
    assert_eq!(lease.press(1, 2, K), Ok(false));
    assert_eq!(lease.press(1, 3, B), Ok(true));
    assert_eq!(lease.release(1, 4, K), Ok(true));
    assert_eq!(lease.release(1, 5, K), Ok(false));
    assert_eq!(lease.release(1, 6, B), Ok(true));
    assert_eq!(lease.release(1, 7, B), Ok(false));
    assert!(lease.expire(1000).is_empty());
}

#[test]
fn typed_extended_keys_and_buttons_are_distinct_and_drained_once() {
    let plain = HeldInput::Key(Key {
        scan: 0x1d,
        extended: false,
    });
    let right = HeldInput::Button(MouseButton::Right);
    let mut lease = Lease::new(1, 0).unwrap();
    for input in [K, plain, B, right] {
        assert_eq!(lease.press(1, 0, input), Ok(true));
    }
    let mut all = lease.release_all();
    all.sort();
    let mut expected = vec![K, plain, B, right];
    expected.sort();
    assert_eq!(all, expected);
    assert!(lease.release_all().is_empty());
    assert_eq!(lease.press(1, 1, K), Err(LeaseError::Dead));
    let mut next = Lease::new(2, 1).unwrap();
    assert_eq!(next.press(1, 1, K), Err(LeaseError::WrongId));
    assert_eq!(next.press(2, 1, K), Ok(true));
    assert_eq!(next.release_all(), vec![K]);
}

#[test]
fn time_regression_and_overflow_fail_closed_without_losing_releases() {
    assert!(matches!(
        Lease::new(1, u64::MAX - 999),
        Err(LeaseError::TimeOverflow)
    ));
    let mut lease = Lease::new(1, 100).unwrap();
    lease.press(1, 200, K).unwrap();
    assert_eq!(lease.heartbeat(1, 199), Err(LeaseError::ClockRegressed));
    assert_eq!(lease.expire(200), vec![K]);
    assert_eq!(lease.validate(1, 201), Err(LeaseError::Dead));
    let mut lease = Lease::new(2, u64::MAX - 1000).unwrap();
    lease.press(2, u64::MAX - 1000, K).unwrap();
    assert_eq!(
        lease.heartbeat(2, u64::MAX - 999),
        Err(LeaseError::TimeOverflow)
    );
    assert_eq!(lease.release_all(), vec![K]);
    let mut lease = Lease::new(3, 100).unwrap();
    lease.press(3, 100, B).unwrap();
    assert_eq!(lease.expire(99), vec![B]);
    assert!(lease.expire(1100).is_empty());
}

#[test]
fn expired_release_does_not_discard_required_native_cleanup() {
    let mut lease = Lease::new(1, 0).unwrap();
    lease.press(1, 0, K).unwrap();
    assert_eq!(lease.release(1, 1000, K), Err(LeaseError::Expired));
    assert_eq!(lease.expire(1000), vec![K]);
}
