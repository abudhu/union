use union_core::focus::{
    CleanupHandoff, FocusMode, FocusPolicy, Gesture, LeaveHandoff, LiveSession, LocalFocus,
    LocalFocusEpisode,
};
use union_core::lease::{HeldInput, Key, MouseButton};
use union_core::session::{
    ClientOpening, ClientSession, ClientUpdate, HANDSHAKE_SEQUENCE, HostAction, HostSession,
    INITIAL_GENERATION, InputEvent, OPEN_GENERATION, SessionToken,
};
use union_core::wire::{
    CAP_INPUT, CAP_VIDEO, Control, Header, Kind, MAX_CONTROL_BODY, encode_control,
};

const HOST: [u8; 16] = [1; 16];
const CLIENT: [u8; 16] = [2; 16];
const SESSION: [u8; 16] = [3; 16];
const OWNED: LocalFocus = LocalFocus {
    inside_video: true,
    owned_episode: Some(LocalFocusEpisode(1)),
    native_drag: false,
};

fn frame(generation: u64, sequence: u64, body: Control) -> Header {
    let mut buffer = [0; MAX_CONTROL_BODY];
    let len = encode_control(&body, &mut buffer).unwrap().len();
    Header::new(Kind::Control, generation, sequence, len as u32).unwrap()
}

struct Pair {
    host: HostSession,
    token: SessionToken,
    client: ClientSession,
}

impl Pair {
    fn new(capabilities: u32) -> Self {
        let mut host = HostSession::new(HOST, CLIENT, capabilities).unwrap();
        let opening = ClientOpening::new(CLIENT, HOST, CAP_VIDEO | CAP_INPUT).unwrap();
        let open = opening.open();
        let admission = host
            .admit(
                &frame(OPEN_GENERATION, HANDSHAKE_SEQUENCE, open),
                open,
                SESSION,
            )
            .unwrap();
        let welcome = admission.welcome;
        let client = opening
            .accept(
                &frame(INITIAL_GENERATION, HANDSHAKE_SEQUENCE, welcome),
                welcome,
            )
            .unwrap();
        Self {
            host,
            token: admission.token,
            client,
        }
    }

    fn live(&self) -> Option<LiveSession> {
        Some(LiveSession {
            info: self.client.info(),
            acknowledged_lease: self.client.lease_id().is_some(),
        })
    }

    fn deliver_to_host(&mut self, sequence: u64, body: Control) -> HostAction<'_> {
        self.host
            .receive(
                self.token,
                &frame(self.client.info().generation, sequence, body),
                body,
                sequence,
            )
            .unwrap()
    }

    fn grant(&mut self, sequence: u64, acquire: Control) -> Control {
        let HostAction::Acquire(pending) = self.deliver_to_host(sequence, acquire) else {
            panic!("expected the host to accept this acquire");
        };
        self.host.grant(pending, sequence).unwrap()
    }

    fn apply_ack(&mut self, sequence: u64, ack: Control) -> ClientUpdate {
        self.client
            .receive(&frame(self.client.info().generation, sequence, ack), ack)
            .unwrap()
    }
}

