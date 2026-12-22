//! The laboratory never opens a system socket or dispatches an OS event.
use std::{cell::Cell, future::pending, time::Duration};
use tokio::time::{sleep, timeout};
use union_core::{
    lease::{HeldInput, Key, MouseButton},
    session::{ClientUpdate, InputEvent},
};
use union_net::{
    ClientConnection, HostRunOutcome, InputLab, InputReceipt, LogicalDesktop, SessionFailure,
};

const KEY: HeldInput = HeldInput::Key(Key {
    scan: 0x2a,
    extended: false,
});
const BUTTON: HeldInput = HeldInput::Button(MouseButton::Left);

async fn acquire(client: &mut ClientConnection) -> u64 {
    client.enter_focus().await.unwrap();
    assert!(client.input_scope().is_none());
    assert_eq!(client.receive().await.unwrap(), ClientUpdate::Acquired);
    client.lease_id().unwrap()
}

// An ordered heartbeat reply places an observation after the sent edges.
async fn hold(client: &mut ClientConnection, id: u64) {
    let scope = client.input_scope().unwrap();
    for event in [
        InputEvent::Down(KEY),
        InputEvent::Down(KEY),
        InputEvent::Pointer { x: 100, y: 80 },
        InputEvent::Down(BUTTON),
    ] {
        client.send_input(&scope, event, || true).await.unwrap();
    }
    client.heartbeat().await.unwrap();
    assert_eq!(
        client.receive().await.unwrap(),
        ClientUpdate::InputReceipt(InputReceipt::Renewed(id))
    );
}

