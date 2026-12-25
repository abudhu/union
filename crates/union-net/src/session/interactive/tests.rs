use super::*;
use crate::{
    DataKind, VideoClock,
    tls::{INTERACTIVE_ALPN, memory},
};
use std::cell::{Cell, RefCell};
use tokio::sync::oneshot;
use union_core::{
    lease::MouseButton,
    video::{
        AccessUnit, AuMeta, CodecConfig, ColorMatrix, ColorRange, ConfigMeta, Record, VideoSender,
    },
};

const KEY: HeldInput = HeldInput::Key(Key {
    scan: 30,
    extended: false,
});
const BUTTON: HeldInput = HeldInput::Button(MouseButton::Left);

#[tokio::test(start_paused = true)]
async fn desktop_terminal_distinguishes_lane_first_close_first_and_release_refusal() {
    fn normal() -> ConnectionError {
        let (code, reason) = retirement_close(None);
        ConnectionError::ApplicationClosed(quinn::ApplicationClose {
            error_code: code.into(),
            reason: reason.into(),
        })
    }
    let start = Instant::now();
    assert!(
        desktop_terminal(Err(normal().into()), true, pending())
            .await
            .is_ok()
    );
    assert_eq!(Instant::now(), start);
    for initial in [SessionFailure::EndOfControl, SessionFailure::ViewIncomplete] {
        assert!(
            desktop_terminal(Err(initial), true, async {
                sleep(Duration::from_millis(250)).await;
                normal()
            })
            .await
            .is_ok()
        );
    }
    let timeout = desktop_terminal(Err(SessionFailure::ViewIncomplete), true, async {
        sleep(VIEW_HANDSHAKE_LIMIT).await;
        ConnectionError::TimedOut
    })
    .await
    .unwrap_err();
    assert!(timeout.is_transport_timeout());
    let bare = desktop_terminal(Err(SessionFailure::ViewIncomplete), true, pending()).await;
    assert!(matches!(bare, Err(SessionFailure::ViewIncomplete)));
    let late = desktop_terminal(Err(SessionFailure::EndOfControl), true, async {
        sleep(IO_LIMIT).await;
        normal()
    })
    .await;
    assert!(matches!(late, Err(SessionFailure::EndOfControl)));
    let refused = desktop_terminal(Err(normal().into()), false, pending()).await;
    assert!(matches!(refused, Err(SessionFailure::InputReleaseFailed)));
    let policy = desktop_terminal(Err(SessionFailure::HostInputIneligible), true, async {
        normal()
    })
    .await;
    assert!(matches!(policy, Err(SessionFailure::HostInputIneligible)));
}

#[derive(Default)]
struct State {
    cursor: Cell<Option<union_core::wire::CursorShape>>,
    suspended: Cell<bool>,
    desktop_paused: Cell<bool>,
    desktop_returned: Cell<bool>,
    interruptions: Cell<Option<u64>>,
    switch_on_sample: Cell<bool>,
    pause_on_apply: Cell<bool>,
    pause_on_release: Cell<bool>,
    veto: Cell<bool>,
    refuse_delivery: Cell<bool>,
    refuse_cleanup: Cell<bool>,
    events: RefCell<Vec<(InputEvent, Instant)>>,
    held: Cell<Option<HeldInput>>,
    releases: Cell<u32>,
    revoked: Cell<bool>,
}

struct Sink<'a>(&'a SessionListener, &'a State);

impl InteractiveInput for Sink<'_> {
    fn cursor(&self) -> Option<union_core::wire::CursorShape> {
        self.1.cursor.get()
    }
    fn suspended(&self) -> bool {
        assert!(self.0.state.try_lock().is_ok());
        self.1.suspended.get()
    }
    fn desktop_paused(&self) -> bool {
        assert!(self.0.state.try_lock().is_ok());
        self.1.desktop_paused.get()
    }
    fn desktop_unavailable(&self) -> bool {
        self.desktop_paused() && !self.1.desktop_returned.get()
    }
    fn desktop_interruptions(&self) -> Option<u64> {
        self.1.interruptions.get()
    }
    fn capture_fence_us(&self) -> u64 {
        97
    }
    fn eligible(&mut self) -> bool {
        assert!(self.0.state.try_lock().is_ok());
        assert!(!self.1.suspended.get());
        self.1.desktop_paused.set(false);
        if self.1.switch_on_sample.take() {
            self.1.interruptions.set(Some(1));
        }
        !self.1.veto.get()
    }
    fn apply(&mut self, event: InputEvent, cutoff: Instant) -> bool {
        assert!(self.0.state.try_lock().is_ok());
        assert!(!self.1.suspended.get());
        assert!(Instant::now() < cutoff);
        if self.1.pause_on_apply.take() {
            self.1.suspended.set(true);
            let settled = self.release();
            self.1.desktop_paused.set(true);
            return settled;
        }
        self.1.events.borrow_mut().push((event, cutoff));
        match event {
            InputEvent::Down(input) => self.1.held.set(Some(input)),
            InputEvent::Up(input) => assert_eq!(self.1.held.take(), Some(input)),
            _ => {}
        }
        !self.1.refuse_delivery.get()
    }
    fn release(&mut self) -> bool {
        assert!(self.0.state.try_lock().is_ok());
        if self.1.held.take().is_some() {
            self.1.releases.set(self.1.releases.get() + 1);
        }
        self.1.desktop_paused.set(self.1.pause_on_release.take());
        !self.1.refuse_cleanup.get()
    }
}

async fn focus(client: &mut ClientConnection) -> u64 {
    client.enter_focus().await.unwrap();
    assert_eq!(client.receive().await.unwrap(), ClientUpdate::Acquired);
    client.lease_id().unwrap()
}

async fn renew(client: &mut ClientConnection, id: u64) {
    client.heartbeat().await.unwrap();
    assert_eq!(
        client.receive().await.unwrap(),
        ClientUpdate::InputReceipt(InputReceipt::Renewed(id))
    );
}

async fn send(client: &mut ClientConnection, event: InputEvent) {
    let scope = client.input_scope().unwrap();
    client.send_input(&scope, event, || true).await.unwrap();
}

async fn hold(client: &mut ClientConnection) -> u64 {
    let id = focus(client).await;
    send(client, InputEvent::Down(KEY)).await;
    renew(client, id).await;
    id
}

fn report(session: SessionId) -> ViewFinished {
    ViewFinished {
        session,
        requested_seconds: 1,
        capture_elapsed_us: 1_000_000,
        frames_published: 1,
    }
}

