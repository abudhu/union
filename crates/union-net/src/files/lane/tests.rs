use super::*;
use crate::files::{
    Limits, Phase,
    transfer::tests::{Demo, Temp, stage},
};
use crate::{DataKind, InputLab, InteractiveInput, VideoClock};
use union_core::{
    session::InputEvent,
    video::{
        AccessUnit, AuMeta, CodecConfig, ColorMatrix, ColorRange, ConfigMeta,
        Record as VideoRecord, VideoSender,
    },
};

const BOTH: Directions = Directions {
    send: true,
    receive: true,
};
struct Synthetic;
impl InteractiveInput for Synthetic {
    fn eligible(&mut self) -> bool {
        true
    }
    fn apply(&mut self, _: InputEvent, _: tokio::time::Instant) -> bool {
        panic!("no native input")
    }
    fn release(&mut self) -> bool {
        true
    }
}

#[tokio::test(start_paused = true)]
async fn file_clipboard_absent_grant_is_optional_and_control_stays_live() {
    let legacy = InputLab::new_video().unwrap();
    let (host, viewer) = legacy.pair().await.unwrap();
    assert!(host.data().file_sharing(BOTH).is_none());
    assert!(viewer.data().file_sharing(BOTH).is_none());
    drop((host, viewer));
    legacy.shutdown().await.unwrap();

    let lab = InputLab::new_interactive().unwrap();
    let (host, mut viewer) = lab.pair().await.unwrap();
    let mut lane = host.data().file_sharing(BOTH).unwrap();
    assert!(viewer.data().file_sharing(Directions::default()).is_none());
    assert!(host.data().file_sharing(BOTH).is_none());
    let mut sink = Synthetic;
    let (result, ()) = tokio::join!(
        host.run_desktop(std::future::pending(), || {}, &mut sink),
        async {
            let (stalled, ()) = tokio::join!(lane.negotiate(), async {
                for _ in 0..9 {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    viewer.desktop_pulse().await.unwrap();
                    viewer.receive().await.unwrap();
                }
            });
            assert!(matches!(stalled, Err(FileError::Timeout)));
            viewer.shutdown().await.unwrap();
        }
    );
    result.unwrap();
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn file_clipboard_partial_offer_and_missing_receipt_leave_control_and_video_independent() {
    for partial in [false, true] {
        let lab = InputLab::new_interactive().unwrap();
        let (host, mut viewer) = lab.pair().await.unwrap();
        let (hd, vd) = (host.data(), viewer.data());
        let host_permissions = Directions {
            send: true,
            receive: !partial,
        };
        let mut host_files = hd.file_sharing(host_permissions).unwrap();
        let mut viewer_files = vd.file_sharing(BOTH).unwrap();
        let (h, v) = tokio::try_join!(host_files.negotiate(), viewer_files.negotiate()).unwrap();
        assert_eq!(
            (h, v),
            (
                host_permissions,
                Directions {
                    send: !partial,
                    receive: true
                }
            )
        );
        let mut engine = FileEngine::new(v);
        let temp = Temp::new();
        let mut destination = FileEngine::new(h);
        if !partial {
            let id = engine
                .send(Box::new(Demo::new(&temp.0, &vec![42; Limits::CHUNK * 3])))
                .unwrap();
            for _ in 0..3 {
                tokio::try_join!(
                    host_files.exchange(&mut destination, || true),
                    viewer_files.exchange(&mut engine, || true)
                )
                .unwrap();
            }
            stage(&mut destination, id, temp.0.join("copy"), false);
            tokio::try_join!(
                host_files.exchange(&mut destination, || true),
                viewer_files.exchange(&mut engine, || true)
            )
            .unwrap();
            // The next turn emits a full chunk, not an idle keepalive. The
            // receiver stops reading before returning its corresponding turn.
        }
        let mut sink = Synthetic;
        let (result, ()) = tokio::join!(
            host.run_desktop(std::future::pending(), || {}, &mut sink),
            async {
                let stall = async {
                    let peer = host_files.stream.as_mut().unwrap();
                    if partial {
                        let generation = host_files.info.generation;
                        assert!(read(peer, generation, 0).await.unwrap().idle());
                        let header = Header::new(Kind::File, generation, 0, 21)
                            .unwrap()
                            .encode()
                            .unwrap();
                        peer.0.write_all(&header).await.unwrap();
                        peer.0.write_all(&[1, 0, 0]).await.unwrap();
                    }
                    // No additional file turns and no whole offer can be seen.
                    sleep(TURN + Duration::from_millis(2)).await;
                };
                let video_control = async {
                    let (writer, reader) =
                        tokio::try_join!(hd.open(DataKind::Video), vd.accept()).unwrap();
                    let clock = VideoClock::new();
                    let mut writer = writer.into_video(clock).unwrap();
                    let mut reader = reader.into_video().unwrap();
                    let config = CodecConfig::new(
                        ConfigMeta {
                            generation: 1,
                            config_id: 1,
                            width: 128,
                            height: 128,
                            range: ColorRange::Limited,
                            matrix: ColorMatrix::Bt709,
                        },
                        &[0x67, 66, 0, 31],
                        &[0x68, 1],
                    )
                    .unwrap();
                    let mut source = VideoSender::<()>::new(writer.scope()).unwrap();
                    let capture = clock.now_us().unwrap();
                    writer
                        .send_bootstrap_config(&mut source, config, capture)
                        .await
                        .unwrap();
                    assert_eq!(
                        reader.receive().await.unwrap().unwrap().record(),
                        VideoRecord::Config(config)
                    );
                    let mut picture = vec![0; 533 * 1024];
                    let len = picture.len() as u32 - 4;
                    picture[..4].copy_from_slice(&len.to_be_bytes());
                    picture[4..6].copy_from_slice(&[0x65, 0x80]);
                    let first = AccessUnit::new(
                        AuMeta {
                            generation: 1,
                            sequence: 0,
                            config_id: 1,
                            capture_us: capture,
                            duration_us: 33_333,
                            keyframe: true,
                        },
                        &picture,
                    )
                    .unwrap();
                    let ticket = writer
                        .reserve_bootstrap(&mut source, capture)
                        .unwrap()
                        .unwrap();
                    let (_, received) = tokio::try_join!(
                        writer.send_au(&mut source, ticket, first),
                        reader.receive()
                    )
                    .unwrap();
                    assert_eq!(received.unwrap().record(), VideoRecord::AccessUnit(first));
                    for _ in 0..3 {
                        viewer.desktop_pulse().await.unwrap();
                        viewer.receive().await.unwrap();
                        sleep(Duration::from_millis(400)).await;
                    }
                };
                let (result, (), ()) = tokio::join!(
                    viewer_files.exchange(&mut engine, || true),
                    stall,
                    video_control
                );
                assert!(matches!(result, Err(FileError::Timeout)));
                assert!(engine.offer().is_none());
                assert!(engine.received().is_none());
                if !partial {
                    assert_eq!(engine.upload().bytes, Limits::CHUNK as u64);
                    assert_eq!(destination.download().bytes, 0);
                }
                viewer.shutdown().await.unwrap();
            }
        );
        result.unwrap();
        lab.shutdown().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn file_clipboard_duplex_bytes_and_mid_chunk_retirement() {
    for cut in [None, Some("disconnect"), Some("generation")] {
        let lab = InputLab::new_interactive().unwrap();
        let (host, viewer) = lab.pair().await.unwrap();
        let mut h = host.data().file_sharing(BOTH).unwrap();
        let mut v = viewer.data().file_sharing(BOTH).unwrap();
        let (hp, vp) = tokio::try_join!(h.negotiate(), v.negotiate()).unwrap();
        let (mut he, mut ve) = (FileEngine::new(hp), FileEngine::new(vp));
        let (from_h, from_v) = (Temp::new(), Temp::new());
        let h_bytes = vec![57; Limits::CHUNK * 2 + 1];
        let v_bytes = vec![99; Limits::CHUNK * 3 + 67];
        let h_id = he.send(Box::new(Demo::new(&from_h.0, &h_bytes))).unwrap();
        let v_id = ve.send(Box::new(Demo::new(&from_v.0, &v_bytes))).unwrap();
        for _ in 0..3 {
            tokio::try_join!(h.exchange(&mut he, || true), v.exchange(&mut ve, || true)).unwrap();
        }
        let on_h = from_h.0.join("copy");
        let on_v = from_v.0.join("copy");
        stage(&mut he, v_id, on_h.clone(), false);
        stage(&mut ve, h_id, on_v.clone(), false);
        for _ in 0..3 {
            tokio::try_join!(h.exchange(&mut he, || true), v.exchange(&mut ve, || true)).unwrap();
        }
        assert!(he.download().bytes >= Limits::CHUNK as u64);
        assert!(ve.download().bytes >= Limits::CHUNK as u64);
        assert!(he.received().is_none() && ve.received().is_none());
        if let Some(cut) = cut {
            if cut == "generation" {
                let host_data = host.data();
                let client_data = viewer.data();
                client_data.fence_generation(2);
                host_data.fence_generation(2);
                assert!(!h.is_live() && !v.is_live());
                client_data.publish_generation(2, || {});
                host_data.publish_generation(2, || {});
                assert!(client_data.file_sharing(BOTH).is_none());
                assert!(host_data.file_sharing(BOTH).is_none());
                assert!(h.exchange(&mut he, || true).await.is_err());
            }
            drop(host);
            assert!(v.exchange(&mut ve, || true).await.is_err());
            drop((he, ve));
            assert!(!on_h.exists() && !on_v.exists());
        } else {
            for _ in 0..20 {
                tokio::try_join!(h.exchange(&mut he, || true), v.exchange(&mut ve, || true))
                    .unwrap();
                if he.upload().phase == Phase::Verified && ve.upload().phase == Phase::Verified {
                    break;
                }
            }
            assert_eq!(he.upload().phase, Phase::Verified);
            assert_eq!(ve.upload().phase, Phase::Verified);
            assert_eq!(
                std::fs::read(he.received().unwrap()[0].join("plain")).unwrap(),
                v_bytes
            );
            assert_eq!(
                std::fs::read(ve.received().unwrap()[0].join("plain")).unwrap(),
                h_bytes
            );
            drop(host);
        }
        drop(viewer);
        lab.shutdown().await.unwrap();
    }
}
