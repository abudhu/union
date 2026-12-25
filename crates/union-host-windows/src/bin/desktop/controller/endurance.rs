//! Virtual-time gate through real controller boundaries and portable session authority.
//! No process, socket, graphics or input backend is started by this module.
use super::*;
use crate::session::outcome;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use union_core::{
    availability::resumed,
    lease::{HeldInput, Key, LEASE_TIMEOUT_MS, MouseButton},
    session::{ClientInputScope, ClientOpening, ClientUpdate, HostAction, HostSession, InputEvent},
    wire::{CAP_INPUT, CAP_VIDEO, Control, Header, Kind, MAX_CONTROL_BODY, encode_control},
};

const TURN: Duration = Duration::from_millis(250);
const KEY: HeldInput = HeldInput::Key(Key {
    scan: 0x2a,
    extended: false,
});
const BUTTON: HeldInput = HeldInput::Button(MouseButton::Left);
const CAPS: u32 = CAP_VIDEO | CAP_INPUT;

fn report(orderly: bool, connected: bool, reason: &str, inserted: u64) -> Value {
    json!({
        "schema_version": 1, "os": "windows", "mode": "serve_control",
        "stop_reason": reason, "cleanup_errors": [],
        "live_view": {
            "until_disconnect": true, "viewer_closed_orderly": orderly, "video_lane_opened": connected,
            "input": {"inserted": inserted, "unresolved": 0, "unconfirmed_releases": 0, "desktop_pauses": 0},
        },
    })
}

fn transient(boundary: &str, connected: bool, inserted: u64) -> Value {
    let mut r = report(false, connected, "desktop_retryable_boundary", inserted);
    r["live_view"]["desktop_boundary"] = boundary.into();
    r
}

struct Day {
    controller: Controller,
    open: Option<Group>, // One simulated process, begun only after the actual retry is consumed.
    starts: u32,
    ends: u32,
}

impl Day {
    fn new(setup: &store::tests::Setup, mode: Availability) -> Self {
        let (controller, _) = Controller::open(setup.store(), None, || panic!("native launch"));
        let group = Group::review(
            Video::default(),
            Some(ClipboardDirections::ToMac),
            Some(ClipboardDirections::Both),
            Some(ClipboardDirections::ToWindows),
            true,
            true,
            mode,
        )
        .unwrap();
        assert!(group.sharing.may_start(Duration::ZERO, false));
        Self {
            controller,
            open: Some(group),
            starts: 1,
            ends: 0,
        }
    }

    #[track_caller]
    fn finish(
        &mut self,
        now: Duration,
        stage: Stage,
        code: i32,
        receipt: &Value,
        expected: End,
        stopped: bool,
        copy_failed: bool,
    ) -> String {
        let group = self
            .open
            .take()
            .expect("completion without a live virtual worker");
        let actual = outcome(code, stage, receipt.to_string().as_bytes());
        assert_eq!(
            actual, expected,
            "t={now:?}, stage={stage:?}, exit={code}, receipt={receipt}"
        );
        self.ends += 1;
        let message = self
            .controller
            .complete_at(group, actual, stopped, copy_failed, now)
            .unwrap();
        self.balanced(now);
        message
    }

    #[track_caller]
    fn rearm(&mut self, at: Duration, clipboard: bool, remaining: Option<u8>) {
        assert!(
            self.open.is_none(),
            "t={at:?}: old worker still owns the listener"
        );
        assert!(
            self.controller
                .take_due_retry(at - Duration::from_nanos(1))
                .is_none(),
            "t={at:?}: listener rearmed before its deadline"
        );
        let group = self
            .controller
            .take_due_retry(at)
            .unwrap_or_else(|| panic!("t={at:?}: retry missing at deadline"));
        assert_eq!(
            (
                group.clipboard.is_some(),
                group.files.is_some(),
                group.images.is_some(),
                group.playback_audio,
                group.administrator
            ),
            (clipboard, clipboard, clipboard, clipboard, clipboard),
            "t={at:?}: optional permissions changed at the wrong boundary"
        );
        assert_eq!(
            group.sharing.remaining(),
            remaining,
            "t={at:?}: incorrect session budget"
        );
        assert_eq!(
            group.video,
            Video::default(),
            "t={at:?}: approved settings changed"
        );
        assert!(
            self.controller.take_due_retry(at).is_none(),
            "t={at:?}: retry token reused"
        );
        self.open = Some(group);
        self.starts += 1;
        self.balanced(at);
    }

