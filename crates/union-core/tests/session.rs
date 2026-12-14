use union_core::lease::{HeldInput, Key, LeaseError, MouseButton};
use union_core::session::{
    ClientOpening, ClientSession, ClientUpdate, GenerationChange, HostAction, HostSession,
    InputEvent, PendingAcquire, SessionError, SessionToken,
};
use union_core::wire::{
    CAP_BULK, CAP_INPUT, CAP_VIDEO, Control, Header, Kind, WireError, encode_control,
};

const HOST: [u8; 16] = [1; 16];
const CLIENT: [u8; 16] = [2; 16];
const SID: [u8; 16] = [3; 16];
const OTHER: [u8; 16] = [4; 16];

fn frame(generation: u64, sequence: u64, body: Control) -> Header {
    let mut buffer = [0; 64];
    let len = encode_control(&body, &mut buffer).unwrap().len();
    Header::new(Kind::Control, generation, sequence, len as u32).unwrap()
}

fn open(instance: [u8; 16], capabilities: u32) -> Control {
    Control::Open {
        version: 1,
        instance,
        capabilities,
    }
}

fn welcome(instance: [u8; 16], session: [u8; 16], capabilities: u32) -> Control {
    Control::Welcome {
        version: 1,
        instance,
        session,
        capabilities,
    }
}

#[test]
fn host_admission_validates_version_instance_capability_and_opening_header() {
    let mut host = HostSession::new(HOST, CLIENT, CAP_VIDEO | CAP_INPUT).unwrap();
    let body = open(CLIENT, CAP_INPUT | CAP_BULK);
    let header = frame(0, 0, body);
    for (body, expected) in [
        (
            Control::Open {
                version: 2,
                instance: CLIENT,
                capabilities: CAP_INPUT,
            },
            SessionError::Wire(WireError::UnsupportedVersion),
        ),
        (open(OTHER, CAP_INPUT), SessionError::WrongInstance),
        (
            open(CLIENT, 8),
            SessionError::Wire(WireError::InvalidControl),
        ),
        (
            Control::Hello {
                version: 1,
                capabilities: CAP_INPUT,
            },
            SessionError::WrongDirection,
        ),
    ] {
        assert_eq!(host.admit(&header, body, SID).unwrap_err(), expected);
    }
    let mut wrong = header;
    wrong.generation = 1;
    assert_eq!(
        host.admit(&wrong, body, SID).unwrap_err(),
        SessionError::Wire(WireError::WrongGeneration)
    );
    wrong.generation = 0;
    wrong.sequence = 1;
    assert_eq!(
        host.admit(&wrong, body, SID).unwrap_err(),
        SessionError::Wire(WireError::StaleSequence)
    );
    wrong.sequence = 0;
    wrong.version = 2;
    assert_eq!(
        host.admit(&wrong, body, SID).unwrap_err(),
        SessionError::Wire(WireError::UnsupportedVersion)
    );
    assert_eq!(
        host.admit(&header, body, [0; 16]).unwrap_err(),
        SessionError::Wire(WireError::InvalidControl)
    );
    let admitted = host.admit(&header, body, SID).unwrap();
    assert_eq!(admitted.welcome, welcome(HOST, SID, CAP_INPUT));
    let info = host.info(admitted.token).unwrap();
    assert_eq!(
        (info.session, info.generation, info.capabilities),
        (SID, 1, CAP_INPUT)
    );
}

#[test]
fn client_accepts_only_expected_host_and_offered_capabilities() {
    let opening = || ClientOpening::new(CLIENT, HOST, CAP_INPUT).unwrap();
    assert_eq!(opening().open(), open(CLIENT, CAP_INPUT));
    let reply = welcome(HOST, SID, CAP_INPUT);
    let header = frame(1, 0, reply);
    for (body, expected) in [
        (welcome(OTHER, SID, CAP_INPUT), SessionError::WrongInstance),
        (
            welcome(HOST, SID, CAP_INPUT | CAP_VIDEO),
            SessionError::CapabilityDenied,
        ),
        (
            welcome(HOST, [0; 16], CAP_INPUT),
            SessionError::Wire(WireError::InvalidControl),
        ),
        (open(HOST, CAP_INPUT), SessionError::WrongDirection),
    ] {
        assert_eq!(opening().accept(&header, body).unwrap_err(), expected);
    }
    assert_eq!(
        opening().accept(&frame(2, 0, reply), reply).unwrap_err(),
        SessionError::Wire(WireError::WrongGeneration)
    );
    assert_eq!(
        opening().accept(&header, reply).unwrap().info().session,
        SID
    );
}

