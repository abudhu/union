//! Exercise the real Mac route, scoped writes, authenticated host and media
//! stream without a system socket, AppKit event, native input or live image.
#![cfg(target_os = "macos")]

use std::{future::pending, time::Duration};
use tokio::time::{sleep, timeout};
use union_client_macos::interaction::{Event, Modifiers, interaction};
use union_core::{
    focus::{LocalFocus, LocalFocusEpisode},
    lease::{HeldInput, Key, MouseButton},
    video::{
        AccessUnit, AuMeta, CodecConfig, ColorMatrix, ColorRange, ConfigMeta, Record, VideoSender,
    },
};
use union_net::{DataKind, HostRunOutcome, InputLab, LogicalDesktop, VideoClock};

fn inside(id: u64) -> LocalFocus {
    LocalFocus {
        inside_video: true,
        owned_episode: Some(LocalFocusEpisode(id)),
        native_drag: false,
    }
}

const SHIFT: HeldInput = HeldInput::Key(Key {
    scan: 0x2a,
    extended: false,
});
const A: HeldInput = HeldInput::Key(Key {
    scan: 0x1e,
    extended: false,
});
const LEFT: HeldInput = HeldInput::Button(MouseButton::Left);
const DOWN: Event = Event::Key {
    code: 0,
    pressed: true,
};
const UP: Event = Event::Key {
    code: 0,
    pressed: false,
};

