// Real Quinn endpoints and Union records over a lossless, virtual-time path.
// No sockets or native I/O. Exercise both local acceptance *and* peer delivery:
// a larger send queue alone must not turn an undelivered picture into a pass.
use super::*;
use crate::{DataKind, DataStreams, VideoClock};
use std::time::Duration;
use tokio::time::{Instant, timeout};
use union_core::{
    session::SessionInfo,
    video::{
        AccessUnit, AuMeta, CodecConfig, ColorMatrix, ColorRange, ConfigMeta, Record, VideoCodec,
        VideoSender,
    },
    wire::{CAP_INPUT, CAP_VIDEO},
};

// Structural pictures only. No native decoder runs in the virtual-time transport.
fn config(generation: u64, codec: VideoCodec) -> CodecConfig<'static> {
    let meta = ConfigMeta {
        generation,
        config_id: 1,
        width: 2496,
        height: 1664,
        range: ColorRange::Limited,
        matrix: ColorMatrix::Bt709,
    };
    match codec {
        VideoCodec::H264 => CodecConfig::new(meta, &[0x67, 66, 0, 31], &[0x68, 1]),
        VideoCodec::Hevc => CodecConfig::hevc(meta, &[64, 1, 8], &[66, 1, 8], &[68, 1, 8]),
    }
    .unwrap()
}

fn initial_idr(meta: AuMeta, codec: VideoCodec) -> AccessUnit<'static> {
    match codec {
        VideoCodec::H264 => AccessUnit::new(meta, &[0, 0, 0, 2, 0x65, 0x80]),
        VideoCodec::Hevc => AccessUnit::hevc(meta, &[0, 0, 0, 3, 38, 1, 0xac]),
    }
    .unwrap()
}