#[test]
fn second_admission_and_delayed_close_do_not_change_owner() {
    let mut host = HostSession::new(HOST, CLIENT, CAP_INPUT).unwrap();
    let body = open(CLIENT, CAP_INPUT);
    let h = frame(0, 0, body);
    let first = host.admit(&h, body, SID).unwrap().token;
    assert_eq!(
        host.admit(&h, body, OTHER).unwrap_err(),
        SessionError::AlreadyAdmitted
    );
    assert_eq!(host.info(first).unwrap().session, SID);
    assert!(host.disconnect(first).unwrap().is_empty());
    assert_eq!(host.disconnect(first), Err(SessionError::InvalidToken));
    let second = host.admit(&h, body, OTHER).unwrap().token;
    assert_eq!(host.disconnect(first), Err(SessionError::InvalidToken));
    assert_eq!(host.info(second).unwrap().session, OTHER);
    assert_eq!(
        host.admit(&h, body, SID).unwrap_err(),
        SessionError::AlreadyAdmitted
    );
    assert!(host.disconnect(second).unwrap().is_empty());
}

fn client(caps: u32) -> ClientSession {
    let reply = welcome(HOST, SID, caps);
    ClientOpening::new(CLIENT, HOST, caps)
        .unwrap()
        .accept(&frame(1, 0, reply), reply)
        .unwrap()
}

fn ack(session: [u8; 16], request_id: u64, lease_id: u64) -> Control {
    Control::AcquireAck {
        session,
        request_id,
        lease_id,
    }
}

fn request(session: [u8; 16], request_id: u64) -> Control {
    Control::Acquire {
        session,
        request_id,
    }
}

#[test]
fn client_ignores_late_ack_after_leave_suspend_and_later_focus_request() {
    let mut client = client(CAP_INPUT);
    assert_eq!(client.enter_focus(), Ok(request(SID, 1)));
    assert_eq!(client.enter_focus(), Err(SessionError::InputBusy));
    assert_eq!(
        client.leave_focus(),
        Some(Control::CancelAcquire {
            session: SID,
            request_id: 1
        })
    );
    let late = ack(SID, 1, 1);
    assert_eq!(
        client.receive(&frame(1, 1, late), late),
        Ok(ClientUpdate::Ignored)
    );
    assert_eq!(client.lease_id(), None);

    assert_eq!(client.enter_focus(), Ok(request(SID, 2)));
    assert_eq!(
        client.receive(&frame(1, 2, late), late),
        Ok(ClientUpdate::Ignored)
    );
    let current = ack(SID, 2, 2);
    assert_eq!(
        client.receive(&frame(1, 3, current), current),
        Ok(ClientUpdate::Acquired)
    );
    assert_eq!(client.lease_id(), Some(2));
    // Suspending uses the same local revocation as leaving focus.
    assert_eq!(
        client.leave_focus(),
        Some(Control::Release {
            session: SID,
            lease_id: 2
        })
    );
    assert_eq!(
        client.receive(&frame(1, 4, current), current),
        Ok(ClientUpdate::Ignored)
    );
    assert_eq!(client.lease_id(), None);
    assert_eq!(client.enter_focus(), Ok(request(SID, 3)));
    let reused_lease = ack(SID, 3, 2);
    assert_eq!(
        client.receive(&frame(1, 5, reused_lease), reused_lease),
        Ok(ClientUpdate::Ignored)
    );
    assert_eq!(client.lease_id(), None);
}

#[test]
fn client_lease_watermark_retires_a_late_ack_without_granting_focus() {
    let mut client = client(CAP_INPUT);
    assert_eq!(client.enter_focus(), Ok(request(SID, 1)));
    assert!(client.leave_focus().is_some());
    let late = ack(SID, 1, 5);
    assert_eq!(
        client.receive(&frame(1, 1, late), late),
        Ok(ClientUpdate::Ignored)
    );
    assert_eq!(client.lease_id(), None);

    assert_eq!(client.enter_focus(), Ok(request(SID, 2)));
    let reused = ack(SID, 2, 5);
    assert_eq!(
        client.receive(&frame(1, 2, reused), reused),
        Ok(ClientUpdate::Ignored)
    );
    assert_eq!(client.lease_id(), None);
    let fresh = ack(SID, 2, 6);
    assert_eq!(
        client.receive(&frame(1, 3, fresh), fresh),
        Ok(ClientUpdate::Acquired)
    );
    assert_eq!(client.lease_id(), Some(6));
}