async fn until(mut reached: impl FnMut() -> bool) {
    timeout(Duration::from_millis(100), async {
        while !reached() {
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("state change did not reach the other owner");
}

#[tokio::test(start_paused = true)]
async fn driver_never_inherits_a_pending_or_previously_released_request() {
    for cancel in [false, true] {
        let lab = InputLab::new().unwrap();
        let (host, mut client) = lab.pair().await.unwrap();
        client.enter_focus().await.unwrap();
        if cancel {
            client.leave_focus().await.unwrap();
        }
        assert!(client.lease_id().is_none());
        assert!(matches!(
            interaction(client),
            Err(union_net::SessionFailure::LocalInputVeto)
        ));
        drop(host);
        lab.shutdown().await.unwrap();
    }

    let lab = InputLab::new().unwrap();
    let (host, mut client) = lab.pair().await.unwrap();
    let mut desktop = LogicalDesktop::default();
    let (_, ()) = tokio::join!(host.run_logical(&mut desktop, pending(), || true), async {
        client.enter_focus().await.unwrap();
        assert_eq!(
            client.receive().await.unwrap(),
            union_core::session::ClientUpdate::Acquired
        );
        client.leave_focus().await.unwrap();
        assert_eq!(
            client.receive().await.unwrap(),
            union_core::session::ClientUpdate::Ignored
        );
        assert!(matches!(
            interaction(client),
            Err(union_net::SessionFailure::LocalInputVeto)
        ));
    });
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn input_progresses_while_video_is_blocked_and_leaving_keeps_video_alive() {
    let lab = InputLab::new().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    let outgoing = host.data();
    let incoming = client.data();
    let (mut input, driver) = interaction(client).unwrap();
    let mut desktop = LogicalDesktop::default();
    let observer = desktop.observer();
    let scenario = async {
        let local = inside(1);
        assert!(input.hover_enter(local));
        assert!(!input.submit(local, Modifiers::NONE, DOWN));
        until(|| input.ready()).await;
        assert_eq!(observer.snapshot().events, 0);
        let clock = VideoClock::new();
        let mut writer = outgoing
            .open(DataKind::Video)
            .await
            .unwrap()
            .into_video(clock)
            .unwrap();
        let mut sender = VideoSender::new(writer.scope()).unwrap();
        let config = CodecConfig::new(
            ConfigMeta {
                generation: 1,
                config_id: 1,
                width: 2496,
                height: 1664,
                range: ColorRange::Limited,
                matrix: ColorMatrix::Bt709,
            },
            &[0x67, 66, 0, 31],
            &[0x68, 1],
        )
        .unwrap();
        let stamp = clock.now_us().unwrap();
        let mut avcc = vec![1; 422_539];
        avcc[..4].copy_from_slice(&422_535u32.to_be_bytes());
        avcc[4] = 0x65;
        let picture = AccessUnit::new(
            AuMeta {
                generation: 1,
                sequence: 0,
                config_id: 1,
                capture_us: stamp,
                duration_us: 33_333,
                keyframe: true,
            },
            &avcc,
        )
        .unwrap();
        writer
            .send_bootstrap_config(&mut sender, config, stamp)
            .await
            .unwrap();
        let ticket = writer
            .reserve_bootstrap(&mut sender, stamp)
            .unwrap()
            .unwrap();
        let publish = writer.send_au(&mut sender, ticket, picture);
        tokio::pin!(publish);
        assert!(
            timeout(Duration::from_millis(10), &mut publish)
                .await
                .is_err()
        );
        let controls = async {
            for x in 0..512 {
                assert!(input.submit(local, Modifiers::NONE, Event::Pointer { x, y: 100 }));
            }
            assert!(input.submit(
                local,
                Modifiers::NONE,
                Event::Button {
                    button: MouseButton::Left,
                    pressed: true,
                    x: 600,
                    y: 101
                }
            ));
            assert!(input.submit(local, Modifiers::NONE, Event::Pointer { x: 900, y: 102 }));
            assert!(input.submit(
                local,
                Modifiers::LEFT_SHIFT,
                Event::Key {
                    code: 0x38,
                    pressed: true
                }
            ));
            assert!(input.submit(local, Modifiers::LEFT_SHIFT, DOWN));
            until(|| observer.snapshot().is_held(A)).await;
            let held = observer.snapshot();
            assert!(held.is_held(LEFT) && held.is_held(SHIFT));
            assert_eq!(held.pointer, Some((900, 102)));
            assert_eq!(held.last_button_position, Some((600, 101)));
            assert!(held.events <= 6, "adjacent motion was not coalesced");
            assert!(input.submit(local, Modifiers::LEFT_SHIFT, UP));
            until(|| observer.snapshot().releases == 1).await;
            assert!(input.ready());
            input.observe(LocalFocus {
                inside_video: false,
                ..local
            });
            assert!(!input.ready());
            assert!(!input.submit(local, Modifiers::NONE, DOWN));
            until(|| observer.snapshot().cleanup_releases == 2).await;
            assert_eq!(observer.snapshot().held_count(), 0);
        };
        tokio::select! {
            result=&mut publish => panic!("unread picture did not remain blocked: {result:?}"),
            ()=controls => (),
        }
        let (write, ()) = tokio::join!(publish, async {
            let mut reader = incoming.accept().await.unwrap().into_video().unwrap();
            assert_eq!(
                reader.receive().await.unwrap().unwrap().record(),
                Record::Config(config)
            );
            assert_eq!(
                reader.receive().await.unwrap().unwrap().record(),
                Record::AccessUnit(picture)
            );
        });
        write.unwrap();
        let next = inside(2);
        assert!(input.hover_enter(next));
        until(|| input.ready()).await;
        assert!(input.submit(next, Modifiers::NONE, DOWN));
        until(|| observer.snapshot().is_held(A)).await;
        input.observe(LocalFocus {
            owned_episode: None,
            ..next
        });
        assert!(!input.ready());
        until(|| observer.snapshot().cleanup_releases == 3).await;
        drop(input);
    };
    let (result, drive, ()) = tokio::join!(
        host.run_logical(&mut desktop, pending(), || true),
        driver.run(),
        scenario
    );
    drive.unwrap();
    assert_eq!(result.unwrap(), HostRunOutcome::ControlEnded);
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn heartbeat_holds_across_idle_and_display_change_requires_fresh_entry() {
    let lab = InputLab::new().unwrap();
    let (host, client) = lab.pair().await.unwrap();
    let control = host.control();
    let mut status = control.status();
    let mut desktop = LogicalDesktop::default();
    let observer = desktop.observer();
    let (mut input, driver) = interaction(client).unwrap();
    let scenario = async {
        assert!(input.hover_enter(inside(1)));
        until(|| input.ready()).await;
        assert!(input.submit(inside(1), Modifiers::NONE, DOWN));
        until(|| observer.snapshot().is_held(A)).await;
        sleep(Duration::from_secs(18)).await;
        assert!(input.ready());
        assert!(status.snapshot().heartbeats >= 18);
        assert!(observer.snapshot().is_held(A));
        control.advance_generation().unwrap();
        until(|| !input.ready()).await;
        assert_eq!(observer.snapshot().cleanup_releases, 1);
        assert!(!input.submit(inside(1), Modifiers::NONE, UP));
        assert!(!input.hover_enter(inside(1)));
        let next = inside(2);
        assert!(input.hover_enter(next));
        until(|| input.ready()).await;
        assert!(input.submit(
            next,
            Modifiers::LEFT_CONTROL,
            Event::Key {
                code: 0x3b,
                pressed: true
            }
        ));
        let chord = Modifiers::LEFT_CONTROL | Modifiers::LEFT_OPTION;
        assert!(input.submit(
            next,
            chord,
            Event::Key {
                code: 0x3a,
                pressed: true
            }
        ));
        until(|| observer.snapshot().held_count() == 2).await;
        let events = observer.snapshot().events;
        assert!(!input.submit(
            next,
            chord,
            Event::Key {
                code: 0x35,
                pressed: true
            }
        ));
        assert!(!input.ready());
        until(|| observer.snapshot().held_count() == 0).await;
        assert_eq!(
            observer.snapshot().events,
            events,
            "local pause forwarded Escape"
        );
        drop(input);
    };
    let (result, drive, ()) = tokio::join!(
        host.run_logical(&mut desktop, pending(), || true),
        driver.run(),
        scenario
    );
    drive.unwrap();
    assert_eq!(result.unwrap(), HostRunOutcome::ControlEnded);
    lab.shutdown().await.unwrap();
}