async fn configured(data: DataStreams) -> (crate::VideoWriter, VideoSender<()>, VideoClock) {
    let clock = VideoClock::new();
    let mut writer = data
        .open(DataKind::Video)
        .await
        .unwrap()
        .into_video(clock)
        .unwrap();
    let scope = writer.scope();
    let mut sender = VideoSender::new(scope).unwrap();
    let config = CodecConfig::new(
        ConfigMeta {
            generation: scope.video_generation,
            config_id: 1,
            width: 640,
            height: 360,
            range: ColorRange::Limited,
            matrix: ColorMatrix::Bt709,
        },
        &[0x67, 1, 2, 3],
        &[0x68, 4],
    )
    .unwrap();
    writer.send_config(&mut sender, config).await.unwrap();
    (writer, sender, clock)
}

async fn picture(writer: &mut crate::VideoWriter, sender: &mut VideoSender<()>, clock: VideoClock) {
    let scope = writer.scope();
    let capture_us = clock.now_us().unwrap();
    sender.offer(scope, capture_us, ()).unwrap();
    let (ticket, ()) = sender.submit(scope, capture_us).unwrap().unwrap();
    let au = AccessUnit::new(
        AuMeta {
            generation: scope.video_generation,
            sequence: ticket.sequence(),
            config_id: 1,
            capture_us,
            duration_us: 16_667,
            keyframe: true,
        },
        &[0, 0, 0, 2, 0x65, 0x80],
    )
    .unwrap();
    writer.send_au(sender, ticket, au).await.unwrap();
}