#[test]
fn client_lease_watermark_survives_generation_and_ignores_out_of_scope_acks() {
    let mut client = client(CAP_INPUT);
    assert_eq!(client.enter_focus(), Ok(request(SID, 1)));
    assert!(client.leave_focus().is_some());
    let late = ack(SID, 1, 5);
    assert_eq!(
        client.receive(&frame(1, 1, late), late),
        Ok(ClientUpdate::Ignored)
    );
    let bump = Control::GenerationChanged {
        session: SID,
        generation: 2,
    };
    assert_eq!(
        client.receive(&frame(1, 2, bump), bump),
        Ok(ClientUpdate::GenerationChanged)
    );
    assert_eq!(client.enter_focus(), Ok(request(SID, 2)));

    // Neither a never-issued request nor one issued in a prior generation
    // may retire a lease ID, even with an otherwise valid current header.
    for (seq, unrelated) in [(0, ack(SID, 3, 100)), (1, ack(SID, 1, 100))] {
        assert_eq!(
            client.receive(&frame(2, seq, unrelated), unrelated),
            Ok(ClientUpdate::Ignored)
        );
    }
    let too_high = ack(SID, 2, 100);
    let foreign = ack(OTHER, 2, 100);
    let wrong_direction = request(SID, 2);
    let mut wrong_kind = frame(2, 2, too_high);
    wrong_kind.kind = Kind::File;
    for (header, body, expected) in [
        (frame(2, 2, foreign), foreign, SessionError::WrongSession),
        (
            frame(2, 2, wrong_direction),
            wrong_direction,
            SessionError::WrongDirection,
        ),
        (
            wrong_kind,
            too_high,
            SessionError::Wire(WireError::WrongKind),
        ),
        (
            frame(1, 3, too_high),
            too_high,
            SessionError::Wire(WireError::WrongGeneration),
        ),
        (
            frame(2, 1, too_high),
            too_high,
            SessionError::Wire(WireError::StaleSequence),
        ),
    ] {
        assert_eq!(client.receive(&header, body), Err(expected));
    }
    let reused = ack(SID, 2, 5);
    assert_eq!(
        client.receive(&frame(2, 2, reused), reused),
        Ok(ClientUpdate::Ignored)
    );
    assert_eq!(client.lease_id(), None);
    let fresh = ack(SID, 2, 6);
    assert_eq!(
        client.receive(&frame(2, 3, fresh), fresh),
        Ok(ClientUpdate::Acquired)
    );
    assert_eq!(client.lease_id(), Some(6));
}

#[test]
fn client_checks_direction_capability_session_generation_and_order() {
    let mut denied = client(CAP_VIDEO);
    let valid = ack(SID, 1, 1);
    assert_eq!(denied.enter_focus(), Err(SessionError::CapabilityDenied));
    assert_eq!(
        denied.receive(&frame(1, 1, valid), valid),
        Err(SessionError::CapabilityDenied)
    );
    let mut client = client(CAP_INPUT);
    assert_eq!(client.enter_focus(), Ok(request(SID, 1)));
    for (generation, sequence, body, expected) in [
        (1, 1, request(SID, 1), SessionError::WrongDirection),
        (1, 1, ack(OTHER, 1, 1), SessionError::WrongSession),
        (0, 1, valid, SessionError::Wire(WireError::WrongGeneration)),
        (2, 1, valid, SessionError::Wire(WireError::WrongGeneration)),
        (1, 0, valid, SessionError::Wire(WireError::StaleSequence)),
    ] {
        assert_eq!(
            client.receive(&frame(generation, sequence, body), body),
            Err(expected)
        );
        assert_eq!(client.lease_id(), None);
    }
    let wrong_successor = Control::GenerationChanged {
        session: SID,
        generation: 3,
    };
    assert_eq!(
        client.receive(&frame(1, 1, wrong_successor), wrong_successor),
        Err(SessionError::Wire(WireError::WrongGeneration))
    );
    let bump = Control::GenerationChanged {
        session: SID,
        generation: 2,
    };
    assert_eq!(
        client.receive(&frame(1, 1, bump), bump),
        Ok(ClientUpdate::GenerationChanged)
    );
    assert_eq!(client.info().generation, 2);
    assert_eq!(client.enter_focus(), Ok(request(SID, 2)));
    assert_eq!(
        client.receive(&frame(1, 2, valid), valid),
        Err(SessionError::Wire(WireError::WrongGeneration))
    );
    let current = ack(SID, 2, 2);
    assert_eq!(
        client.receive(&frame(2, 0, current), current),
        Ok(ClientUpdate::Acquired)
    );
    assert_eq!(
        client.receive(&frame(2, 0, current), current),
        Err(SessionError::Wire(WireError::StaleSequence))
    );
}