#[test]
fn leave_before_ack_cancels_the_granted_request_and_never_resumes() {
    let mut pair = Pair::new(CAP_VIDEO | CAP_INPUT);
    let mut policy = FocusPolicy::new(FocusMode::default(), false);
    assert!(policy.gesture(Gesture::HoverEnter, pair.live(), OWNED));
    let acquire = pair.client.enter_focus().unwrap();
    let Control::Acquire {
        session,
        request_id,
    } = acquire
    else {
        panic!("local acquire effect must start a real session request");
    };
    assert_eq!(session, SESSION);
    let ack = pair.grant(0, acquire);
    assert!(
        matches!(ack, Control::AcquireAck { session: SESSION, request_id: id, .. } if id == request_id)
    );
    assert_eq!(
        pair.client.lease_id(),
        None,
        "host grant is not a client acknowledgement"
    );
    assert!(!policy.route_ready(pair.live(), OWNED));

    let leave = policy
        .leave()
        .expect("leaving a pending grant must request cleanup");
    assert!(
        !policy.route_ready(pair.live(), OWNED),
        "exit must close the gate before cleanup"
    );
    let cancel = pair
        .client
        .leave_focus()
        .expect("client must cancel its pending request");
    assert_eq!(
        cancel,
        Control::CancelAcquire {
            session,
            request_id
        }
    );
    assert!(
        policy.leave().is_none(),
        "repeat leave must not reissue cleanup"
    );
    assert!(pair.client.leave_focus().is_none());

    assert_eq!(
        pair.apply_ack(1, ack),
        ClientUpdate::Ignored,
        "real late ack must be ignored"
    );
    assert_eq!(pair.client.lease_id(), None);
    assert!(
        !policy.route_ready(pair.live(), OWNED),
        "fresh local ownership alone must not reopen routing"
    );
    assert!(matches!(pair.deliver_to_host(1, cancel), HostAction::Cleanup(ups) if ups.is_empty()));
    policy.complete_leave(
        leave,
        CleanupHandoff::Ordered,
        |_| (OWNED, None::<()>),
        |_| {
            panic!("no previous app was observed");
        },
    );
    assert!(policy.leave().is_none());
    assert!(!policy.route_ready(pair.live(), OWNED));

    assert!(
        policy.gesture(Gesture::HoverEnter, pair.live(), NEW_OWNER_EPISODE),
        "only a new gesture can re-enter"
    );
    let next = pair.client.enter_focus().unwrap();
    assert!(
        matches!(next, Control::Acquire { session: SESSION, request_id: id } if id > request_id)
    );
    // HostSession rejects a new acquire while active. This valid successor
    // therefore witnesses that the matching cancellation revoked the grant.
    assert!(matches!(
        pair.deliver_to_host(2, next),
        HostAction::Acquire(_)
    ));
}

const OUTSIDE: LocalFocus = LocalFocus {
    inside_video: false,
    ..OWNED
};
const UNCONFIRMED: LocalFocus = LocalFocus {
    owned_episode: None,
    ..OWNED
};
const NEW_OWNER_EPISODE: LocalFocus = LocalFocus {
    owned_episode: Some(LocalFocusEpisode(2)),
    ..OWNED
};
const DRAGGING: LocalFocus = LocalFocus {
    native_drag: true,
    ..OWNED
};

fn confirmed_pair(policy: &mut FocusPolicy) -> Pair {
    let mut pair = Pair::new(CAP_VIDEO | CAP_INPUT);
    assert!(policy.gesture(Gesture::Click, pair.live(), OWNED));
    let acquire = pair.client.enter_focus().unwrap();
    let ack = pair.grant(0, acquire);
    assert!(!policy.route_ready(pair.live(), OWNED));
    assert_eq!(pair.apply_ack(1, ack), ClientUpdate::Acquired);
    assert!(policy.route_ready(pair.live(), OWNED));
    pair
}

#[test]
fn explicit_click_mode_requires_a_click_in_the_video() {
    let pair = Pair::new(CAP_VIDEO | CAP_INPUT);
    let mut click = FocusPolicy::new(FocusMode::Click, false);
    assert!(!click.gesture(Gesture::HoverEnter, pair.live(), OWNED));
    assert!(!click.gesture(Gesture::Click, pair.live(), OUTSIDE));
    assert!(click.gesture(Gesture::Click, pair.live(), OWNED));
    assert!(!click.gesture(Gesture::Click, pair.live(), OWNED));
}