    #[track_caller]
    fn balanced(&self, now: Duration) {
        assert_eq!(
            self.starts,
            self.ends + u32::from(self.open.is_some()),
            "t={now:?}: worker imbalance"
        );
    }

    #[track_caller]
    fn off(mut self, now: Duration, fatal: bool) {
        assert!(self.open.is_none());
        self.balanced(now);
        assert!(
            self.controller
                .take_due_retry(now + Duration::from_secs(60))
                .is_none(),
            "t={now:?}: terminal boundary retained retry authority"
        );
        let snapshot = self.controller.snapshot("");
        assert_eq!(
            snapshot.state,
            if fatal { "fatal" } else { "idle" },
            "t={now:?}"
        );
        assert!(
            snapshot.clipboard.is_none()
                && snapshot.files.is_none()
                && snapshot.images.is_none()
                && !snapshot.playback_audio
                && !snapshot.administrator,
            "t={now:?}: terminal boundary left optional sharing approved"
        );
    }
}

fn header(generation: u64, sequence: u64, message: Control) -> Header {
    let len = encode_control(&message, &mut [0; MAX_CONTROL_BODY])
        .unwrap()
        .len();
    Header::new(Kind::Control, generation, sequence, len as u32).unwrap()
}

// The device-free ledger records only confirmed synthetic effects independently
// of the protocol owner. A missing, extra or duplicated release fails on the edge.
#[derive(Default)]
struct Effects {
    held: BTreeSet<HeldInput>,
    downs: u64,
    ups: u64,
}

impl Effects {
    #[track_caller]
    fn apply(&mut self, event: InputEvent, at: u64) {
        match event {
            InputEvent::Down(input) => {
                assert!(
                    self.held.insert(input),
                    "t={at} ms: repeated down {input:?}"
                );
                self.downs += 1;
            }
            InputEvent::Up(input) => {
                assert!(
                    self.held.remove(&input),
                    "t={at} ms: unmatched release {input:?}"
                );
                self.ups += 1;
            }
            _ => (),
        }
    }

    #[track_caller]
    fn cleanup(&mut self, releases: Vec<HeldInput>, count: usize, at: u64) {
        assert_eq!(
            releases.len(),
            count,
            "t={at} ms: wrong release debt: {releases:?}"
        );
        for input in releases {
            self.apply(InputEvent::Up(input), at);
        }
        assert!(
            self.held.is_empty(),
            "t={at} ms: release debt {:?}",
            self.held
        );
    }
}