fn admitted(caps: u32) -> (HostSession, SessionToken) {
    let mut host = HostSession::new(HOST, CLIENT, caps).unwrap();
    let open = open(CLIENT, CAP_INPUT | CAP_VIDEO | CAP_BULK);
    let admitted = host.admit(&frame(0, 0, open), open, SID).unwrap();
    (host, admitted.token)
}

fn dispatch(
    host: &mut HostSession,
    token: SessionToken,
    generation: u64,
    seq: u64,
    body: Control,
    now: u64,
) -> Result<HostAction<'_>, SessionError> {
    host.receive(token, &frame(generation, seq, body), body, now)
}

fn pending(
    host: &mut HostSession,
    token: SessionToken,
    generation: u64,
    seq: u64,
    id: u64,
) -> PendingAcquire {
    pending_at(host, token, generation, seq, id, 0)
}

fn pending_at(
    host: &mut HostSession,
    token: SessionToken,
    generation: u64,
    seq: u64,
    id: u64,
    now: u64,
) -> PendingAcquire {
    let HostAction::Acquire(pending) =
        dispatch(host, token, generation, seq, request(SID, id), now).unwrap()
    else {
        panic!("expected pending acquire")
    };
    pending
}

const KEY: Key = Key {
    scan: 29,
    extended: false,
};
const HELD_KEY: HeldInput = HeldInput::Key(KEY);
fn key(id: u64, pressed: bool) -> Control {
    Control::Key {
        session: SID,
        lease_id: id,
        key: KEY,
        pressed,
    }
}
fn heartbeat(session: [u8; 16], lease_id: u64) -> Control {
    Control::Heartbeat { session, lease_id }
}
fn release(session: [u8; 16], lease_id: u64) -> Control {
    Control::Release { session, lease_id }
}
fn record_hold(
    host: &mut HostSession,
    token: SessionToken,
    generation: u64,
    seq: u64,
    id: u64,
    now: u64,
) {
    let HostAction::Input(permit) =
        dispatch(host, token, generation, seq, key(id, true), now).unwrap()
    else {
        panic!("expected input permit")
    };
    assert_eq!(permit.event(), InputEvent::Down(HELD_KEY));
    permit.record_injected().unwrap(); // Synthetic completion; no native call.
}

#[test]
fn host_clock_rejects_regressed_grant_without_minting_a_lease() {
    let (mut host, token) = admitted(CAP_INPUT);
    let first = pending_at(&mut host, token, 1, 0, 1, 100);
    assert_eq!(
        host.grant(first, 99),
        Err(SessionError::Lease(LeaseError::ClockRegressed))
    );
    assert_eq!(host.grant(first, 100), Err(SessionError::WrongRequest));
    assert_eq!(
        dispatch(&mut host, token, 1, 1, request(SID, 1), 200).unwrap_err(),
        SessionError::StaleRequest
    );
    let second = pending_at(&mut host, token, 1, 2, 2, 100);
    assert_eq!(
        dispatch(&mut host, token, 1, 3, request(SID, 3), 99).unwrap_err(),
        SessionError::Lease(LeaseError::ClockRegressed)
    );
    assert_eq!(host.grant(second, 100), Err(SessionError::WrongRequest));
    let fresh = pending_at(&mut host, token, 1, 4, 4, 100);
    assert_eq!(host.grant(fresh, 100), Ok(ack(SID, 4, 1)));
}