#[test]
fn hover_routes_pointer_and_keyboard_only_until_exit_or_focus_loss() {
    let key = HeldInput::Key(Key {
        scan: 29,
        extended: false,
    });
    let button = HeldInput::Button(MouseButton::Left);
    for end in [OUTSIDE, UNCONFIRMED] {
        let mut pair = Pair::new(CAP_VIDEO | CAP_INPUT);
        let mut policy = FocusPolicy::new(FocusMode::default(), false);
        assert!(!policy.gesture(Gesture::HoverEnter, pair.live(), OUTSIDE));
        assert!(!policy.gesture(Gesture::HoverEnter, pair.live(), UNCONFIRMED));
        assert!(policy.gesture(Gesture::HoverEnter, pair.live(), OWNED));
        let acquire = pair.client.enter_focus().unwrap();
        let ack = pair.grant(0, acquire);
        assert!(!policy.route_ready(pair.live(), OWNED));
        assert_eq!(pair.apply_ack(1, ack), ClientUpdate::Acquired);
        let scope = pair.client.input_scope().unwrap();
        let pointer = InputEvent::Pointer { x: 40, y: 20 };
        for (sequence, event) in [
            (1, pointer),
            (2, InputEvent::Down(key)),
            (3, InputEvent::Down(button)),
        ] {
            assert!(policy.route_ready(pair.live(), OWNED));
            let message = pair.client.input_message(&scope, event).unwrap();
            let HostAction::Input(permit) = pair.deliver_to_host(sequence, message) else {
                panic!("expected input on the acknowledged lease");
            };
            assert_eq!(permit.event(), event);
            permit.record_injected().unwrap(); // Model the host ledger, not OS delivery.
        }

        assert!(!policy.route_ready(pair.live(), end));
        let handoff = policy.leave().unwrap();
        assert!(!policy.route_ready(pair.live(), OWNED));
        let release = begin_client_release(&mut pair);
        let HostAction::Cleanup(owed) = pair.deliver_to_host(4, release) else {
            panic!("missing release on focus handoff");
        };
        assert!(owed.contains(&key) && owed.contains(&button));
        let mut restored = false;
        policy.complete_leave(
            handoff,
            CleanupHandoff::Ordered,
            |_| (end, Some(())),
            |_| restored = true,
        );
        assert_eq!(restored, !end.inside_video, "never undo an app switch");
        assert!(policy.gesture(Gesture::HoverEnter, pair.live(), NEW_OWNER_EPISODE));
        let next = pair.client.enter_focus().unwrap();
        let ack = pair.grant(5, next);
        assert_eq!(pair.apply_ack(2, ack), ClientUpdate::Acquired);
        assert!(policy.route_ready(pair.live(), NEW_OWNER_EPISODE));
        assert!(pair.client.input_message(&scope, pointer).is_err());
        assert!(
            pair.client
                .input_message(&scope, InputEvent::Down(key))
                .is_err()
        );
    }
}

#[test]
fn ineligible_gestures_have_no_acquire_or_cleanup_effect() {
    let input = Pair::new(CAP_VIDEO | CAP_INPUT);
    let mut video = Pair::new(CAP_VIDEO);
    assert_eq!(video.client.info().capabilities, CAP_VIDEO);
    for (view_only, live, local) in [
        (false, video.live(), OWNED),
        (true, input.live(), OWNED),
        (false, None, OWNED),
        (false, input.live(), UNCONFIRMED),
        (false, input.live(), DRAGGING),
    ] {
        let mut policy = FocusPolicy::new(FocusMode::Hover, view_only);
        assert!(!policy.gesture(Gesture::Click, live, local));
        assert!(!policy.gesture(Gesture::HoverEnter, live, local));
        assert!(!policy.route_ready(live, local));
        assert!(policy.leave().is_none());
    }
    assert!(video.client.leave_focus().is_none());
}

#[test]
fn routing_requires_live_matching_session_and_current_local_ownership() {
    let mut policy = FocusPolicy::new(FocusMode::Click, false);
    let mut pair = confirmed_pair(&mut policy);
    assert!(!policy.route_ready(None, OWNED));
    for local in [OUTSIDE, UNCONFIRMED, NEW_OWNER_EPISODE, DRAGGING] {
        assert!(!policy.route_ready(pair.live(), local));
    }

    // A verified generation change revokes the first lease. A live lease
    // established by a different owner must not be used by the first policy.
    let union_core::session::GenerationChange::Advanced {
        previous,
        notice,
        cleanup,
    } = pair.host.advance_generation(pair.token).unwrap()
    else {
        panic!("expected a generation change");
    };
    assert!(cleanup.is_empty());
    assert_eq!(
        pair.client
            .receive(&frame(previous, 2, notice), notice)
            .unwrap(),
        ClientUpdate::GenerationChanged,
    );
    assert!(!policy.route_ready(pair.live(), OWNED));
    let mut successor = FocusPolicy::new(FocusMode::Click, false);
    assert!(successor.gesture(Gesture::Click, pair.live(), OWNED));
    let acquire = pair.client.enter_focus().unwrap();
    let ack = pair.grant(0, acquire);
    assert_eq!(pair.apply_ack(0, ack), ClientUpdate::Acquired);
    assert!(successor.route_ready(pair.live(), OWNED));
    assert!(
        !policy.route_ready(pair.live(), OWNED),
        "a successor lease cannot satisfy the old scope"
    );
}