#[track_caller]
fn exercise_session(
    host: &mut HostSession,
    hour: u8,
    first: Duration,
    end: Duration,
    stale: &mut Option<ClientInputScope>,
    effects: &mut Effects,
) -> u64 {
    let opening = ClientOpening::new([2; 16], [1; 16], CAPS).unwrap();
    let open = opening.open();
    let open_header = header(0, 0, open);
    let admission = host
        .admit(&open_header, open, [hour; 16])
        .unwrap_or_else(|e| panic!("hour {hour}: {e:?}"));
    assert!(
        matches!(
            host.admit(&open_header, open, [99; 16]),
            Err(union_core::session::SessionError::AlreadyAdmitted)
        ),
        "hour {hour}: admitted a second owner"
    );
    let token = admission.token;
    let mut client = opening
        .accept(&header(1, 0, admission.welcome), admission.welcome)
        .unwrap();
    assert!(
        !client.has_requested_focus() && client.input_scope().is_none(),
        "hour {hour}: inherited focus"
    );
    let mut tx = 0;
    let mut receive_header = |message| {
        tx += 1;
        header(1, tx, message)
    };
    let mut rx = 0;
    let now = first.as_millis() as u64;
    let finish = end.as_millis() as u64;
    let down = InputEvent::Down(KEY);
    let activity = [
        InputEvent::Pointer { x: 25, y: 30 },
        down,
        InputEvent::Up(KEY),
        InputEvent::Wheel { dx: 0, dy: 120 },
    ];
    let mut inserted = 0;

    if hour == 4 {
        let acquire = client.enter_focus().unwrap();
        let HostAction::Acquire(pending) = host
            .receive(token, &receive_header(acquire), acquire, now)
            .unwrap()
        else {
            panic!("hour {hour}: cancel scenario did not reach pending acquire")
        };
        let crossed_ack = host.grant(pending, now).unwrap();
        let cancel = client.leave_focus().unwrap();
        rx += 1;
        assert_eq!(
            client
                .receive(&header(1, rx, crossed_ack), crossed_ack)
                .unwrap(),
            ClientUpdate::Ignored,
            "hour {hour}: late grant activated canceled acquire"
        );
        assert!(client.input_scope().is_none());
        let HostAction::Cleanup(debt) = host
            .receive(token, &receive_header(cancel), cancel, now)
            .unwrap()
        else {
            panic!("hour {hour}: canceled acquire did not retire the host grant")
        };
        effects.cleanup(debt, 0, now);
    }

    let final_burst = finish - LEASE_TIMEOUT_MS - 1;
    for at in [now, now + 20 * 60 * 1000, final_burst] {
        assert!(
            host.watchdog(token, at).unwrap().is_empty(),
            "hour {hour} at {at}: authority leaked into idle"
        );
        let acquire = client.enter_focus().unwrap();
        let HostAction::Acquire(pending) = host
            .receive(token, &receive_header(acquire), acquire, at)
            .unwrap()
        else {
            panic!("hour {hour} at {at}: fresh Acquire did not reach host")
        };
        let ack = host.grant(pending, at).unwrap();
        rx += 1;
        assert_eq!(
            client.receive(&header(1, rx, ack), ack).unwrap(),
            ClientUpdate::Acquired,
            "hour {hour} at {at}"
        );
        let scope = client.input_scope().unwrap();
        if let Some(old) = stale.as_ref() {
            assert!(
                client.input_message(old, down).is_err(),
                "hour {hour} at {at}: replayed old input scope"
            );
        }
        let held = at == final_burst && matches!(hour, 3 | 5 | 7);
        let events: &[InputEvent] = if held {
            &[down, InputEvent::Down(BUTTON), activity[0]]
        } else {
            &activity
        };
        for &event in events {
            let message = client.input_message(&scope, event).unwrap();
            let HostAction::Input(permit) = host
                .receive(token, &receive_header(message), message, at)
                .unwrap()
            else {
                panic!("hour {hour} at {at}: {event:?} was not authorized")
            };
            assert_eq!(permit.event(), event);
            effects.apply(permit.event(), at);
            permit.record_injected().unwrap();
            inserted += 1;
        }
        if held {
            let _unsent = client.leave_focus(); // The drop prevents this from reaching the old connection.
            assert!(
                client.input_scope().is_none(),
                "hour {hour}: local input survived disconnect"
            );
            *stale = Some(scope);
            if hour == 3 {
                let deadline = at + LEASE_TIMEOUT_MS;
                assert!(
                    host.watchdog(token, deadline - 1).unwrap().is_empty(),
                    "hour {hour}: lease expired early"
                );
                effects.cleanup(host.watchdog(token, deadline).unwrap(), 2, deadline);
            }
            break;
        }
        let release = client.leave_focus().unwrap();
        let HostAction::Cleanup(debt) = host
            .receive(token, &receive_header(release), release, at)
            .unwrap()
        else {
            panic!("hour {hour} at {at}: leaving focus did not revoke the lease")
        };
        effects.cleanup(debt, 0, at);
        assert!(
            client.input_message(&scope, down).is_err(),
            "hour {hour}: released input still accepted"
        );
    }
    effects.cleanup(
        host.disconnect(token).unwrap(),
        if matches!(hour, 5 | 7) { 2 } else { 0 },
        finish,
    );
    assert!(
        host.info(token).is_err(),
        "hour {hour}: retired host token still works"
    );
    assert_eq!(
        effects.downs, effects.ups,
        "hour {hour}: synthetic input ledger is unbalanced"
    );
    inserted
}