#[test]
fn host_clock_survives_release_and_generation_advance() {
    let (mut host, token) = admitted(CAP_INPUT);
    let first = pending_at(&mut host, token, 1, 0, 1, 100);
    assert_eq!(host.grant(first, 100), Ok(ack(SID, 1, 1)));
    record_hold(&mut host, token, 1, 1, 1, 110);
    assert!(matches!(
        dispatch(&mut host, token, 1, 2, release(SID, 1), 120).unwrap(),
        HostAction::Cleanup(ups) if ups == [HELD_KEY]
    ));
    assert_eq!(host.grant(first, 200), Err(SessionError::WrongRequest));
    assert_eq!(
        dispatch(&mut host, token, 1, 3, request(SID, 2), 119).unwrap_err(),
        SessionError::Lease(LeaseError::ClockRegressed)
    );
    let second = pending_at(&mut host, token, 1, 4, 3, 120);
    assert_eq!(host.grant(second, 120), Ok(ack(SID, 3, 2)));
    record_hold(&mut host, token, 1, 5, 2, 130);
    assert!(matches!(
        host.advance_generation(token).unwrap(),
        GenerationChange::Advanced { cleanup, .. } if cleanup == [HELD_KEY]
    ));
    assert_eq!(
        dispatch(&mut host, token, 2, 0, request(SID, 4), 129).unwrap_err(),
        SessionError::Lease(LeaseError::ClockRegressed)
    );
    let third = pending_at(&mut host, token, 2, 1, 5, 130);
    assert_eq!(host.grant(third, 130), Ok(ack(SID, 5, 3)));
}

#[test]
fn host_clock_watchdog_observes_idle_and_pending_and_transfers_cleanup_once() {
    let (mut host, token) = admitted(CAP_INPUT);
    assert!(host.watchdog(token, 100).unwrap().is_empty());
    assert_eq!(
        dispatch(&mut host, token, 1, 0, request(SID, 1), 99).unwrap_err(),
        SessionError::Lease(LeaseError::ClockRegressed)
    );
    let first = pending_at(&mut host, token, 1, 1, 2, 100);
    assert!(host.watchdog(token, 120).unwrap().is_empty());
    assert_eq!(
        host.grant(first, 119),
        Err(SessionError::Lease(LeaseError::ClockRegressed))
    );
    let second = pending_at(&mut host, token, 1, 2, 3, 120);
    assert!(host.watchdog(token, 119).unwrap().is_empty());
    assert_eq!(host.grant(second, 120), Err(SessionError::WrongRequest));
    let fresh = pending_at(&mut host, token, 1, 3, 4, 120);
    assert_eq!(host.grant(fresh, 120), Ok(ack(SID, 4, 1)));
    record_hold(&mut host, token, 1, 4, 1, 121);
    assert_eq!(host.watchdog(token, 120).unwrap(), [HELD_KEY]);
    assert!(host.watchdog(token, 120).unwrap().is_empty());
    assert_eq!(
        dispatch(&mut host, token, 1, 5, request(SID, 5), 120).unwrap_err(),
        SessionError::Lease(LeaseError::ClockRegressed)
    );
    let fresh = pending_at(&mut host, token, 1, 6, 6, 121);
    assert_eq!(host.grant(fresh, 121), Ok(ack(SID, 6, 2)));
}

#[test]
fn host_clock_regressed_current_release_leaves_cleanup_for_watchdog() {
    let (mut host, token) = admitted(CAP_INPUT);
    let p = pending_at(&mut host, token, 1, 0, 1, 100);
    assert_eq!(host.grant(p, 100), Ok(ack(SID, 1, 1)));
    record_hold(&mut host, token, 1, 1, 1, 102);
    assert_eq!(
        dispatch(&mut host, token, 1, 2, release(SID, 1), 101).unwrap_err(),
        SessionError::Lease(LeaseError::ClockRegressed)
    );
    assert_eq!(
        dispatch(&mut host, token, 1, 3, heartbeat(SID, 1), 102).unwrap_err(),
        SessionError::Lease(LeaseError::Dead)
    );
    assert_eq!(host.watchdog(token, 102).unwrap(), [HELD_KEY]);
    assert!(host.watchdog(token, 102).unwrap().is_empty());
}