#[test]
fn active_exit_releases_before_inline_restore_without_remote_ack() {
    let mut policy = FocusPolicy::new(FocusMode::Click, false);
    let mut pair = confirmed_pair(&mut policy);
    let lease_id = pair.client.lease_id().unwrap();
    let leave = policy.leave().unwrap();
    assert!(
        !policy.route_ready(pair.live(), OWNED),
        "gate closed even before the client clears the lease"
    );
    let release = pair.client.leave_focus().unwrap();
    assert_eq!(
        release,
        Control::Release {
            session: SESSION,
            lease_id
        }
    );
    assert!(
        !policy.gesture(Gesture::Click, pair.live(), OWNED),
        "cleanup has not completed its local handoff"
    );
    assert!(policy.leave().is_none());

    // Simulate local ordered-write completion. The host has not seen Release.
    let mut restored = None;
    policy.complete_leave(
        leave,
        CleanupHandoff::Ordered,
        |episode| {
            assert_eq!(Some(episode), OWNED.owned_episode);
            (OUTSIDE, Some("previous app"))
        },
        |target| restored = Some(target),
    );
    assert_eq!(restored, Some("previous app"));
    assert!(matches!(pair.deliver_to_host(1, release), HostAction::Cleanup(ups) if ups.is_empty()));
    assert!(!policy.route_ready(pair.live(), OWNED));
}

#[test]
fn failed_release_requires_explicit_retirement_before_restore() {
    let mut policy = FocusPolicy::new(FocusMode::Click, false);
    let mut pair = confirmed_pair(&mut policy);
    let leave = policy.leave().unwrap();
    let unsent = pair.client.leave_focus().unwrap();
    assert!(matches!(unsent, Control::Release { .. }));
    assert!(!policy.route_ready(pair.live(), OWNED));
    // The failed write is not a completion. Model retirement of the exact
    // connection, with no release frame delivered.
    assert!(!policy.gesture(Gesture::Click, pair.live(), OWNED));
    assert!(pair.host.disconnect(pair.token).unwrap().is_empty());
    let mut restored = false;
    policy.complete_leave(
        leave,
        CleanupHandoff::Retired,
        |_| (OWNED, Some(())),
        |()| restored = true,
    );
    assert!(restored);
    let successor = Pair::new(CAP_VIDEO | CAP_INPUT);
    assert!(
        !policy.gesture(Gesture::Click, successor.live(), OWNED),
        "retired policy cannot be reused"
    );
    assert!(policy.leave().is_none());
}

#[test]
fn unsafe_fresh_observations_veto_restore() {
    for (observed, previous) in [
        (UNCONFIRMED, Some(())),
        (NEW_OWNER_EPISODE, Some(())),
        (DRAGGING, Some(())),
        (OWNED, None),
    ] {
        let mut policy = FocusPolicy::new(FocusMode::Click, false);
        let mut pair = confirmed_pair(&mut policy);
        let leave = policy.leave().unwrap();
        let release = pair.client.leave_focus().unwrap();
        assert!(matches!(
            pair.deliver_to_host(1, release),
            HostAction::Cleanup(_)
        ));
        policy.complete_leave(
            leave,
            CleanupHandoff::Ordered,
            |_| (observed, previous),
            |()| {
                panic!("unsafe observation authorized restoration");
            },
        );
        assert!(!policy.route_ready(pair.live(), observed));
    }
}

fn begin_client_release(pair: &mut Pair) -> Control {
    let lease_id = pair.client.lease_id().unwrap();
    let release = pair.client.leave_focus().unwrap();
    assert_eq!(
        release,
        Control::Release {
            session: SESSION,
            lease_id
        }
    );
    release
}