#[test]
fn endurance_while_open_full_workday() {
    let setup = store::tests::Setup::new("endurance-workday");
    let mut day = Day::new(&setup, Availability::WhileOpen);
    let mut host = HostSession::new([1; 16], [2; 16], CAPS).unwrap();
    let mut effects = Effects::default();
    let mut stale = None;
    let mut available_at = Duration::ZERO;
    let workday_end = Duration::from_secs(8 * 3600);
    for hour in 1..=8 {
        let end = Duration::from_secs(u64::from(hour) * 3600);
        // The same worker waits through several bounded-mode cutoffs.
        available_at += Duration::from_secs(4 * CONTROL_ADMISSION_SECONDS);
        let inserted =
            exercise_session(&mut host, hour, available_at, end, &mut stale, &mut effects);
        let (receipt, code, boundary, delay) = match hour {
            3 | 7 => (
                transient("transport_timeout", true, inserted),
                1,
                End::Transient { admitted: true },
                Duration::from_secs(1),
            ),
            5 => {
                // A long suspend changes the Windows counter without sleeping this test.
                let bias = 1_000_000;
                assert!(!resumed(bias, bias + 2_499_999));
                assert!(resumed(bias, bias + 2_500_000));
                assert!(resumed(bias, bias + 20 * 60 * 10_000_000));
                (
                    transient("system_resumed", true, inserted),
                    1,
                    End::Transient { admitted: true },
                    Duration::from_secs(1),
                )
            }
            _ => (
                report(true, true, "desktop_disconnected", inserted),
                0,
                End::Disconnected,
                TURN,
            ),
        };
        day.finish(
            end,
            Stage::Connected,
            code,
            &receipt,
            boundary,
            hour == 8,
            false,
        );
        if end < workday_end {
            available_at = end + delay;
            day.rearm(available_at, false, None);
        }
    }
    assert_eq!(
        (day.starts, day.ends),
        (8, 8),
        "one worker per admission, including the long waits"
    );
    day.off(workday_end, false);
    assert_eq!(
        (effects.downs, effects.ups),
        (27, 27),
        "ordinary bursts and three held-key/drag losses"
    );
}