async fn flight(
    delay: Duration,
    read: bool,
    size: usize,
    alpn: &[u8],
    successor: bool,
    codec: VideoCodec,
) -> (Duration, Duration) {
    let (host_id, host_pin) = memory::identity(Role::Host).unwrap();
    let (viewer_id, viewer_pin) = memory::identity(Role::Client).unwrap();
    let (host, viewer) = memory::endpoints_with_alpn(&host_id, &viewer_pin, delay, alpn).unwrap();
    let mut client = client_config_with_alpn(&viewer_id, &host_pin, alpn).unwrap();
    client.transport_config(view_transport(Role::Client, alpn));
    let (sending, receiving) = tokio::join!(
        async { host.accept().await.unwrap().unwrap() },
        viewer
            .connect_with(client, memory::HOST.into(), Role::Host.dns_name())
            .unwrap()
    );
    let receiving = receiving.unwrap();
    let binding = SessionInfo {
        session: [3; 16],
        generation: 1,
        capabilities: if alpn == INTERACTIVE_ALPN {
            CAP_VIDEO | CAP_INPUT
        } else {
            CAP_VIDEO
        },
    };
    let outgoing = DataStreams::new(&sending, Role::Host, binding, alpn);
    let incoming = DataStreams::new(&receiving, Role::Client, binding, alpn);
    let clock = VideoClock::new();
    let generation = if successor { 2 } else { 1 };
    let lane = if successor {
        // Leave the old stream full and reset it before opening the
        // replacement on the very same Quinn connection.
        let mut old = outgoing
            .open(DataKind::Video)
            .await
            .unwrap()
            .into_video(clock)
            .unwrap();
        let mut old_sender = VideoSender::new(old.scope()).unwrap();
        let config = config(1, codec);
        let stamp = clock.now_us().unwrap();
        old.send_bootstrap_config(&mut old_sender, config, stamp)
            .await
            .unwrap();
        let first = old
            .reserve_bootstrap(&mut old_sender, stamp)
            .unwrap()
            .unwrap();
        let meta = AuMeta {
            generation: 1,
            sequence: 0,
            config_id: 1,
            capture_us: stamp,
            duration_us: 16_667,
            keyframe: true,
        };
        let first_idr = initial_idr(meta, codec);
        old.send_au(&mut old_sender, first, first_idr)
            .await
            .unwrap();
        let mut reader = incoming.accept().await.unwrap().into_video().unwrap();
        assert_eq!(
            reader.receive().await.unwrap().unwrap().record(),
            Record::Config(config)
        );
        assert_eq!(
            reader.receive().await.unwrap().unwrap().record(),
            Record::AccessUnit(first_idr)
        );
        let bytes = keyframe(1_773_034, codec);
        let capture_us = clock.now_us().unwrap();
        old_sender.offer(old.scope(), capture_us, ()).unwrap();
        let ticket = old_sender
            .submit(old.scope(), capture_us)
            .unwrap()
            .unwrap()
            .0;
        let idr = picture(
            codec,
            AuMeta {
                sequence: ticket.sequence(),
                capture_us,
                ..meta
            },
            &bytes,
        )
        .unwrap();
        assert!(
            timeout(
                Duration::from_nanos(188_267_900),
                old.send_au(&mut old_sender, ticket, idr)
            )
            .await
            .is_err()
        );
        assert!(old.pending_au_progress().unwrap().pending_polls > 0);
        drop(old);
        old_sender.release_retired(ticket).unwrap();
        outgoing.fence_generation(2);
        outgoing.publish_generation(2, || {});
        assert!(reader.receive().await.unwrap_err().is_retired_lane_reset());
        incoming.publish_generation(2, || {});
        outgoing
            .open_video_with_bootstrap_deadline(Instant::now() + Duration::from_secs(5))
            .await
            .unwrap()
    } else {
        outgoing.open(DataKind::Video).await.unwrap()
    };
    let mut writer = lane.into_video(clock).unwrap();
    let mut sender = VideoSender::new(writer.scope()).unwrap();
    let config = config(generation, codec);
    let avcc = keyframe(size, codec);
    let stamp = clock.now_us().unwrap();
    if successor {
        let spent_us = match codec {
            VideoCodec::H264 => 89_483,
            VideoCodec::Hevc => 117_534 + 7_342,
        };
        tokio::time::sleep(Duration::from_micros(spent_us)).await;
    }
    let mut start = Instant::now();
    let meta = AuMeta {
        generation,
        sequence: 0,
        config_id: 1,
        capture_us: stamp,
        duration_us: 33_333,
        keyframe: true,
    };
    writer
        .send_bootstrap_config(&mut sender, config, stamp)
        .await
        .unwrap();
    let ticket = writer
        .reserve_bootstrap(&mut sender, stamp)
        .unwrap()
        .unwrap();
    let mut established = None;
    let ticket = if alpn == INTERACTIVE_ALPN && !successor {
        // The failed large IDR followed an already delivered bootstrap.
        let first = initial_idr(meta, codec);
        writer.send_au(&mut sender, ticket, first).await.unwrap();
        let mut reader = incoming.accept().await.unwrap().into_video().unwrap();
        assert_eq!(
            reader.receive().await.unwrap().unwrap().record(),
            Record::Config(config)
        );
        assert_eq!(
            reader.receive().await.unwrap().unwrap().record(),
            Record::AccessUnit(first)
        );
        established = Some(reader);
        start = Instant::now();
        let capture = clock.now_us().unwrap();
        sender.offer(writer.scope(), capture, ()).unwrap();
        let ticket = sender.submit(writer.scope(), capture).unwrap().unwrap().0;
        if codec == VideoCodec::Hevc {
            tokio::time::sleep(Duration::from_micros(66_698 + 1_869)).await;
            start = Instant::now();
        }
        ticket
    } else {
        ticket
    };
    let idr = picture(
        codec,
        AuMeta {
            sequence: ticket.sequence(),
            capture_us: ticket.capture_us(),
            ..meta
        },
        &avcc,
    )
    .unwrap();
    let publish = writer.send_au(&mut sender, ticket, idr);
    if !read {
        tokio::pin!(publish);
        assert!(
            timeout(Duration::from_millis(150), &mut publish)
                .await
                .is_err(),
            "unread stream absorbed the entire AU"
        );
        // Keep the control path usable even while the peer holds unread video.
        let mut control = receiving.open_bi().await.unwrap();
        control.0.write_all(b"?").await.unwrap();
        let (mut reply, _) = sending.accept_bi().await.unwrap();
        reply.write_all(b"!").await.unwrap();
        let mut answer = [0];
        timeout(Duration::from_millis(50), control.1.read_exact(&mut answer))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(answer, *b"!");
        return (Duration::ZERO, Duration::ZERO);
    }
    tokio::join!(
        async {
            publish.await.expect("AU expired before acceptance");
            start.elapsed()
        },
        async {
            let mut reader = if let Some(reader) = established {
                reader
            } else {
                let mut reader = incoming.accept().await.unwrap().into_video().unwrap();
                let received = reader.receive().await.unwrap().unwrap();
                assert_eq!(received.record(), Record::Config(config));
                reader
            };
            let received = reader.receive().await.unwrap().unwrap();
            assert_eq!(received.record(), Record::AccessUnit(idr));
            start.elapsed()
        }
    )
}