fn assert_ended_drag_vetoes_handoff(
    policy: &mut FocusPolicy,
    pair: &mut Pair,
    leave: LeaveHandoff,
    release: Control,
) {
    assert!(
        policy.leave().is_none(),
        "repeat leave must not reissue cleanup"
    );
    assert!(pair.client.leave_focus().is_none());
    assert!(matches!(pair.deliver_to_host(1, release), HostAction::Cleanup(ups) if ups.is_empty()));

    // The drag ended before completion; ownership and the previous target are
    // still valid. The drag start alone must veto restoration for this handoff.
    let mut observed = false;
    let mut restored = None;
    policy.complete_leave(
        leave,
        CleanupHandoff::Ordered,
        |episode| {
            assert_eq!(Some(episode), OWNED.owned_episode);
            observed = true;
            (OUTSIDE, Some("previous app"))
        },
        |target| restored = Some(target),
    );
    assert_eq!(restored, None, "an ended drag still vetoes restoration");
    assert!(!observed, "a vetoed handoff must not sample focus");
    assert!(!policy.route_ready(pair.live(), OWNED));

    // The same connection and ownership episode can still restore on a fresh
    // ordinary leave. The real successor grant also witnesses host cleanup.
    assert!(policy.gesture(Gesture::Click, pair.live(), OWNED));
    let acquire = pair.client.enter_focus().unwrap();
    let ack = pair.grant(2, acquire);
    assert_eq!(pair.apply_ack(2, ack), ClientUpdate::Acquired);
    assert!(policy.route_ready(pair.live(), OWNED));
    let next = policy.leave().unwrap();
    let release = begin_client_release(pair);
    assert!(matches!(pair.deliver_to_host(3, release), HostAction::Cleanup(ups) if ups.is_empty()));
    policy.complete_leave(
        next,
        CleanupHandoff::Ordered,
        |episode| {
            assert_eq!(Some(episode), OWNED.owned_episode);
            (OUTSIDE, Some("previous app"))
        },
        |target| restored = Some(target),
    );
    assert_eq!(restored, Some("previous app"));
}

#[test]
fn native_drag_started_while_engaged_vetoes_restore_after_drag_ends() {
    let mut policy = FocusPolicy::new(FocusMode::Click, false);
    let mut pair = confirmed_pair(&mut policy);
    let leave = policy
        .native_drag_started()
        .expect("a drag must hand off engaged cleanup");
    assert!(!policy.route_ready(pair.live(), OWNED));
    let release = begin_client_release(&mut pair);
    assert_ended_drag_vetoes_handoff(&mut policy, &mut pair, leave, release);
}

#[test]
fn native_drag_started_during_ordinary_leave_vetoes_restore_after_drag_ends() {
    let mut policy = FocusPolicy::new(FocusMode::Click, false);
    let mut pair = confirmed_pair(&mut policy);
    let leave = policy.leave().unwrap();
    assert!(!policy.route_ready(pair.live(), OWNED));
    let release = begin_client_release(&mut pair);
    assert!(
        policy.native_drag_started().is_none(),
        "a drag must not reissue in-flight cleanup"
    );
    assert_ended_drag_vetoes_handoff(&mut policy, &mut pair, leave, release);
}

#[test]
fn close_revokes_focus_and_vetoes_restore() {
    let mut policy = FocusPolicy::new(FocusMode::Click, false);
    let mut pair = confirmed_pair(&mut policy);
    let leave = policy.close().expect("closing active focus needs cleanup");
    assert!(!policy.route_ready(pair.live(), OWNED));
    assert!(policy.close().is_none());
    let release = pair.client.leave_focus().unwrap();
    assert!(matches!(
        pair.deliver_to_host(1, release),
        HostAction::Cleanup(_)
    ));
    policy.complete_leave(
        leave,
        CleanupHandoff::Ordered,
        |_| panic!("already closing"),
        |()| unreachable!(),
    );
    assert!(!policy.gesture(Gesture::Click, pair.live(), OWNED));
}

#[test]
fn stale_completion_cannot_settle_or_restore_a_replacement_handoff() {
    let old = {
        let mut policy = FocusPolicy::new(FocusMode::Click, false);
        let mut pair = confirmed_pair(&mut policy);
        let leave = policy.leave().unwrap();
        let release = pair.client.leave_focus().unwrap();
        assert!(matches!(
            pair.deliver_to_host(1, release),
            HostAction::Cleanup(_)
        ));
        assert!(
            policy.close().is_none(),
            "close must not duplicate cleanup already in flight"
        );
        leave
    };
    let mut replacement = FocusPolicy::new(FocusMode::Click, false);
    let mut pair = confirmed_pair(&mut replacement);
    let current = replacement.leave().unwrap();
    let release = pair.client.leave_focus().unwrap();
    assert!(matches!(
        pair.deliver_to_host(1, release),
        HostAction::Cleanup(_)
    ));
    replacement.complete_leave(
        old,
        CleanupHandoff::Ordered,
        |_| panic!("stale completion sampled focus"),
        |()| unreachable!(),
    );
    assert!(
        !replacement.gesture(Gesture::Click, pair.live(), OWNED),
        "stale completion did not settle the current handoff"
    );
    let mut restored = false;
    replacement.complete_leave(
        current,
        CleanupHandoff::Ordered,
        |_| (OWNED, Some(())),
        |()| restored = true,
    );
    assert!(restored);
}