#[test]
fn endurance_bounded_cutoff_and_terminal_branches() {
    let setup = store::tests::Setup::new("endurance-terminal");
    let clean = report(true, true, "desktop_disconnected", 2);
    let idle = transient("idle_timeout", false, 0);
    let mut day = Day::new(&setup, Availability::Bounded);
    for session in 1..=8 {
        let now = Duration::from_secs(session * 60);
        day.finish(
            now,
            Stage::Connected,
            0,
            &clean,
            End::Disconnected,
            false,
            false,
        );
        if session < 8 {
            day.rearm(now + TURN, false, Some(8 - session as u8));
        }
    }
    day.off(Duration::from_secs(8 * 60), false);

    let now = Duration::from_secs(8 * 3600);
    let mut day = Day::new(&setup, Availability::Bounded);
    day.finish(now, Stage::Ready, 1, &idle, End::IdleTimeout, false, false);
    day.off(now, false);
    let mut day = Day::new(&setup, Availability::Bounded);
    let drop = transient("transport_timeout", true, 2);
    day.finish(
        now,
        Stage::Connected,
        1,
        &drop,
        End::Transient { admitted: true },
        false,
        false,
    );
    day.off(now, false);

    let mut day = Day::new(&setup, Availability::WhileOpen);
    let mut stop = report(false, false, "live_view_incomplete", 0);
    stop["live_view"]["session"] =
        json!({"status":"failed","detail":"console interrupted paired control"});
    assert_eq!(
        day.finish(
            now,
            Stage::Ready,
            1,
            &stop,
            End::ListenerInterrupted,
            true,
            false
        ),
        OFF
    );
    day.off(now, false);

    let mut day = Day::new(&setup, Availability::WhileOpen);
    let active_stop = report(false, true, "live_view_incomplete", 2);
    let reason = "Session ended without verified reconnect evidence. See Last Trial.txt.";
    assert_eq!(
        day.finish(
            now,
            Stage::Connected,
            1,
            &active_stop,
            End::Failed(reason),
            true,
            false
        ),
        reason
    );
    day.off(now, false);

    for cancel in [Request::Stop {}, Request::Cancel {}] {
        let mut day = Day::new(&setup, Availability::WhileOpen);
        day.finish(now, Stage::Ready, 1, &idle, End::IdleTimeout, false, false);
        assert_eq!(day.controller.request(Ok(cancel)).unwrap(), OFF);
        assert!(
            day.controller.take_due_retry(now + TURN).is_none(),
            "cancel lost to an exactly due retry"
        );
        day.off(now, false);
    }
    let mut day = Day::new(&setup, Availability::WhileOpen);
    day.controller.shared = Some(setup.profile());
    let message = day.finish(
        now,
        Stage::Connected,
        0,
        &clean,
        End::Disconnected,
        false,
        true,
    );
    assert!(message.contains("Shared copy not confirmed"));
    assert!(day.controller.shared.is_none());
    day.rearm(now + TURN, false, None);
    day.finish(
        now + TURN,
        Stage::Ready,
        1,
        &stop,
        End::ListenerInterrupted,
        true,
        false,
    );
    day.off(now + TURN, false);

    for field in ["unresolved", "unconfirmed_releases", "desktop_pauses"] {
        let mut day = Day::new(&setup, Availability::WhileOpen);
        let mut unsafe_drop = drop.clone();
        unsafe_drop["live_view"]["input"][field] = 1.into();
        assert_eq!(
            day.finish(
                now,
                Stage::Connected,
                1,
                &unsafe_drop,
                End::Unconfirmed,
                false,
                false
            ),
            UNCONFIRMED
        );
        day.off(now, true);
    }
    let mut day = Day::new(&setup, Availability::WhileOpen);
    let mut failed_cleanup = clean.clone();
    failed_cleanup["cleanup_errors"] = json!(["synthetic cleanup failed"]);
    assert_eq!(
        day.finish(
            now,
            Stage::Connected,
            0,
            &failed_cleanup,
            End::Unconfirmed,
            false,
            false
        ),
        UNCONFIRMED
    );
    day.off(now, true);
}

#[test]
fn endurance_while_open_survives_repeated_wake_and_address_loss_until_stop() {
    let setup = store::tests::Setup::new("endurance-outage");
    let mut day = Day::new(&setup, Availability::WhileOpen);
    let mut now = Duration::from_secs(8 * 3600);
    let wake = transient("system_resumed", false, 0);
    let mut offline = transient("address_unavailable", false, 0);
    offline["live_view"]["input"] = Value::Null;
    for delay in [1, 2, 4, 8, 8, 8, 8, 8] {
        let (stage, receipt) = if delay == 1 {
            (Stage::Ready, &wake)
        } else {
            (Stage::Starting, &offline)
        };
        day.finish(
            now,
            stage,
            1,
            receipt,
            End::Transient { admitted: false },
            false,
            false,
        );
        now += Duration::from_secs(delay);
        day.rearm(now, true, None);
    }
    let clean = report(true, true, "desktop_disconnected", 2);
    for session in 1..=12 {
        now += Duration::from_secs(3600);
        day.finish(
            now,
            Stage::Connected,
            0,
            &clean,
            End::Disconnected,
            session == 12,
            false,
        );
        if session < 12 {
            now += TURN;
            day.rearm(now, false, None);
        }
    }
    day.off(now, false);
}