async fn publish(data: DataStreams) {
    let (mut writer, mut sender, clock) = configured(data).await;
    picture(&mut writer, &mut sender, clock).await;
    writer.finish().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn local_cursor_hints_are_coalesced_and_never_carry_between_leases() {
    use union_core::wire::CursorShape;
    let lab = InputLab::new_interactive().unwrap();
    let (host, mut client) = lab.pair().await.unwrap();
    let state = State::default();
    let mut sink = Sink(host.owner.listener, &state);
    let (result, ()) = tokio::join!(host.run_desktop(pending(), || {}, &mut sink), async {
        let first = focus(&mut client).await;
        state.cursor.set(Some(CursorShape::Text));
        send(&mut client, InputEvent::Pointer { x: 10, y: 20 }).await;
        assert_eq!(client.receive().await.unwrap(), ClientUpdate::Ignored);
        assert_eq!(client.cursor(), Some(CursorShape::Text));
        send(&mut client, InputEvent::Pointer { x: 11, y: 20 }).await;
        renew(&mut client, first).await;
        // No more movement: a settled mismatch and its recovery must
        // reach the viewer without a second pointer or a new grant.
        for shape in [CursorShape::Unconfirmed, CursorShape::Text] {
            state.cursor.set(Some(shape));
            assert_eq!(client.receive().await.unwrap(), ClientUpdate::Ignored);
            assert_eq!(client.cursor(), Some(shape));
            assert_eq!(client.lease_id(), Some(first));
            renew(&mut client, first).await;
        }
        state.cursor.set(Some(CursorShape::Hand));
        send(&mut client, InputEvent::Pointer { x: 12, y: 20 }).await;
        client.leave_focus().await.unwrap();
        assert_eq!(client.receive().await.unwrap(), ClientUpdate::Ignored);
        assert_eq!(client.cursor(), None, "late change after leave");
        assert_eq!(client.receive().await.unwrap(), ClientUpdate::Ignored);
        assert_ne!(focus(&mut client).await, first);
        assert_eq!(client.cursor(), None);
        client.disconnect_view().await.unwrap();
    });
    result.unwrap();
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn stalled_desktop_reply_releases_input_before_finishing_the_record() {
    let lab = InputLab::new_interactive().unwrap();
    let (mut host, client) = lab.pair().await.unwrap();
    let state = State::default();
    let info = host.info();
    let mut sink = Sink(host.owner.listener, &state);
    let mut guard = HostInputGuard::new(InteractiveOwner {
        listener: host.owner.listener,
        sink: &mut sink,
        revoke: Some(|| {}),
        release_due: true,
    });
    host.runtime.renew_at(0).unwrap();
    let deadline = host.runtime.deadline.unwrap();
    assert!(guard.eligible.apply(InputEvent::Down(BUTTON), deadline));
    state.pause_on_release.set(true);
    let mut prefix = false;
    let result = host
        .runtime
        .send_control(
            info.generation,
            Control::DesktopPulse {
                session: info.session,
            },
            Some(&mut guard),
            None::<TrialAckFence>,
            |_, bytes| {
                if !prefix {
                    prefix = true;
                    return Poll::Ready(Ok(1));
                }
                if Instant::now() < deadline {
                    return Poll::Pending;
                }
                assert_eq!(
                    state.held.get(),
                    None,
                    "expired drag still held on write resume"
                );
                Poll::Ready(Ok(bytes.len()))
            },
            |_| panic!("clearing the lease here would swallow Released"),
        )
        .await;
    assert!(matches!(result, Ok(None)), "{result:?}");
    assert_eq!(state.releases.get(), 1);
    assert_eq!(host.runtime.deadline, Some(deadline));
    assert!(
        guard.settle_input().unwrap(),
        "a stalled reply lost the desktop fence"
    );
    drop(guard);
    drop(host);
    drop(client);
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn desktop_disconnect_releases_held_button_and_distinguishes_failure() {
    for abort in [false, true] {
        let lab = InputLab::new_interactive().unwrap();
        let (host, mut client) = lab.pair().await.unwrap();
        let state = State::default();
        let mut sink = Sink(host.owner.listener, &state);
        let revoked = Cell::new(false);
        let (result, ()) = tokio::join!(
            host.run_desktop(pending(), || revoked.set(true), &mut sink),
            async {
                let id = focus(&mut client).await;
                send(&mut client, InputEvent::Down(BUTTON)).await;
                renew(&mut client, id).await;
                assert_eq!(state.held.get(), Some(BUTTON));
                if abort {
                    client.abort_view().await.unwrap();
                } else {
                    client.shutdown().await.unwrap();
                }
            }
        );
        assert_eq!(result.is_err(), abort, "{result:?}");
        assert!(revoked.get());
        assert_eq!(state.held.get(), None);
        assert_eq!(state.releases.get(), 1);
        lab.shutdown().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn closed_lid_interval_then_fresh_connection_never_inherits_the_old_scope() {
    let mut closed_scope = None;
    for seconds in [720, 60] {
        let lab = InputLab::new_interactive().unwrap();
        let (host, mut client) = lab.pair().await.unwrap();
        let state = State::default();
        let mut sink = Sink(host.owner.listener, &state);
        let (finish, finished) = oneshot::channel();
        let terminal = ViewFinished {
            requested_seconds: seconds,
            capture_elapsed_us: seconds * 1_000_000,
            frames_published: 2,
            ..report(host.info().session)
        };
        let (result, ()) = tokio::join!(
            host.run_interactive(async { finished.await.ok() }, || {}, &mut sink),
            async {
                assert!(client.input_scope().is_none());
                let id = hold(&mut client).await;
                let scope = client.input_scope().unwrap();
                if let Some(old) = closed_scope.replace(scope) {
                    assert!(
                        client
                            .send_input(&old, InputEvent::Down(BUTTON), || true)
                            .await
                            .is_err()
                    );
                    renew(&mut client, id).await;
                    assert_eq!(state.events.borrow().len(), 1);
                }
                client.leave_focus().await.unwrap();
                assert_eq!(client.receive().await.unwrap(), ClientUpdate::Ignored);
                assert!(state.held.get().is_none());
                for _ in 0..seconds / 5 {
                    sleep(Duration::from_secs(5)).await;
                    client.desktop_pulse().await.unwrap();
                    assert_eq!(client.receive().await.unwrap(), ClientUpdate::Ignored);
                }
                assert!(client.input_scope().is_none());
                assert_ne!(focus(&mut client).await, id);
                finish.send(terminal).unwrap();
                assert_eq!(
                    client.receive().await.unwrap(),
                    ClientUpdate::ViewFinished(terminal)
                );
                assert!(client.input_scope().is_none());
                client.shutdown().await.unwrap();
            }
        );
        result.unwrap();
        lab.shutdown().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn workday_disconnect_drains_input_and_reconnect_requires_a_fresh_grant() {
    let mut previous = None;
    for hours in [8, 0] {
        let lab = InputLab::new_interactive().unwrap();
        let (host, mut client) = lab.pair().await.unwrap();
        let state = State::default();
        let mut sink = Sink(host.owner.listener, &state);
        let (result, ()) = tokio::join!(host.run_desktop(pending(), || {}, &mut sink), async {
            assert!(client.is_fresh_interactive());
            assert!(client.input_scope().is_none());
            for _ in 0..hours * 60 {
                sleep(Duration::from_secs(60)).await;
                client.desktop_pulse().await.unwrap();
                assert_eq!(client.receive().await.unwrap(), ClientUpdate::Ignored);
                assert_eq!(client.lease_id(), None);
            }
            let id = focus(&mut client).await;
            if let Some(old) = previous.replace(client.input_scope().unwrap()) {
                assert!(
                    client
                        .send_input(&old, InputEvent::Down(BUTTON), || true)
                        .await
                        .is_err()
                );
                assert!(state.events.borrow().is_empty());
            }
            send(&mut client, InputEvent::Down(BUTTON)).await;
            renew(&mut client, id).await;
            assert_eq!(state.held.get(), Some(BUTTON));
            client.disconnect_view().await.unwrap();
        });
        result.unwrap();
        assert_eq!(state.held.get(), None);
        assert_eq!(state.releases.get(), 1);
        lab.shutdown().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn desktop_pulses_survive_ten_minutes_without_renewing_held_input() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, mut client) = lab.pair().await.unwrap();
    let control = host.control();
    let state = State::default();
    let mut sink = Sink(host.owner.listener, &state);
    let (finish, finished) = oneshot::channel();
    let terminal = report(host.info().session);
    let (result, ()) = tokio::join!(
        host.run_interactive(async { finished.await.ok() }, || {}, &mut sink),
        async {
            let id = focus(&mut client).await;
            send(&mut client, InputEvent::Down(KEY)).await;
            client.desktop_pulse().await.unwrap();
            assert_eq!(client.receive().await.unwrap(), ClientUpdate::Ignored);
            assert_eq!(state.held.get(), Some(KEY));
            assert_eq!(
                client.receive().await.unwrap(),
                ClientUpdate::InputReceipt(InputReceipt::Released(id))
            );
            assert_eq!(state.releases.get(), 1);
            for _ in 0..4 {
                sleep(Duration::from_secs(150)).await;
                client.desktop_pulse().await.unwrap();
                assert_eq!(client.receive().await.unwrap(), ClientUpdate::Ignored);
                assert_eq!(control.status().snapshot().lease_id, None);
            }
            assert_eq!(control.status().snapshot().heartbeats, 0);
            assert_ne!(focus(&mut client).await, id);
            finish.send(terminal).unwrap();
            assert_eq!(
                client.receive().await.unwrap(),
                ClientUpdate::ViewFinished(terminal)
            );
            client.shutdown().await.unwrap();
        }
    );
    result.unwrap();
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn interactive_video_idle_resumes_after_three_minutes_then_accepts_idle_fin() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, mut client) = lab.pair().await.unwrap();
    let state = State::default();
    let mut sink = Sink(host.owner.listener, &state);
    let (finish, finished) = oneshot::channel();
    let terminal = ViewFinished {
        requested_seconds: 195,
        capture_elapsed_us: 195_000_000,
        frames_published: 2,
        ..report(host.info().session)
    };
    let (mut writer, mut sender, clock) = configured(host.data()).await;
    picture(&mut writer, &mut sender, clock).await;
    let mut reader = client.data().accept().await.unwrap().into_video().unwrap();
    let mut receiver = union_core::video::VideoReceiver::new(reader.scope()).unwrap();
    let config = reader.receive().await.unwrap().unwrap();
    let Record::Config(config) = config.record() else {
        panic!("expected config")
    };
    receiver.install_config(reader.scope(), config).unwrap();
    let (result, (), ()) = tokio::join!(
        host.run_interactive(async { finished.await.ok() }, || {}, &mut sink),
        async {
            sleep(Duration::from_secs(180)).await;
            picture(&mut writer, &mut sender, clock).await;
            sleep(Duration::from_secs(15)).await;
            writer.finish().await.unwrap();
        },
        async {
            for sequence in 0..2 {
                let record = reader.receive().await.unwrap().unwrap();
                let Record::AccessUnit(au) = record.record() else {
                    panic!("expected picture")
                };
                assert_eq!(au.meta().sequence, sequence);
                if sequence == 1 {
                    assert!(au.meta().capture_us >= 180_000_000);
                }
                receiver.accept(record.scope(), au).unwrap();
            }
            assert!(
                client.input_scope().is_none(),
                "transport PING must not grant focus"
            );
            let lease = focus(&mut client).await;
            send(&mut client, InputEvent::Text('z')).await;
            renew(&mut client, lease).await;
            client.leave_focus().await.unwrap();
            assert_eq!(client.receive().await.unwrap(), ClientUpdate::Ignored);
            assert_eq!(state.events.borrow()[0].0, InputEvent::Text('z'));
            assert!(reader.receive().await.unwrap().is_none());
            finish.send(terminal).unwrap();
            assert_eq!(
                client.receive().await.unwrap(),
                ClientUpdate::ViewFinished(terminal)
            );
            client.shutdown().await.unwrap();
        }
    );
    result.unwrap();
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn interactive_video_idle_still_bounds_config_and_first_picture() {
    for send_config in [false, true] {
        let lab = InputLab::new_interactive().unwrap();
        let (host, client) = lab.pair().await.unwrap();
        let _writer = if send_config {
            configured(host.data()).await.0
        } else {
            host.data()
                .open(DataKind::Video)
                .await
                .unwrap()
                .into_video(VideoClock::new())
                .unwrap()
        };
        let mut reader = client.data().accept().await.unwrap().into_video().unwrap();
        if send_config {
            reader.receive().await.unwrap().unwrap();
        }
        let start = Instant::now();
        assert!(matches!(
            reader.receive().await,
            Err(crate::VideoFailure::ReadDeadline)
        ));
        assert_eq!(start.elapsed(), IO_LIMIT);
        drop((host, client));
        lab.shutdown().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn interactive_video_idle_ends_at_first_partial_header_byte() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    let (mut writer, mut sender, clock) = configured(host.data()).await;
    picture(&mut writer, &mut sender, clock).await;
    let mut reader = client.data().accept().await.unwrap().into_video().unwrap();
    reader.receive().await.unwrap().unwrap();
    reader.receive().await.unwrap().unwrap();

    let (sent, result) = tokio::join!(
        async {
            sleep(Duration::from_secs(15)).await;
            host.data().send_partial_video_header().await;
            Instant::now()
        },
        timeout(Duration::from_secs(20), reader.receive())
    );
    assert!(matches!(
        result.unwrap(),
        Err(crate::VideoFailure::ReadDeadline)
    ));
    assert_eq!(sent.elapsed(), IO_LIMIT);
    drop((host, client));
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn logical_video_does_not_inherit_interactive_idle_with_matching_capabilities() {
    let lab = InputLab::new().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    let (mut writer, mut sender, clock) = configured(host.data()).await;
    picture(&mut writer, &mut sender, clock).await;
    let mut reader = client.data().accept().await.unwrap().into_video().unwrap();
    reader.receive().await.unwrap().unwrap();
    reader.receive().await.unwrap().unwrap();
    assert!(matches!(
        reader.receive().await,
        Err(crate::VideoFailure::ReadDeadline)
    ));
    drop((host, client));
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn clipboard_stall_does_not_block_video_renewal_rollover_or_clean_finish() {
    use union_core::{clipboard::Directions, wire::MAX_CLIPBOARD_TEXT_BYTES};

    let lab = InputLab::new_interactive().unwrap();
    let (host, mut client) = lab.pair().await.unwrap();
    let both = Directions {
        send: true,
        receive: true,
    };
    let mut h = host.clipboard(both).unwrap();
    let mut c = client.clipboard(both).unwrap();
    let control = host.control();
    let video = host.data();
    let state = State::default();
    let mut sink = Sink(host.owner.listener, &state);
    let (finish, finished) = oneshot::channel();
    let terminal = report(host.info().session);
    let (result, ()) = tokio::join!(
        host.run_interactive(async { finished.await.ok() }, || {}, &mut sink),
        async {
            for generation in 1..=2 {
                let mut marked = false;
                for _ in 0..100 {
                    let a = h.update(Some(0)).unwrap();
                    let b = c.update(Some(0)).unwrap();
                    if let (Some((host, _)), Some((client, _))) = (a, b) {
                        assert_eq!(host, client);
                        assert_eq!(host.generation, generation);
                        if !marked {
                            assert!(!h.synchronized() && !c.synchronized());
                            h.mark_baseline().unwrap();
                            c.mark_baseline().unwrap();
                            marked = true;
                        }
                        if h.synchronized() && c.synchronized() {
                            break;
                        }
                    }
                    sleep(Duration::from_millis(10)).await;
                }
                assert!(h.synchronized() && c.synchronized());
                assert!(h.receive().unwrap().is_none());
                if generation == 2 {
                    break;
                }
                // Stop polling both clipboard owners with a full client send
                // and unread host data. No application input lease is needed.
                c.send(TextFrame::Offer {
                    id: 1,
                    text: "x".repeat(MAX_CLIPBOARD_TEXT_BYTES as usize),
                })
                .unwrap();
                let id = focus(&mut client).await;
                tokio::join!(publish(video.clone()), async {
                    let mut reader = client.data().accept().await.unwrap().into_video().unwrap();
                    assert!(matches!(
                        reader.receive().await.unwrap().unwrap().record(),
                        Record::Config(_)
                    ));
                    renew(&mut client, id).await;
                    assert!(matches!(
                        reader.receive().await.unwrap().unwrap().record(),
                        Record::AccessUnit(_)
                    ));
                    assert!(reader.receive().await.unwrap().is_none());
                });
                control.advance_generation().unwrap();
                assert_eq!(
                    client.receive().await.unwrap(),
                    ClientUpdate::GenerationChanged
                );
                assert!(!h.ready() && !c.ready());
                // Native work that started while authorized can race the
                // control fence. The reply must neither escape nor fail rekey.
                h.send(TextFrame::Ack {
                    id: 1,
                    accepted: true,
                })
                .unwrap();
                assert!(h.update(Some(0)).unwrap().is_none());
                assert!(c.update(Some(0)).unwrap().is_none());
            }
            assert!(c.receive().unwrap().is_none());
            finish.send(terminal).unwrap();
            assert_eq!(
                client.receive().await.unwrap(),
                ClientUpdate::ViewFinished(terminal)
            );
            assert!(!c.ready() && c.update(Some(0)).unwrap().is_none());
            assert!(client.clipboard(both).is_none());
            // Give the client's text RESET time to arrive before normal
            // connection close. The host worker still polls on this path.
            sleep(Duration::from_millis(100)).await;
            assert!(!h.ready());
            assert!(h.update(Some(0)).unwrap().is_none());
            client.shutdown().await.unwrap();
        }
    );
    result.unwrap();
    assert!(!h.ready());
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn paired_video_input_renewal_ordered_release_rollover_and_terminal() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, mut client) = lab.pair().await.unwrap();
    let control = host.control();
    let video = host.data();
    let state = State::default();
    let mut sink = Sink(host.owner.listener, &state);
    let (finish, finished) = oneshot::channel();
    let terminal = report(host.info().session);
    assert!(client.is_fresh_interactive());
    assert!(!client.is_fresh_input_lab());
    let (result, ()) = tokio::join!(
        host.run_interactive(
            async { finished.await.ok() },
            || state.revoked.set(true),
            &mut sink
        ),
        async {
            let id = focus(&mut client).await;
            assert!(!client.is_fresh_interactive());
            let events = [
                InputEvent::Down(KEY),
                InputEvent::Up(KEY),
                InputEvent::Text('é'),
                InputEvent::Wheel { dx: 0, dy: -120 },
                InputEvent::Pointer { x: 16, y: 29 },
                InputEvent::Down(BUTTON),
            ];
            for event in events {
                send(&mut client, event).await;
            }
            sleep(Duration::from_millis(250)).await;
            renew(&mut client, id).await;
            send(&mut client, InputEvent::Pointer { x: 40, y: 52 }).await;
            client.leave_focus().await.unwrap();
            assert_eq!(client.last_interactive_release(), None);
            assert_eq!(client.receive().await.unwrap(), ClientUpdate::Ignored);
            assert_eq!(client.last_interactive_release(), Some((client.info(), id)));
            assert_eq!(state.releases.get(), 1);
            {
                let applied = state.events.borrow();
                assert!(applied[..events.len()].iter().map(|e| e.0).eq(events));
                assert!(applied[..events.len()].iter().all(|e| e.1 == applied[0].1));
                assert!(applied[events.len()].1 > applied[0].1);
            }
            hold(&mut client).await;
            assert_eq!(client.last_interactive_release(), None);
            let stale = client.input_scope().unwrap();
            control.advance_generation().unwrap();
            assert_eq!(
                client.receive().await.unwrap(),
                ClientUpdate::GenerationChanged
            );
            assert_eq!(state.releases.get(), 2);
            assert_eq!(client.info().generation, 2);
            assert!(client.input_scope().is_none());
            let mut status = control.status();
            status.wait_for(|s| s.info == client.info()).await.unwrap();
            let last = hold(&mut client).await;
            assert!(
                client
                    .send_input(&stale, InputEvent::Down(KEY), || true)
                    .await
                    .is_err()
            );
            tokio::join!(publish(video), async {
                let mut reader = client.data().accept().await.unwrap().into_video().unwrap();
                assert_eq!(reader.scope().video_generation, 2);
                assert!(matches!(
                    reader.receive().await.unwrap().unwrap().record(),
                    Record::Config(_)
                ));
                renew(&mut client, last).await;
                assert!(matches!(
                    reader.receive().await.unwrap().unwrap().record(),
                    Record::AccessUnit(_)
                ));
                assert!(reader.receive().await.unwrap().is_none());
            });
            finish.send(terminal).unwrap();
            assert_eq!(
                client.receive().await.unwrap(),
                ClientUpdate::ViewFinished(terminal)
            );
            assert_eq!(state.releases.get(), 3);
            assert!(client.input_scope().is_none());
            assert!(client.enter_focus().await.is_err());
            assert!(client.heartbeat().await.is_err());
            assert!(client.live_info().is_some());
            client.shutdown().await.unwrap();
        }
    );
    result.unwrap();
    assert!(state.revoked.get());
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn suspension_fences_acquire_and_effects_but_allows_release_and_recovery() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, mut client) = lab.pair().await.unwrap();
    let control = host.control();
    let state = State::default();
    let mut sink = Sink(host.owner.listener, &state);
    state.suspended.set(true);
    let (result, ()) = tokio::join!(host.run_interactive(pending(), || {}, &mut sink), async {
        client.enter_focus().await.unwrap();
        assert_eq!(
            client.receive().await.unwrap(),
            ClientUpdate::InputReceipt(InputReceipt::PictureUnavailable)
        );
        assert!(control.status().snapshot().lease_id.is_none());
        assert!(client.input_scope().is_none());
        assert_eq!(client.last_interactive_release(), None);
        assert!(state.events.borrow().is_empty());
        state.suspended.set(false);
        let id = hold(&mut client).await;
        assert_eq!(id, 1, "refusal must not mint a lease");
        state.suspended.set(true);
        sleep(Duration::from_millis(150)).await;
        assert_eq!(state.releases.get(), 1);
        send(&mut client, InputEvent::Down(BUTTON)).await;
        client.heartbeat().await.unwrap();
        client.leave_focus().await.unwrap();
        assert_eq!(client.receive().await.unwrap(), ClientUpdate::Ignored);
        assert_eq!(
            client.last_interactive_release(),
            None,
            "host suspension is not an ordered leave"
        );
        assert_ne!(control.status().snapshot().lease_id, Some(id));
        assert_eq!(control.status().snapshot().heartbeats, 1);
        assert!(state.held.get().is_none());
        control.advance_generation().unwrap();
        assert_eq!(
            client.receive().await.unwrap(),
            ClientUpdate::GenerationChanged
        );
        assert_eq!(client.last_interactive_release(), None);
        state.suspended.set(false);
        hold(&mut client).await;
        client.shutdown().await.unwrap();
    });
    assert!(matches!(result, Err(SessionFailure::ViewIncomplete)));
    assert_eq!(state.releases.get(), 2);
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn crossed_picture_refusal_cannot_cancel_the_next_acquire() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, mut client) = lab.pair().await.unwrap();
    let state = State::default();
    state.suspended.set(true);
    let mut sink = Sink(host.owner.listener, &state);
    let (result, ()) = tokio::join!(host.run_desktop(pending(), || {}, &mut sink), async {
        client.enter_focus().await.unwrap();
        client.leave_focus().await.unwrap();
        client.enter_focus().await.unwrap();
        assert_eq!(client.receive().await.unwrap(), ClientUpdate::Ignored);
        assert_eq!(
            client.receive().await.unwrap(),
            ClientUpdate::InputReceipt(InputReceipt::PictureUnavailable)
        );
        assert_eq!(
            client.leave_focus_with_outcome().await.unwrap(),
            FocusLeaveOutcome::NoChange
        );
        assert!(client.input_scope().is_none());
        state.suspended.set(false);
        hold(&mut client).await;
        client.disconnect_view().await.unwrap();
    });
    result.unwrap();
    assert_eq!(state.releases.get(), 1);
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn picture_gap_releases_drag_and_blocks_old_lease_until_fresh_entry() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, mut client) = lab.pair().await.unwrap();
    let control = host.control();
    let state = State::default();
    let mut sink = Sink(host.owner.listener, &state);
    let (finish, finished) = oneshot::channel();
    let terminal = report(host.info().session);
    let (result, ()) = tokio::join!(
        host.run_interactive(async { finished.await.ok() }, || {}, &mut sink),
        async {
            let id = focus(&mut client).await;
            let point = InputEvent::Pointer { x: 600, y: 400 };
            send(&mut client, point).await;
            send(&mut client, InputEvent::Down(BUTTON)).await;
            send(&mut client, InputEvent::Pointer { x: 810, y: 512 }).await;
            renew(&mut client, id).await;
            assert_eq!(state.held.get(), Some(BUTTON));
            state.suspended.set(true);
            sleep(Duration::from_millis(150)).await;
            assert_eq!(state.releases.get(), 1);
            assert_eq!(state.held.get(), None);
            state.suspended.set(false);
            send(&mut client, point).await;
            send(&mut client, InputEvent::Down(KEY)).await;
            client.heartbeat().await.unwrap();
            assert_eq!(
                timeout(Duration::from_millis(50), client.receive())
                    .await
                    .unwrap()
                    .unwrap(),
                ClientUpdate::InputReceipt(InputReceipt::Released(id))
            );
            assert!(client.input_scope().is_none());
            assert_eq!(client.last_interactive_release(), None);
            assert_eq!(control.status().snapshot().heartbeats, 1);
            assert_eq!(
                state.events.borrow().len(),
                3,
                "no effect after drag cleanup"
            );
            assert_ne!(focus(&mut client).await, id);
            send(&mut client, point).await;
            send(&mut client, InputEvent::Down(BUTTON)).await;
            send(&mut client, InputEvent::Up(BUTTON)).await;
            client.leave_focus().await.unwrap();
            assert_eq!(client.receive().await.unwrap(), ClientUpdate::Ignored);
            assert_eq!(
                state.events.borrow().last().unwrap().0,
                InputEvent::Up(BUTTON)
            );
            assert_eq!(state.releases.get(), 1);
            finish.send(terminal).unwrap();
            assert_eq!(
                client.receive().await.unwrap(),
                ClientUpdate::ViewFinished(terminal)
            );
            client.shutdown().await.unwrap();
        }
    );
    result.unwrap();
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn acquire_sample_and_unleased_cleanup_cannot_swallow_a_switch() {
    for during_acquire in [true, false] {
        let lab = InputLab::new_interactive().unwrap();
        let (host, mut client) = lab.pair().await.unwrap();
        let state = State::default();
        state.interruptions.set(Some(0));
        let mut sink = Sink(host.owner.listener, &state);
        let (result, ()) = tokio::join!(host.run_desktop(pending(), || {}, &mut sink), async {
            sleep(Duration::from_millis(1)).await;
            if during_acquire {
                state.switch_on_sample.set(true);
                client.enter_focus().await.unwrap();
            } else {
                state.pause_on_release.set(true);
                state.interruptions.set(Some(1));
                client
                    .send(Control::Pause {
                        session: client.info().session,
                    })
                    .await
                    .unwrap();
            }
            assert_eq!(
                timeout(Duration::from_millis(200), client.receive())
                    .await
                    .unwrap()
                    .unwrap(),
                ClientUpdate::InputReceipt(InputReceipt::DesktopUnavailable(97))
            );
            assert!(client.lease_id().is_none());
            if during_acquire {
                client.leave_focus().await.unwrap();
            }
            focus(&mut client).await;
            client.disconnect_view().await.unwrap();
        });
        result.unwrap();
        lab.shutdown().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn fast_unleased_switch_interrupts_idle_video_once_without_a_spurious_release() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, mut client) = lab.pair().await.unwrap();
    let state = State::default();
    state.interruptions.set(Some(0));
    let mut sink = Sink(host.owner.listener, &state);
    let (result, ()) = tokio::join!(host.run_desktop(pending(), || {}, &mut sink), async {
        sleep(Duration::from_millis(1)).await;
        state.interruptions.set(Some(1));
        assert_eq!(
            timeout(Duration::from_millis(200), client.receive())
                .await
                .unwrap()
                .unwrap(),
            ClientUpdate::InputReceipt(InputReceipt::DesktopUnavailable(97))
        );
        let id = focus(&mut client).await;
        state.interruptions.set(Some(2));
        state.desktop_paused.set(true);
        state.suspended.set(true);
        assert_eq!(
            client.receive().await.unwrap(),
            ClientUpdate::InputReceipt(InputReceipt::DesktopPaused(id, 97))
        );
        sleep(Duration::from_millis(250)).await;
        state.suspended.set(false);
        assert_ne!(focus(&mut client).await, id);
        assert_eq!(state.releases.get(), 0);
        client.disconnect_view().await.unwrap();
    });
    result.unwrap();
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn reported_switch_cannot_hide_a_later_unleased_picture_refusal() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, mut client) = lab.pair().await.unwrap();
    let state = State::default();
    state.interruptions.set(Some(0));
    let mut sink = Sink(host.owner.listener, &state);
    let (result, ()) = tokio::join!(host.run_desktop(pending(), || {}, &mut sink), async {
        let old = hold(&mut client).await;
        state.interruptions.set(Some(1));
        state.pause_on_release.set(true);
        state.suspended.set(true);
        assert_eq!(
            client.receive().await.unwrap(),
            ClientUpdate::InputReceipt(InputReceipt::DesktopPaused(old, 97))
        );
        // The lease's cleanup snapshot is sticky. The desktop returned,
        // but the new picture expired before the first manual re-entry.
        state.desktop_returned.set(true);
        assert!(state.desktop_paused.get());
        client.enter_focus().await.unwrap();
        assert_eq!(
            timeout(Duration::from_millis(200), client.receive())
                .await
                .unwrap()
                .unwrap(),
            ClientUpdate::InputReceipt(InputReceipt::PictureUnavailable)
        );
        assert!(client.lease_id().is_none());
        assert_eq!(state.releases.get(), 1);
        state.suspended.set(false);
        assert_ne!(focus(&mut client).await, old);
        client.disconnect_view().await.unwrap();
    });
    result.unwrap();
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn desktop_pause_fences_old_input_through_cleanup_and_requires_fresh_entry() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, mut client) = lab.pair().await.unwrap();
    let state = State::default();
    let mut sink = Sink(host.owner.listener, &state);
    let (result, ()) = tokio::join!(host.run_desktop(pending(), || {}, &mut sink), async {
        for during_cleanup in [false, true] {
            let id = hold(&mut client).await;
            state.desktop_paused.set(!during_cleanup);
            state.pause_on_release.set(during_cleanup);
            state.suspended.set(true);
            assert_eq!(
                client.receive().await.unwrap(),
                ClientUpdate::InputReceipt(InputReceipt::DesktopPaused(id, 97))
            );
            assert_eq!(state.held.get(), None);
            assert!(client.input_scope().is_none());
            assert_eq!(client.last_interactive_release(), None);
            state.suspended.set(false);
        }
        let id = hold(&mut client).await;
        state.suspended.set(true);
        assert_eq!(
            client.receive().await.unwrap(),
            ClientUpdate::InputReceipt(InputReceipt::Released(id))
        );
        assert_eq!(state.releases.get(), 3);
        client.disconnect_view().await.unwrap();
    });
    result.unwrap();
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn desktop_pause_during_effect_precedes_queued_input_and_renewal() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, mut client) = lab.pair().await.unwrap();
    let state = State::default();
    let mut sink = Sink(host.owner.listener, &state);
    let (result, ()) = tokio::join!(host.run_desktop(pending(), || {}, &mut sink), async {
        let id = hold(&mut client).await;
        state.pause_on_apply.set(true);
        send(&mut client, InputEvent::Pointer { x: 21, y: 40 }).await;
        send(&mut client, InputEvent::Down(BUTTON)).await;
        client.heartbeat().await.unwrap();
        assert_eq!(
            client.receive().await.unwrap(),
            ClientUpdate::InputReceipt(InputReceipt::DesktopPaused(id, 97))
        );
        assert_eq!(state.releases.get(), 1);
        state.suspended.set(false);
        assert_ne!(focus(&mut client).await, id);
        assert_eq!(state.events.borrow().len(), 1);
        assert_eq!(state.held.get(), None);
        client.disconnect_view().await.unwrap();
    });
    result.unwrap();
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn desktop_switch_during_release_or_watchdog_is_not_an_ordinary_gap() {
    for voluntary in [true, false] {
        let lab = InputLab::new_interactive().unwrap();
        let (host, mut client) = lab.pair().await.unwrap();
        let state = State::default();
        let mut sink = Sink(host.owner.listener, &state);
        let (result, ()) = tokio::join!(host.run_desktop(pending(), || {}, &mut sink), async {
            let id = hold(&mut client).await;
            state.pause_on_release.set(true);
            if voluntary {
                client.leave_focus().await.unwrap();
            } else {
                sleep(Duration::from_millis(LEASE_TIMEOUT_MS + 100)).await;
            }
            assert_eq!(
                client.receive().await.unwrap(),
                ClientUpdate::InputReceipt(InputReceipt::DesktopPaused(id, 97))
            );
            assert!(client.last_interactive_release().is_none());
            assert!(client.input_scope().is_none());
            assert_eq!(state.releases.get(), 1);
            assert_ne!(focus(&mut client).await, id);
            client.disconnect_view().await.unwrap();
        });
        result.unwrap();
        lab.shutdown().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn timeout_racing_an_ordered_release_is_not_a_confirmation() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, mut client) = lab.pair().await.unwrap();
    let state = State::default();
    let mut sink = Sink(host.owner.listener, &state);
    let (result, ()) = tokio::join!(host.run_interactive(pending(), || {}, &mut sink), async {
        hold(&mut client).await;
        sleep(Duration::from_millis(LEASE_TIMEOUT_MS + 100)).await;
        assert_eq!(state.releases.get(), 1);
        client.leave_focus().await.unwrap();
        assert_eq!(client.receive().await.unwrap(), ClientUpdate::Ignored);
        assert_eq!(client.last_interactive_release(), None);
        hold(&mut client).await;
        state.veto.set(true);
        assert!(
            timeout(Duration::from_millis(150), client.receive())
                .await
                .unwrap()
                .is_err()
        );
        assert_eq!(state.releases.get(), 2);
        client.shutdown().await.unwrap();
    });
    assert!(matches!(result, Err(SessionFailure::HostInputIneligible)));
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn cancellation_before_first_poll_revokes_before_retirement() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    let listener = host.owner.listener;
    let token = host.owner.token();
    let state = State::default();
    let mut sink = Sink(listener, &state);
    drop(host.run_interactive(
        pending(),
        || {
            assert!(listener.state().authority.info(token).is_ok());
            state.revoked.set(true);
        },
        &mut sink,
    ));
    assert!(state.revoked.get());
    assert!(listener.state().authority.info(token).is_err());
    client.shutdown().await.unwrap();
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn owner_cancellation_drains_before_retirement() {
    let lab = InputLab::new_interactive().unwrap();
    let (host, mut client) = lab.pair().await.unwrap();
    let listener = host.owner.listener;
    let token = host.owner.token();
    let state = State::default();
    let mut sink = Sink(listener, &state);
    tokio::select! {
        result = host.run_interactive(pending(), || {
            assert!(listener.state().authority.info(token).is_ok());
            state.revoked.set(true);
        }, &mut sink) => panic!("premature end: {result:?}"),
        _ = hold(&mut client) => {}
    }
    assert!(state.revoked.get());
    assert_eq!(state.releases.get(), 1);
    assert!(listener.state().authority.info(token).is_err());
    client.shutdown().await.unwrap();
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn failed_effect_or_drain_retires_without_receipt() {
    for fail_delivery in [true, false] {
        let lab = InputLab::new_interactive().unwrap();
        let (host, mut client) = lab.pair().await.unwrap();
        let listener = host.owner.listener;
        let state = State::default();
        let mut sink = Sink(listener, &state);
        let (result, ()) = tokio::join!(host.run_interactive(pending(), || {}, &mut sink), async {
            let id = focus(&mut client).await;
            state.refuse_delivery.set(fail_delivery);
            send(&mut client, InputEvent::Down(KEY)).await;
            if !fail_delivery {
                renew(&mut client, id).await;
                state.refuse_cleanup.set(true);
                client.leave_focus().await.unwrap();
            }
            assert!(client.receive().await.is_err());
            assert_eq!(client.last_interactive_release(), None);
            client.shutdown().await.unwrap();
        });
        assert_eq!(state.releases.get(), 1);
        if fail_delivery {
            assert!(matches!(result, Err(SessionFailure::InputFailed)));
        } else {
            assert!(matches!(result, Err(SessionFailure::InputReleaseFailed)));
            assert!(listener.state().has_debt());
        }
        lab.shutdown().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn profile_mismatch_is_rejected_before_admission_or_video() {
    for (host_mode, client_mode, offered) in [
        (ControlIdle::Interactive, ControlIdle::ViewOnly, CAP_VIDEO),
        (
            ControlIdle::ViewOnly,
            ControlIdle::Interactive,
            CAP_VIDEO | CAP_INPUT,
        ),
        (
            ControlIdle::Interactive,
            ControlIdle::InputLab,
            CAP_VIDEO | CAP_INPUT,
        ),
        (
            ControlIdle::Interactive,
            ControlIdle::Interactive,
            CAP_VIDEO,
        ),
        (
            ControlIdle::Interactive,
            ControlIdle::Interactive,
            CAP_INPUT,
        ),
    ] {
        let (host, host_pin) = memory::identity(Role::Host).unwrap();
        let (client, client_pin) = memory::identity(Role::Client).unwrap();
        let mut config = config(&host, &client_pin);
        config.capabilities = host_mode.view_capabilities().unwrap();
        let opening = ClientOpening::new(config.expected_peer, config.local, offered).unwrap();
        let (paired, endpoint) =
            memory::endpoints_with_alpn(&host, &client_pin, Duration::ZERO, host_mode.alpn())
                .unwrap();
        let listener = SessionListener::bind_paired(config, host_mode, || Ok(paired)).unwrap();
        let mut tls = client_config_with_alpn(&client, &host_pin, client_mode.alpn()).unwrap();
        tls.transport_config(view_transport(Role::Client, client_mode.alpn()));
        let (accept, dial) = tokio::join!(
            listener.accept(),
            ClientConnection::connect_endpoint(endpoint, memory::HOST, opening, tls, client_mode)
        );
        assert!(accept.is_err() && dial.is_err());
        if host_mode.alpn() != client_mode.alpn() && client_mode.view_capabilities().is_some() {
            assert!(matches!(dial, Err(SessionFailure::Handshake(_))));
        }
        assert!(!listener.state().has_debt());
    }
}

#[tokio::test(start_paused = true)]
async fn interactive_dial_rejects_view_only_welcome_on_matching_tls() {
    let (host, host_pin) = memory::identity(Role::Host).unwrap();
    let (client, client_pin) = memory::identity(Role::Client).unwrap();
    let (paired, endpoint) =
        memory::endpoints_with_alpn(&host, &client_pin, Duration::ZERO, INTERACTIVE_ALPN).unwrap();
    let mut tls = client_config_with_alpn(&client, &host_pin, INTERACTIVE_ALPN).unwrap();
    tls.transport_config(view_transport(Role::Client, INTERACTIVE_ALPN));
    let profile = config(&client, &host_pin);
    let opening =
        ClientOpening::new(profile.local, profile.expected_peer, profile.capabilities).unwrap();
    let ((), dial) = tokio::join!(
        async {
            let connection = paired.accept().await.unwrap().unwrap();
            let (mut send, mut receive) = connection.accept_bi().await.unwrap();
            let (_, open) = read_control(&mut receive, ControlIdle::Standard)
                .await
                .unwrap();
            assert!(matches!(open, Control::Open { capabilities, .. }
                if capabilities == CAP_VIDEO | CAP_INPUT));
            let welcome = Control::Welcome {
                version: union_core::PROTOCOL_VERSION,
                instance: profile.expected_peer,
                session: [4; 16],
                capabilities: CAP_VIDEO,
            };
            let frame =
                EncodedControl::new(INITIAL_GENERATION, HANDSHAKE_SEQUENCE, welcome).unwrap();
            send.write_all(frame.as_slice()).await.unwrap();
            connection.closed().await;
        },
        ClientConnection::connect_endpoint(
            endpoint,
            memory::HOST,
            opening,
            tls,
            ControlIdle::Interactive,
        )
    );
    assert!(matches!(
        dial,
        Err(SessionFailure::Authority(SessionError::CapabilityDenied))
    ));
}

#[tokio::test(start_paused = true)]
async fn failed_drain_prevents_terminal_and_successor_publication() {
    for rollover in [false, true] {
        let lab = InputLab::new_interactive().unwrap();
        let (host, mut client) = lab.pair().await.unwrap();
        let state = State::default();
        let mut sink = Sink(host.owner.listener, &state);
        let control = host.control();
        let (finish, finished) = oneshot::channel();
        let (result, ()) = tokio::join!(
            host.run_interactive(async { finished.await.ok() }, || {}, &mut sink),
            async {
                hold(&mut client).await;
                state.refuse_cleanup.set(true);
                if rollover {
                    control.advance_generation().unwrap();
                } else {
                    finish.send(report(client.info().session)).unwrap();
                }
                assert!(client.receive().await.is_err());
                assert_eq!(
                    control.status().snapshot().info.generation,
                    INITIAL_GENERATION
                );
                client.shutdown().await.unwrap();
            }
        );
        assert!(matches!(result, Err(SessionFailure::InputReleaseFailed)));
        assert_eq!(state.releases.get(), 1);
        lab.shutdown().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn interactive_and_logical_drivers_cannot_be_interchanged() {
    let lab = InputLab::new().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    assert!(!client.is_fresh_interactive());
    let state = State::default();
    let mut sink = Sink(host.owner.listener, &state);
    assert!(matches!(
        host.run_interactive(pending(), || {}, &mut sink).await,
        Err(SessionFailure::Authority(SessionError::CapabilityDenied))
    ));
    client.shutdown().await.unwrap();
    lab.shutdown().await.unwrap();
    let lab = InputLab::new_interactive().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    assert!(matches!(
        host.run_logical(&mut LogicalDesktop::default(), pending(), || true)
            .await,
        Err(SessionFailure::Authority(SessionError::CapabilityDenied))
    ));
    client.shutdown().await.unwrap();
    lab.shutdown().await.unwrap();
}