#[tokio::test(start_paused = true)]
async fn text_and_wheel_are_scoped_totals_without_held_state() {
    let lab = InputLab::new().unwrap();
    let (host, mut client) = lab.pair().await.unwrap();
    let mut desktop = LogicalDesktop::default();
    let view = desktop.observer();
    let (result, ()) = tokio::join!(host.run_logical(&mut desktop, pending(), || true), async {
        let id = acquire(&mut client).await;
        let scope = client.input_scope().unwrap();
        for event in [InputEvent::Text('\n'), InputEvent::Wheel { dx: 0, dy: 0 }] {
            assert!(client.send_input(&scope, event, || true).await.is_err());
        }
        for event in [
            InputEvent::Text('é'),
            InputEvent::Text('\u{10437}'),
            InputEvent::Wheel { dx: -121, dy: 60 },
            InputEvent::Wheel { dx: 1, dy: 120 },
        ] {
            client.send_input(&scope, event, || true).await.unwrap();
        }
        client.leave_focus().await.unwrap();
        assert_eq!(client.receive().await.unwrap(), ClientUpdate::Ignored);
        assert_eq!(view.snapshot().last_release, Some((client.info(), id)));
        acquire(&mut client).await;
        for event in [InputEvent::Text('a'), InputEvent::Wheel { dx: 1, dy: 0 }] {
            assert!(client.send_input(&scope, event, || true).await.is_err());
        }
        client.shutdown().await.unwrap();
    });
    assert_eq!(result.unwrap(), HostRunOutcome::ControlEnded);
    let state = view.snapshot();
    assert_eq!(
        (state.events, state.text_scalars, state.wheel),
        (4, 2, (-120, 180))
    );
    assert_eq!(
        (state.presses, state.releases, state.cleanup_releases),
        (0, 0, 0)
    );
    assert_eq!(state.pointer, None);
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn idle_watchdog_releases_once_then_allows_a_fresh_episode() {
    let lab = InputLab::new().unwrap();
    let (host, mut client) = lab.pair().await.unwrap();
    let mut desktop = LogicalDesktop::default();
    let view = desktop.observer();
    let (result, ()) = tokio::join!(host.run_logical(&mut desktop, pending(), || true), async {
        let prior = acquire(&mut client).await;
        let stale = client.input_scope().unwrap();
        hold(&mut client, prior).await;
        let active = view.snapshot();
        assert_eq!(
            (active.events, active.presses, active.held_count()),
            (4, 2, 2)
        );
        assert_eq!(active.last_button_position, Some((100, 80)));
        sleep(Duration::from_millis(900)).await;
        assert!(view.snapshot().is_held(KEY));
        let released = timeout(Duration::from_millis(150), client.receive())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            released,
            ClientUpdate::InputReceipt(InputReceipt::Released(prior))
        );
        assert_eq!(view.snapshot().held_count(), 0);
        assert!(client.input_scope().is_none());
        assert_eq!(view.snapshot().last_release, None);
        let fresh = acquire(&mut client).await;
        assert_ne!(fresh, prior);
        assert!(
            client
                .send_input(&stale, InputEvent::Down(KEY), || true)
                .await
                .is_err()
        );
        hold(&mut client, fresh).await;
        assert_eq!(view.snapshot().events, 8);
        client.shutdown().await.unwrap();
    });
    assert_eq!(result.unwrap(), HostRunOutcome::ControlEnded);
    let final_state = view.snapshot();
    assert_eq!(
        (final_state.cleanup_releases, final_state.held_count()),
        (4, 0)
    );
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn cancellation_and_late_ack_cannot_arm_the_next_lease() {
    let lab = InputLab::new().unwrap();
    let (host, mut client) = lab.pair().await.unwrap();
    let control = host.control();
    let mut desktop = LogicalDesktop::default();
    let view = desktop.observer();
    let (result, ()) = tokio::join!(host.run_logical(&mut desktop, pending(), || true), async {
        client.enter_focus().await.unwrap();
        client.leave_focus().await.unwrap();
        client.enter_focus().await.unwrap();
        for _ in 0..2 {
            // Grant and release for the canceled request.
            assert_eq!(client.receive().await.unwrap(), ClientUpdate::Ignored);
            assert!(client.input_scope().is_none());
        }
        assert_eq!(client.receive().await.unwrap(), ClientUpdate::Acquired);
        let id = client.lease_id().unwrap();
        hold(&mut client, id).await;
        control.advance_generation().unwrap();
        assert_eq!(
            client.receive().await.unwrap(),
            ClientUpdate::GenerationChanged
        );
        assert!(client.input_scope().is_none());
        assert_eq!(view.snapshot().held_count(), 0);
        assert_eq!(view.snapshot().last_release, None);
        let fresh = acquire(&mut client).await;
        hold(&mut client, fresh).await;
        client.leave_focus().await.unwrap();
        assert_eq!(client.receive().await.unwrap(), ClientUpdate::Ignored);
        assert_eq!(view.snapshot().last_release, Some((client.info(), fresh)));
        assert_eq!(view.snapshot().cleanup_releases, 4);
        client.shutdown().await.unwrap();
    });
    assert_eq!(result.unwrap(), HostRunOutcome::ControlEnded);
    assert_eq!(view.snapshot().cleanup_releases, 4);
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn eligibility_loss_while_silent_retires_without_a_second_input() {
    let lab = InputLab::new().unwrap();
    let (host, mut client) = lab.pair().await.unwrap();
    let mut desktop = LogicalDesktop::default();
    let view = desktop.observer();
    let eligible = Cell::new(true);
    let (result, ()) = tokio::join!(
        host.run_logical(&mut desktop, pending(), || eligible.get()),
        async {
            let id = acquire(&mut client).await;
            hold(&mut client, id).await;
            assert_eq!(view.snapshot().held_count(), 2);
            eligible.set(false);
            let closed = timeout(Duration::from_millis(150), client.receive())
                .await
                .unwrap();
            assert!(closed.is_err());
            assert_eq!(view.snapshot().held_count(), 0);
            client.shutdown().await.unwrap();
        }
    );
    assert!(matches!(result, Err(SessionFailure::HostInputIneligible)));
    assert_eq!(view.snapshot().cleanup_releases, 2);
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn local_takeover_wins_and_the_next_session_cannot_reuse_the_observer() {
    let mut desktop = LogicalDesktop::default();
    let view = desktop.observer();
    let lab = InputLab::new().unwrap();
    let (host, mut client) = lab.pair().await.unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (result, ()) = tokio::join!(
        host.run_logical(&mut desktop, async { rx.await.unwrap() }, || true),
        async {
            let id = acquire(&mut client).await;
            hold(&mut client, id).await;
            tx.send(()).unwrap();
            assert!(client.receive().await.is_err());
            client.shutdown().await.unwrap();
        }
    );
    assert_eq!(result.unwrap(), HostRunOutcome::LocalStop);
    assert_eq!(view.snapshot().cleanup_releases, 2);
    lab.shutdown().await.unwrap();

    let next = InputLab::new().unwrap();
    let (host, client) = next.pair().await.unwrap();
    let rejected = host.run_logical(&mut desktop, pending(), || true).await;
    assert!(matches!(
        rejected,
        Err(SessionFailure::Authority(
            union_core::session::SessionError::InputBusy
        ))
    ));
    assert_eq!(view.snapshot().events, 4);
    client.shutdown().await.unwrap();
    next.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn dropped_host_driver_settles_a_held_key_and_button() {
    let lab = InputLab::new().unwrap();
    let (host, mut client) = lab.pair().await.unwrap();
    let mut desktop = LogicalDesktop::default();
    let view = desktop.observer();
    tokio::select! {
        end = host.run_logical(&mut desktop, pending(), || true) => panic!("unexpected early end: {end:?}"),
        () = async {
            let id = acquire(&mut client).await;
            hold(&mut client,id).await;
            assert_eq!(view.snapshot().held_count(),2);
        } => (),
    }
    assert_eq!(view.snapshot().cleanup_releases, 2);
    assert_eq!(view.snapshot().held_count(), 0);
    client.shutdown().await.unwrap();
    lab.shutdown().await.unwrap();
}