#[test]
fn host_fences_mutations_by_direction_capability_session_generation_sequence_and_lease() {
    let (mut denied, denied_token) = admitted(CAP_VIDEO);
    assert_eq!(
        dispatch(&mut denied, denied_token, 1, 0, request(SID, 1), 0).unwrap_err(),
        SessionError::CapabilityDenied
    );
    let (mut host, token) = admitted(CAP_INPUT | CAP_BULK);
    let p = pending(&mut host, token, 1, 0, 1);
    assert_eq!(host.grant(p, 0), Ok(ack(SID, 1, 1)));
    record_hold(&mut host, token, 1, 1, 1, 1);
    for (generation, seq, body, now, expected) in [
        (
            1,
            1,
            release(SID, 1),
            0,
            SessionError::Wire(WireError::StaleSequence),
        ),
        (
            0,
            2,
            release(SID, 1),
            200,
            SessionError::Wire(WireError::WrongGeneration),
        ),
        (
            2,
            2,
            Control::Pause { session: SID },
            200,
            SessionError::Wire(WireError::WrongGeneration),
        ),
        (1, 2, release(OTHER, 1), 200, SessionError::WrongSession),
        (
            1,
            2,
            Control::Pause { session: OTHER },
            200,
            SessionError::WrongSession,
        ),
        (1, 2, ack(SID, 1, 2), 200, SessionError::WrongDirection),
        (
            1,
            2,
            Control::GenerationChanged {
                session: SID,
                generation: 2,
            },
            200,
            SessionError::WrongDirection,
        ),
        (
            1,
            2,
            release(SID, 2),
            200,
            SessionError::Lease(LeaseError::WrongId),
        ),
        (
            1,
            3,
            Control::CancelAcquire {
                session: SID,
                request_id: 2,
            },
            200,
            SessionError::WrongRequest,
        ),
        (1, 4, request(SID, 2), 200, SessionError::InputBusy),
    ] {
        assert_eq!(
            dispatch(&mut host, token, generation, seq, body, now).unwrap_err(),
            expected
        );
    }
    assert!(
        matches!(dispatch(&mut host, token, 1, 5, release(SID, 1), 3).unwrap(), HostAction::Cleanup(ups) if ups == [HELD_KEY])
    );
    let fresh = pending_at(&mut host, token, 1, 6, 3, 3);
    assert_eq!(host.grant(fresh, 3), Ok(ack(SID, 3, 2)));
}

#[test]
fn host_cancel_covers_both_sides_of_the_grant_race_and_only_its_request() {
    let (mut host, token) = admitted(CAP_INPUT);
    let mut client = client(CAP_INPUT);
    assert_eq!(client.enter_focus(), Ok(request(SID, 1)));
    let first = pending(&mut host, token, 1, 0, 1);
    let cancel = client.leave_focus().unwrap();
    assert!(
        matches!(dispatch(&mut host, token, 1, 1, cancel, 0).unwrap(), HostAction::Cleanup(ups) if ups.is_empty())
    );
    assert_eq!(host.grant(first, 0), Err(SessionError::WrongRequest));
    assert_eq!(
        dispatch(&mut host, token, 1, 2, request(SID, 1), 0).unwrap_err(),
        SessionError::StaleRequest
    );

    assert_eq!(client.enter_focus(), Ok(request(SID, 2)));
    let second = pending(&mut host, token, 1, 3, 2);
    let late = host.grant(second, 0).unwrap();
    record_hold(&mut host, token, 1, 4, 1, 1);
    assert_eq!(
        dispatch(&mut host, token, 1, 5, cancel, 1).unwrap_err(),
        SessionError::WrongRequest
    );
    let cancel = client.leave_focus().unwrap();
    assert_eq!(
        client.receive(&frame(1, 1, late), late),
        Ok(ClientUpdate::Ignored)
    );
    assert!(
        matches!(dispatch(&mut host, token, 1, 6, cancel, 0).unwrap(), HostAction::Cleanup(ups) if ups == [HELD_KEY])
    );
    assert_eq!(
        dispatch(&mut host, token, 1, 7, heartbeat(SID, 1), 1).unwrap_err(),
        SessionError::NoLease
    );
    assert!(host.disconnect(token).unwrap().is_empty());
}