fn picture(
    codec: VideoCodec,
    meta: AuMeta,
    data: &[u8],
) -> Result<AccessUnit<'_>, union_core::video::VideoError> {
    match codec {
        VideoCodec::H264 => AccessUnit::new(meta, data),
        VideoCodec::Hevc => AccessUnit::hevc(meta, data),
    }
}

fn keyframe(size: usize, codec: VideoCodec) -> Vec<u8> {
    let mut avcc = vec![1; size];
    avcc[..4].copy_from_slice(&((size - 4) as u32).to_be_bytes());
    match codec {
        VideoCodec::H264 => avcc[4] = 0x65,
        VideoCodec::Hevc => avcc[4..7].copy_from_slice(&[38, 1, 0xac]),
    }
    avcc
}

#[tokio::test(start_paused = true)]
async fn interactive_successor_after_stalled_keyframe_has_fresh_credit_and_reaches_peer() {
    // Synthetic constant delays, not an estimate of the failed trial's path.
    for ms in [4, 12, 37] {
        let (publish, receive) = flight(
            Duration::from_millis(ms),
            true,
            540_437,
            INTERACTIVE_ALPN,
            true,
            VideoCodec::H264,
        )
        .await;
        eprintln!("successor one_way={ms}ms accepted={publish:?} received={receive:?}");
        assert!(publish < Duration::from_nanos(160_404_900));
        if ms <= 12 {
            assert!(receive < Duration::from_nanos(160_404_900));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn view_bootstrap_delivers_large_idr_inside_remaining_source_budget() {
    for ms in [1, 2, 3, 4] {
        let (publish, receive) = flight(
            Duration::from_millis(ms),
            true,
            422_539,
            UNION_ALPN,
            false,
            VideoCodec::H264,
        )
        .await;
        eprintln!("one_way={ms}ms accepted={publish:?} received={receive:?}");
        let available = Duration::from_nanos(167_860_700);
        assert!(
            receive < available,
            "sender accepted at {publish:?}, viewer received at {receive:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn unread_view_keeps_backpressure_and_control_progress() {
    flight(
        Duration::from_millis(3),
        false,
        422_539,
        UNION_ALPN,
        false,
        VideoCodec::H264,
    )
    .await;
    flight(
        Duration::from_millis(3),
        false,
        1_773_034,
        INTERACTIVE_ALPN,
        false,
        VideoCodec::H264,
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn hevc_bursts_fit_remaining_age_on_lossless_interactive_path() {
    // Surface synthetic 24 Mbps, frame 60 and frame 0. Reserve preparation
    // and encoding separately; this is not an estimate of real Wi-Fi loss.
    for (size, spent_us, successor) in [
        (1_500_724, 66_698 + 1_869, false),
        (1_022_073, 117_534 + 7_342, true),
    ] {
        let (publish, receive) = flight(
            Duration::from_millis(4),
            true,
            size,
            INTERACTIVE_ALPN,
            successor,
            VideoCodec::Hevc,
        )
        .await;
        eprintln!(
            "HEVC size={size} successor={successor} accepted={publish:?} received={receive:?}"
        );
        assert!(
            receive + Duration::from_micros(spent_us)
                < Duration::from_micros(union_core::video::FRAME_AGE_LIMIT_US)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn interactive_keyframe_reaches_reader_within_remaining_publish_budget() {
    // Lossless virtual path, not a claim about the sampled final RTT.
    for ms in [2, 3, 4, 6] {
        let (publish, receive) = flight(
            Duration::from_millis(ms),
            true,
            1_845_492,
            INTERACTIVE_ALPN,
            false,
            VideoCodec::H264,
        )
        .await;
        eprintln!("interactive one_way={ms}ms accepted={publish:?} received={receive:?}");
        assert!(
            receive < Duration::from_nanos(192_714_900),
            "received at {receive:?}"
        );
    }
}
