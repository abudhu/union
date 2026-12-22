//! Ordinary structural encoder records over owned, authenticated localhost.
//! No native encoder, decoder, files, credentials, or packet fault fixtures.
use std::time::Duration;
use union_core::{
    session::ClientUpdate,
    video::{AuMeta, ColorMatrix, ColorRange, ConfigMeta, Record, VideoReceiver},
    wire::CAP_VIDEO,
};
use union_host_windows::{
    stream::{GenerationConfig, Stamp},
    writer::ProducerWriter,
};
use union_net::{
    ClientConnection, DataKind, Identity, PeerCertificate, Role, SessionConfig, SessionListener,
    VideoClock,
};

// The same small progressive Baseline headers as the producer's syntax tests.
const SPS: &[u8] = &[
    0x67, 0x42, 0, 0x28, 0xda, 2, 0x80, 0xb6, 0x9a, 0x80, 0x80, 0x80, 0x81,
];
const PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
const IDR: &[u8] = &[0x65, 0xb8, 0x4a, 0x80];
const P: &[u8] = &[0x41, 0xe3, 0x95];
const DURATION_US: u32 = 33_333;

fn annex(nals: &[&[u8]]) -> Vec<u8> {
    nals.iter()
        .flat_map(|nal| [0, 0, 0, 1].into_iter().chain(nal.iter().copied()))
        .collect()
}

#[tokio::test]
async fn owned_loopback_preserves_bootstrap_and_following_au() {
    owned_loopback(false).await;
}

#[tokio::test]
async fn owned_loopback_publishes_capped_successor_bootstrap() {
    owned_loopback(true).await;
}

async fn owned_loopback(successor: bool) {
    tokio::time::timeout(Duration::from_secs(8), async {
        let host_id = Identity::generate(Role::Host).unwrap();
        let client_id = Identity::generate(Role::Client).unwrap();
        let enroll = |id: &Identity| {
            let cert = id.public_peer();
            PeerCertificate::import(cert.role(), &cert.export())
                .unwrap()
                .confirm(cert.fingerprint())
                .unwrap()
        };
        let host_pin = enroll(&host_id);
        let listener = SessionListener::bind_loopback(
            &host_id,
            &enroll(&client_id),
            SessionConfig {
                local: [1; 16],
                expected_peer: [2; 16],
                capabilities: CAP_VIDEO,
            },
        )
        .unwrap();
        let (host, mut client) = tokio::try_join!(
            listener.accept(),
            ClientConnection::connect(
                listener.local_addr().unwrap(),
                &client_id,
                &host_pin,
                SessionConfig {
                    local: [2; 16],
                    expected_peer: [1; 16],
                    capabilities: CAP_VIDEO,
                }
            ),
        )
        .unwrap();
        assert_eq!(host.info(), client.info());
        let data = host.data();
        let command = host.control();
        let mut status = command.status();
        let run = host.run();
        tokio::pin!(run);
        let lane = if successor {
            command.advance_generation().unwrap();
            tokio::select! {
                result = &mut run => panic!("host ended before advancing: {result:?}"),
                () = async {
                    status.wait_for(|snap| snap.info.generation == 2).await.unwrap();
                    assert_eq!(client.receive().await.unwrap(), ClientUpdate::GenerationChanged);
                } => {}
            }
            data.open_video_with_bootstrap_deadline(
                tokio::time::Instant::now() + Duration::from_secs(2),
            )
            .await
            .unwrap()
        } else {
            data.open(DataKind::Video).await.unwrap()
        };
        let (finished, wait_finished) = tokio::sync::oneshot::channel();
        // Poll the authenticated writer on a different thread with a timer-only
        // runtime, just as the Windows owner does between blocking COM calls.
        // Bound and join it; it never creates or owns an endpoint.
        let send = tokio::task::spawn_blocking(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap()
                .block_on(async {
                    tokio::time::timeout(Duration::from_secs(3), async {
                        let clock = VideoClock::new();
                        let mut writer = ProducerWriter::bind(lane, clock).unwrap();
                        let scope = writer.scope();
                        let mut encoder_config =
                            GenerationConfig::new(scope.video_generation, 640, 352).unwrap();
                        let mut expected = Vec::new();
                        for (sequence, nals) in
                            [&[SPS, PPS, IDR][..], &[P][..]].into_iter().enumerate()
                        {
                            let stamp = Stamp {
                                capture_us: clock.now_us().unwrap(),
                                duration_us: DURATION_US,
                            };
                            assert_eq!(writer.begin(stamp).unwrap(), sequence as u64);
                            writer.check_submission().unwrap();
                            let produced = encoder_config
                                .sample(sequence as u64, stamp, &annex(nals), Some(sequence == 0))
                                .unwrap();
                            writer.publish(produced).await.unwrap();
                            expected.push(AuMeta {
                                generation: scope.video_generation,
                                sequence: sequence as u64,
                                config_id: 1,
                                capture_us: stamp.capture_us,
                                duration_us: stamp.duration_us,
                                keyframe: sequence == 0,
                            });
                        }
                        writer.finish().await.unwrap();
                        finished.send(()).unwrap();
                        (scope, expected)
                    })
                    .await
                    .expect("bounded writer owner")
                })
        });
        let receive = async {
            let mut reader = client.data().accept().await.unwrap().into_video().unwrap();
            let scope = reader.scope();
            assert_eq!(scope.video_generation, if successor { 2 } else { 1 });
            let mut receiver = VideoReceiver::new(scope).unwrap();
            let header = reader.receive().await.unwrap().unwrap();
            let Record::Config(config) = header.record() else {
                panic!("expected config before sequence zero")
            };
            assert_eq!(
                config.meta(),
                ConfigMeta {
                    generation: scope.video_generation,
                    config_id: 1,
                    width: 640,
                    height: 352,
                    range: ColorRange::Limited,
                    matrix: ColorMatrix::Bt709
                }
            );
            assert_eq!((config.sps(), config.pps()), (SPS, PPS));
            receiver.install_config(header.scope(), config).unwrap();
            let mut metadata = Vec::new();
            for expected in [
                b"\0\0\0\x04\x65\xb8\x4a\x80".as_slice(),
                b"\0\0\0\x03\x41\xe3\x95",
            ] {
                let record = reader.receive().await.unwrap().unwrap();
                let Record::AccessUnit(au) = record.record() else {
                    panic!("expected AU")
                };
                assert_eq!(au.avcc(), expected);
                receiver.accept(record.scope(), au).unwrap();
                metadata.push(au.meta());
            }
            wait_finished.await.unwrap(); // QUIC acknowledges FIN independently of the application EOF read.
            assert!(reader.receive().await.unwrap().is_none());
            receiver.retire(scope).unwrap();
            client.shutdown().await.unwrap();
            (scope, metadata)
        };
        let (sent, received, host_run) = tokio::join!(send, receive, run);
        host_run.unwrap();
        listener.shutdown().await.unwrap();
        assert_eq!(sent.unwrap(), received);
    })
    .await
    .expect("bounded owned loopback");
}