#[test]
fn host_renewal_is_only_by_live_exact_heartbeat_and_cleanup_is_once() {
    let (mut host, token) = admitted(CAP_INPUT);
    let p = pending(&mut host, token, 1, 0, 1);
    assert_eq!(host.grant(p, 0), Ok(ack(SID, 1, 1)));
    record_hold(&mut host, token, 1, 1, 1, 100);
    assert!(matches!(
        dispatch(&mut host, token, 1, 2, heartbeat(SID, 1), 500).unwrap(),
        HostAction::None
    ));
    assert!(host.watchdog(token, 1000).unwrap().is_empty());
    assert_eq!(
        dispatch(&mut host, token, 1, 3, heartbeat(OTHER, 1), 1200).unwrap_err(),
        SessionError::WrongSession
    );
    assert_eq!(
        dispatch(&mut host, token, 1, 3, heartbeat(SID, 2), 1200).unwrap_err(),
        SessionError::Lease(LeaseError::WrongId)
    );
    assert_eq!(
        dispatch(&mut host, token, 1, 3, heartbeat(SID, 1), 1300).unwrap_err(),
        SessionError::Wire(WireError::StaleSequence)
    );
    let pointer = Control::Pointer {
        session: SID,
        lease_id: 1,
        x: -4,
        y: 7,
    };
    assert!(
        matches!(dispatch(&mut host, token, 1, 4, pointer, 1499).unwrap(), HostAction::Input(p) if p.event() == InputEvent::Pointer { x: -4, y: 7 })
    );
    assert_eq!(
        dispatch(&mut host, token, 1, 5, heartbeat(SID, 1), 1500).unwrap_err(),
        SessionError::Lease(LeaseError::Expired)
    );
    assert_eq!(host.watchdog(token, 1500).unwrap(), [HELD_KEY]);
    assert!(host.watchdog(token, 1501).unwrap().is_empty());
    let p = pending_at(&mut host, token, 1, 6, 2, 1501);
    assert_eq!(host.grant(p, 1501), Ok(ack(SID, 2, 2)));
    record_hold(&mut host, token, 1, 7, 2, 1501);
    assert_eq!(host.disconnect(token).unwrap(), [HELD_KEY]);
    assert_eq!(host.disconnect(token), Err(SessionError::InvalidToken));
}

#[test]
fn host_records_only_successful_native_completion_and_filters_unheld_ups() {
    let (mut host, token) = admitted(CAP_INPUT);
    let p = pending(&mut host, token, 1, 0, 1);
    assert!(host.grant(p, 0).is_ok());
    assert!(matches!(
        dispatch(&mut host, token, 1, 1, key(1, true), 1).unwrap(),
        HostAction::Input(_)
    ));
    assert!(matches!(
        dispatch(&mut host, token, 1, 2, key(1, false), 1).unwrap(),
        HostAction::None
    ));
    record_hold(&mut host, token, 1, 3, 1, 2);
    let HostAction::Input(up) = dispatch(&mut host, token, 1, 4, key(1, false), 3).unwrap() else {
        panic!("expected known up")
    };
    assert_eq!(up.event(), InputEvent::Up(HELD_KEY));
    up.record_injected().unwrap();
    let button = Control::Button {
        session: SID,
        lease_id: 1,
        pressed: true,
        button: MouseButton::X1,
    };
    let HostAction::Input(down) = dispatch(&mut host, token, 1, 5, button, 3).unwrap() else {
        panic!("expected button")
    };
    down.record_injected().unwrap();
    assert_eq!(
        host.disconnect(token).unwrap(),
        [HeldInput::Button(MouseButton::X1)]
    );
}

#[test]
fn host_generation_changes_retire_pending_requests_and_active_input() {
    let (mut host, token) = admitted(CAP_INPUT);
    let first = pending(&mut host, token, 1, 0, 1);
    let replaced = pending(&mut host, token, 1, 1, 2);
    assert_eq!(host.grant(first, 0), Err(SessionError::WrongRequest));
    let mut client = client(CAP_INPUT);
    assert_eq!(client.enter_focus(), Ok(request(SID, 1)));
    let GenerationChange::Advanced {
        previous,
        notice,
        cleanup,
    } = host.advance_generation(token).unwrap()
    else {
        panic!("expected advance")
    };
    assert_eq!(previous, 1);
    assert_eq!(host.info(token).unwrap().generation, 2);
    assert!(cleanup.is_empty());
    assert_eq!(
        client.receive(&frame(previous, 1, notice), notice),
        Ok(ClientUpdate::GenerationChanged)
    );
    assert_eq!(
        host.grant(replaced, 200),
        Err(SessionError::Wire(WireError::WrongGeneration))
    );
    assert_eq!(
        dispatch(&mut host, token, 1, 2, request(SID, 3), 0).unwrap_err(),
        SessionError::Wire(WireError::WrongGeneration)
    );
    assert_eq!(
        dispatch(&mut host, token, 2, 0, request(SID, 2), 0).unwrap_err(),
        SessionError::StaleRequest
    );
    let active = pending(&mut host, token, 2, 1, 3);
    assert_eq!(host.grant(active, 0), Ok(ack(SID, 3, 1)));
    record_hold(&mut host, token, 2, 2, 1, 1);
    let GenerationChange::Advanced {
        previous,
        notice,
        cleanup,
    } = host.advance_generation(token).unwrap()
    else {
        panic!("expected advance")
    };
    assert_eq!(previous, 2);
    assert_eq!(
        notice,
        Control::GenerationChanged {
            session: SID,
            generation: 3
        }
    );
    assert_eq!(cleanup, [HELD_KEY]);
    assert_eq!(
        dispatch(&mut host, token, 3, 0, heartbeat(SID, 1), 2).unwrap_err(),
        SessionError::NoLease
    );
    assert!(host.disconnect(token).unwrap().is_empty());
}

#[test]
fn stale_connection_tokens_and_old_wire_ids_cannot_pause_the_rejoined_owner() {
    let (mut host, first) = admitted(CAP_INPUT);
    assert!(host.disconnect(first).unwrap().is_empty());
    let open = open(CLIENT, CAP_INPUT);
    let second = host.admit(&frame(0, 0, open), open, OTHER).unwrap().token;
    let HostAction::Acquire(first_request) =
        dispatch(&mut host, second, 1, 0, request(OTHER, 1), 0).unwrap()
    else {
        panic!("expected acquire")
    };
    assert_eq!(host.grant(first_request, 0), Ok(ack(OTHER, 1, 1)));
    let down = Control::Key {
        session: OTHER,
        lease_id: 1,
        key: KEY,
        pressed: true,
    };
    let HostAction::Input(permit) = dispatch(&mut host, second, 1, 1, down, 1).unwrap() else {
        panic!("expected input")
    };
    permit.record_injected().unwrap();
    assert_eq!(
        host.admit(&frame(0, 0, open), open, SID).unwrap_err(),
        SessionError::AlreadyAdmitted
    );
    let pause = Control::Pause { session: OTHER };
    assert_eq!(
        dispatch(&mut host, first, 1, 2, pause, 200).unwrap_err(),
        SessionError::InvalidToken
    );
    assert_eq!(host.watchdog(first, 200), Err(SessionError::InvalidToken));
    assert_eq!(host.disconnect(first), Err(SessionError::InvalidToken));
    assert_eq!(
        host.advance_generation(first).unwrap_err(),
        SessionError::InvalidToken
    );
    assert_eq!(
        dispatch(&mut host, second, 1, 2, release(SID, 1), 2).unwrap_err(),
        SessionError::WrongSession
    );
    assert!(
        matches!(dispatch(&mut host, second, 1, 2, pause, 2).unwrap(), HostAction::Cleanup(ups) if ups == [HELD_KEY])
    );
    let HostAction::Acquire(fresh) =
        dispatch(&mut host, second, 1, 3, request(OTHER, 2), 2).unwrap()
    else {
        panic!("expected acquire")
    };
    assert_eq!(host.grant(fresh, 2), Ok(ack(OTHER, 2, 2)));
    assert!(host.disconnect(second).unwrap().is_empty());
}

#[test]
fn bulk_capability_does_not_authorize_clipboard_transfer_or_drag_metadata() {
    let (mut host, token) = admitted(CAP_BULK);
    let mut client = client(CAP_BULK);
    for metadata in [
        Control::ClipboardOffer {
            session: SID,
            offer_id: 1,
            format: union_core::wire::ClipboardFormat::Utf8,
            bytes: 42,
        },
        Control::ClipboardAck {
            session: SID,
            offer_id: 1,
            accepted: true,
        },
        Control::TransferAuthorize {
            session: SID,
            offer_id: 1,
            ticket_id: 1,
        },
        Control::DragState {
            session: SID,
            ticket_id: 1,
            phase: union_core::wire::DragPhase::Ready,
        },
    ] {
        assert_eq!(
            dispatch(&mut host, token, 1, 1, metadata, 0).unwrap_err(),
            SessionError::DeferredControl
        );
        assert_eq!(
            client.receive(&frame(1, 1, metadata), metadata),
            Err(SessionError::DeferredControl)
        );
        let mut wrong = frame(1, 1, metadata);
        wrong.kind = Kind::File;
        assert_eq!(
            host.receive(token, &wrong, metadata, 0).unwrap_err(),
            SessionError::Wire(WireError::WrongKind)
        );
        assert_eq!(
            client.receive(&wrong, metadata),
            Err(SessionError::Wire(WireError::WrongKind))
        );
    }
}
