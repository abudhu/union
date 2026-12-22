mod common;

use common::{
    CLIENT, Fixture, LOOPBACK, frame,
    video::{config, start_receiver, start_sender},
    within,
};
use quinn::{ConnectionError, Endpoint};
use union_core::{PROTOCOL_VERSION, wire::Control};
use union_net::{ClientConnection, Reject, SessionFailure};

#[tokio::test]
async fn wrong_protocol_version_rejected_after_mutual_tls() {
    within(async {
        let fixture = Fixture::new(0);
        let endpoint = Endpoint::client(LOOPBACK).unwrap();
        let dial = async {
            let connection = fixture.dial_raw(&endpoint).await;
            let (mut send, _recv) = connection.open_bi().await.unwrap();
            let mut bytes = frame(Control::Open { version: PROTOCOL_VERSION, instance: CLIENT, capabilities: 0 }, 0, 0);
            // Keep the core header version valid; this changes only the postcard Open version.
            let version = &mut bytes[union_core::wire::HEADER_LEN + 1];
            assert_eq!(u16::from(*version), PROTOCOL_VERSION);
            *version += 1;
            send.write_all(&bytes).await.unwrap();
            assert!(matches!(connection.closed().await, ConnectionError::ApplicationClosed(close) if close.error_code.into_inner() == Reject::Version.code()));
        };
        let (result, ()) = tokio::join!(fixture.host.accept(), dial);
        assert!(matches!(result, Err(SessionFailure::Rejected(Reject::Version))));
        let (host, client) = tokio::join!(fixture.host.accept(), ClientConnection::connect(fixture.host.local_addr().unwrap(), &fixture.client, &fixture.pin, fixture.config));
        assert_eq!(host.unwrap().info(), client.unwrap().info());
    }).await;
}

#[tokio::test]
async fn second_application_session_does_not_replace_first() {
    within(async {
        let fixture = Fixture::new(union_core::wire::CAP_INPUT);
        let dial = || {
            ClientConnection::connect(
                fixture.host.local_addr().unwrap(),
                &fixture.client,
                &fixture.pin,
                fixture.config,
            )
        };
        let (host, client) = tokio::join!(fixture.host.accept(), dial());
        let host = host.unwrap();
        let info = host.info();
        assert_ne!(info.session, [0; 16]);
        let mut client = client.unwrap();
        let exercise = async {
            let (host, second) = tokio::join!(fixture.host.accept(), dial());
            assert!(matches!(host, Err(SessionFailure::Rejected(Reject::Busy))));
            assert!(matches!(
                second,
                Err(SessionFailure::Rejected(Reject::Busy))
            ));
            assert_eq!(client.info(), info);
            client.enter_focus().await.unwrap();
            assert_eq!(
                client.receive().await.unwrap(),
                union_core::session::ClientUpdate::Acquired
            );
            drop(client);
        };
        let (end, ()) = tokio::join!(host.run(), exercise);
        assert!(end.is_ok(), "{end:?}");
        let (next_host, next_peer) = tokio::join!(fixture.host.accept(), dial());
        assert_ne!(next_host.unwrap().info().session, info.session);
        assert!(next_peer.is_ok());
    })
    .await;
}

#[tokio::test]
async fn delayed_acquire_ack_cannot_restore_focus() {
    use union_core::{
        session::{ClientUpdate, SessionError},
        wire::CAP_INPUT,
    };
    within(async {
        let fixture = Fixture::new(CAP_INPUT);
        let (host, client) = tokio::join!(
            fixture.host.accept(),
            ClientConnection::connect(
                fixture.host.local_addr().unwrap(),
                &fixture.client,
                &fixture.pin,
                fixture.config
            )
        );
        let host = host.unwrap();
        let mut client = client.unwrap();
        let mut status = host.control().status();
        let exercise = async {
            client.enter_focus().await.unwrap();
            let stale_lease = status
                .wait_for(|s| s.lease_id.is_some())
                .await
                .unwrap()
                .lease_id;
            client.leave_focus().await.unwrap();
            assert_eq!(client.receive().await.unwrap(), ClientUpdate::Ignored);
            assert_eq!(client.lease_id(), None);
            assert!(matches!(
                client.heartbeat().await,
                Err(SessionFailure::Authority(SessionError::NoLease))
            ));
            client.enter_focus().await.unwrap();
            assert_eq!(client.receive().await.unwrap(), ClientUpdate::Acquired);
            assert_ne!(client.lease_id(), stale_lease);
            client.shutdown().await.unwrap();
        };
        let (end, ()) = tokio::join!(host.run(), exercise);
        end.unwrap();
    })
    .await;
}

#[tokio::test]
async fn stale_generation_is_ignored_before_current_lease_processing() {
    use union_core::{
        session::SessionError,
        wire::{CAP_INPUT, WireError},
    };
    within(async {
        let fixture = Fixture::new(CAP_INPUT);
        let endpoint = Endpoint::client(LOOPBACK).unwrap();
        let (host, peer) = tokio::join!(fixture.host.accept(), fixture.open_raw(&endpoint));
        let host = host.unwrap();
        let (peer, mut send, mut receive, info) = peer;
        let command = host.control();
        let mut status = command.status();
        let exercise = async {
            command.advance_generation().unwrap();
            let (notice_header, notice) = common::read_frame(&mut receive).await;
            assert_eq!((notice_header.generation, notice_header.sequence), (1, 1));
            assert_eq!(
                notice,
                Control::GenerationChanged {
                    session: info.session,
                    generation: 2
                }
            );
            let acquire = Control::Acquire {
                session: info.session,
                request_id: 1,
            };
            send.write_all(&frame(acquire, 1, 99)).await.unwrap();
            let snapshot = status
                .wait_for(|s| {
                    s.last_ignored == Some(SessionError::Wire(WireError::WrongGeneration))
                })
                .await
                .unwrap();
            assert_eq!(snapshot.lease_id, None);
            send.write_all(&frame(acquire, 2, 0)).await.unwrap();
            let (ack_header, ack) = common::read_frame(&mut receive).await;
            let Control::AcquireAck {
                lease_id,
                request_id: 1,
                ..
            } = ack
            else {
                panic!("expected current acquire ack: {ack:?}")
            };
            assert_eq!((ack_header.generation, ack_header.sequence), (2, 0));
            let heartbeat = Control::Heartbeat {
                session: info.session,
                lease_id,
            };
            // Right lease on a stale generation, and wrong lease on current generation.
            send.write_all(&frame(heartbeat, 1, 100)).await.unwrap();
            let wrong_lease = Control::Heartbeat {
                session: info.session,
                lease_id: lease_id + 1,
            };
            send.write_all(&frame(wrong_lease, 2, 1)).await.unwrap();
            let snapshot = status
                .wait_for(|s| {
                    s.last_ignored
                        == Some(SessionError::Lease(union_core::lease::LeaseError::WrongId))
                })
                .await
                .unwrap();
            assert_eq!(snapshot.heartbeats, 0);
            assert_eq!(snapshot.lease_id, Some(lease_id));
            send.write_all(&frame(heartbeat, 2, 2)).await.unwrap();
            status.wait_for(|s| s.heartbeats == 1).await.unwrap();
            peer.close(0u32.into(), b"fixture closed");
        };
        let (end, ()) = tokio::join!(host.run(), exercise);
        end.unwrap();
    })
    .await;
}

#[tokio::test]
async fn trusted_pairing_instance_ids_are_required_on_both_roles() {
    within(async {
        let fixture = Fixture::new(0);
        let mut config = fixture.config;
        config.local = [3; 16];
        let dial = |config| {
            ClientConnection::connect(
                fixture.host.local_addr().unwrap(),
                &fixture.client,
                &fixture.pin,
                config,
            )
        };
        let (host, client) = tokio::join!(fixture.host.accept(), dial(config));
        assert!(matches!(
            host,
            Err(SessionFailure::Rejected(Reject::Instance))
        ));
        assert!(matches!(
            client,
            Err(SessionFailure::Rejected(Reject::Instance))
        ));
        config = fixture.config;
        config.expected_peer = [3; 16];
        let (host, client) = tokio::join!(fixture.host.accept(), dial(config));
        let host = host.unwrap();
        assert!(matches!(
            client,
            Err(SessionFailure::Rejected(Reject::Instance))
        ));
        host.run().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn control_kind_and_length_are_rejected_without_waiting_for_body() {
    use union_core::wire::{Header, Kind, MAX_CONTROL_BODY, WireError};
    within(async {
        let fixture = Fixture::new(0);
        let endpoint = Endpoint::client(LOOPBACK).unwrap();
        for (kind, len, error) in [(Kind::File, 1, WireError::WrongKind), (Kind::Control, MAX_CONTROL_BODY as u32 + 1, WireError::PayloadTooLarge)] {
            let peer = async {
                let peer = fixture.dial_raw(&endpoint).await;
                let (mut send, _receive) = peer.open_bi().await.unwrap();
                send.write_all(&Header::new(kind, 0, 0, len).unwrap().encode().unwrap()).await.unwrap();
                assert!(matches!(peer.closed().await, ConnectionError::ApplicationClosed(close) if close.error_code.into_inner() == 0x100));
            };
            let (host, ()) = tokio::join!(fixture.host.accept(), peer);
            assert!(matches!(host, Err(SessionFailure::Wire(actual)) if actual == error));
        }
    }).await;
}

#[tokio::test]
async fn joined_shutdown_clears_lease_and_releases_admission() {
    use union_core::{session::ClientUpdate, wire::CAP_INPUT};
    within(async {
        let fixture = Fixture::new(CAP_INPUT);
        let dial = || {
            ClientConnection::connect(
                fixture.host.local_addr().unwrap(),
                &fixture.client,
                &fixture.pin,
                fixture.config,
            )
        };
        let (host, client) = tokio::join!(fixture.host.accept(), dial());
        let host = host.unwrap();
        let mut status = host.control().status();
        let client = async {
            let mut client = client.unwrap();
            client.enter_focus().await.unwrap();
            assert_eq!(client.receive().await.unwrap(), ClientUpdate::Acquired);
            client.shutdown().await.unwrap();
        };
        let (end, ()) = tokio::join!(host.run(), client);
        end.unwrap();
        let closing = status
            .wait_for(|s| s.lease_id.is_none())
            .await
            .expect("publish revocation before stopping worker");
        assert_eq!(closing.lease_id, None);
        status.snapshot();
        assert!(
            status.changed().await.is_err(),
            "worker's status sender survived join"
        );
        let (second, client) = tokio::join!(fixture.host.accept(), dial());
        assert!(second.is_ok() && client.is_ok());
    })
    .await;
}

#[tokio::test]
async fn cancelled_or_failed_partial_welcome_does_not_strand_owner() {
    use quinn::TransportConfig;
    use std::{future::poll_fn, task::Poll};
    within(async {
        let fixture = Fixture::new(0);
        let endpoint = Endpoint::client(LOOPBACK).unwrap();
        for cancel_future in [true, false] {
            {
                let accept = fixture.host.accept();
                tokio::pin!(accept);
                let peer = async {
                    let mut tls = union_net::client_config(&fixture.client, &fixture.pin).unwrap();
                    let mut transport = TransportConfig::default();
                    transport.stream_receive_window(8u32.into());
                    tls.transport_config(std::sync::Arc::new(transport));
                    let peer = endpoint.connect_with(tls, fixture.host.local_addr().unwrap(), union_net::Role::Host.dns_name()).unwrap().await.unwrap();
                    let (mut send, mut receive) = peer.open_bi().await.unwrap();
                    let opening = union_core::session::ClientOpening::new(CLIENT, common::HOST, 0).unwrap();
                    send.write_all(&frame(opening.open(), 0, 0)).await.unwrap();
                    let mut prefix = [0];
                    // A real Welcome prefix proves HostSession::admit happened.
                    // One byte of application read cannot sustain a complete frame.
                    receive.read_exact(&mut prefix).await.unwrap();
                    (peer, send, receive)
                };
                let (peer, _send, _recv) = tokio::select! {
                    result = &mut accept => panic!("Welcome unexpectedly completed: {:?}", result.err()),
                    peer = peer => peer,
                };
                poll_fn(|cx| {
                    assert!(accept.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                }).await;
                assert!(matches!(fixture.host.accept().await, Err(SessionFailure::AcceptInProgress)));
                if !cancel_future {
                    peer.close(0u32.into(), b"stop partial Welcome");
                    assert!(matches!(accept.await, Err(SessionFailure::Connection(ConnectionError::ApplicationClosed(_)))));
                }
            }
            let (host, client) = tokio::join!(fixture.host.accept(), ClientConnection::connect(fixture.host.local_addr().unwrap(), &fixture.client, &fixture.pin, fixture.config));
            let host = host.unwrap();
            assert_eq!(host.info(), client.unwrap().info());
        }
    }).await;
}

#[tokio::test]
async fn watchdog_revokes_without_traffic_when_paused_clock_is_advanced() {
    use std::{future::poll_fn, task::Poll, time::Duration};
    use union_core::{lease::LEASE_TIMEOUT_MS, session::ClientUpdate, wire::CAP_INPUT};
    within(async {
        let fixture = Fixture::new(CAP_INPUT);
        let (host, client) = tokio::join!(
            fixture.host.accept(),
            ClientConnection::connect(
                fixture.host.local_addr().unwrap(),
                &fixture.client,
                &fixture.pin,
                fixture.config
            )
        );
        let host = host.unwrap();
        let mut client = client.unwrap();
        let mut status = host.control().status();
        {
            let run = host.run();
            tokio::pin!(run);
            let acquire = async {
                client.enter_focus().await.unwrap();
                assert_eq!(client.receive().await.unwrap(), ClientUpdate::Acquired);
            };
            tokio::select! {
                result = &mut run => panic!("host ended during acquire: {result:?}"),
                () = acquire => {}
            }
            assert_eq!(status.snapshot().lease_id, client.lease_id());
            assert!(client.lease_id().is_some());
            // Do not wait on transport timers after jumping the runtime clock
            // (also used by Quinn). The real-time teardown test drains them.
            tokio::time::pause();
            tokio::time::advance(Duration::from_millis(LEASE_TIMEOUT_MS)).await;
            poll_fn(|cx| {
                assert!(run.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            let expired = status.snapshot();
            assert_eq!(expired.lease_id, None);
            assert_eq!(expired.heartbeats, 0);
        }
        drop(client);
        assert!(status.changed().await.is_err());
    })
    .await;
}

#[tokio::test]
async fn idle_control_read_can_yield_to_an_exact_lease_heartbeat() {
    use std::{future::poll_fn, task::Poll};
    use union_core::{session::ClientUpdate, wire::CAP_INPUT};
    within(async {
        let fixture = Fixture::new(CAP_INPUT);
        let (host, client) = tokio::join!(
            fixture.host.accept(),
            ClientConnection::connect(
                fixture.host.local_addr().unwrap(),
                &fixture.client,
                &fixture.pin,
                fixture.config
            )
        );
        let host = host.unwrap();
        let mut client = client.unwrap();
        let mut status = host.control().status();
        let exercise = async {
            client.enter_focus().await.unwrap();
            assert_eq!(client.receive().await.unwrap(), ClientUpdate::Acquired);
            {
                let waiting = client.receive();
                tokio::pin!(waiting);
                poll_fn(|cx| {
                    assert!(waiting.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
            }
            // No frame started, so a client scheduler can choose local work.
            client.heartbeat().await.unwrap();
            let observed = status.wait_for(|snap| snap.heartbeats == 1).await.unwrap();
            assert_eq!(observed.lease_id, client.lease_id());
            client.shutdown().await.unwrap();
        };
        let (end, ()) = tokio::join!(host.run(), exercise);
        end.unwrap();
    })
    .await;
}

#[tokio::test]
async fn cancelled_run_drains_without_polling_the_old_write_before_readmission() {
    use std::{future::poll_fn, task::Poll};
    use union_core::{
        session::ClientUpdate,
        wire::{CAP_BULK, CAP_INPUT, CAP_VIDEO, HEADER_LEN},
    };
    use union_net::{
        DATA_PREAMBLE_LEN, DataKind, STREAM_RECEIVE_WINDOW, StreamFailure, VideoClock, VideoFailure,
    };

    within(async {
        let fixture = Fixture::new(CAP_BULK | CAP_INPUT | CAP_VIDEO);
        let (host, client) = tokio::join!(fixture.host.accept(), fixture.dial_client());
        let host = host.unwrap();
        let mut client = client.unwrap();
        let old_id = host.info().session;
        let command = host.control();
        let mut status = command.status();
        let data = host.data();
        let mut run = Box::pin(host.run());
        tokio::select! {
            end = &mut run => panic!("ended during ordinary focus acquire: {end:?}"),
            () = async {
                client.enter_focus().await.unwrap();
                assert_eq!(client.receive().await.unwrap(), ClientUpdate::Acquired);
            } => {}
        }
        assert!(status.snapshot().lease_id.is_some());

        let mut video = data
            .open(DataKind::Video)
            .await
            .unwrap()
            .into_video(VideoClock::new())
            .unwrap();
        let mut sender = start_sender(&mut video).await;
        let mut idle_reader = client.data().accept().await.unwrap().into_video().unwrap();
        assert_eq!(idle_reader.scope().session_id, old_id);
        let _receiver = start_receiver(&mut idle_reader).await;
        let mut writer = data.open(DataKind::Bulk).await.unwrap();
        let body = vec![0; STREAM_RECEIVE_WINDOW - DATA_PREAMBLE_LEN - HEADER_LEN];
        writer.send(&body).await.unwrap();
        let old_write = writer.send(b"waiting for receiver credit");
        tokio::pin!(old_write);
        poll_fn(|cx| {
            assert!(old_write.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        drop(run);
        assert_eq!(status.snapshot().lease_id, None);
        assert!(status.changed().await.is_err());
        assert!(matches!(
            command.advance_generation(),
            Err(SessionFailure::Closed)
        ));
        // Both idle handles and the already-pending write still exist. Nothing
        // polls the old operation between retirement and successor admission.
        let (next_host, next_peer) = tokio::join!(fixture.host.accept(), fixture.dial_client());
        let next_host = next_host.unwrap();
        let next_peer = next_peer.unwrap();
        assert_eq!(next_host.info(), next_peer.info());
        assert_ne!(next_host.info().session, old_id);
        assert!(matches!(old_write.await, Err(StreamFailure::Closed)));
        assert!(matches!(
            video.send_config(&mut sender, config(video.scope())).await,
            Err(VideoFailure::Stream(StreamFailure::Closed))
        ));
        assert!(matches!(
            data.open(DataKind::Video).await,
            Err(StreamFailure::Closed)
        ));
        let mut next = next_host
            .data()
            .open(DataKind::Video)
            .await
            .unwrap()
            .into_video(VideoClock::new())
            .unwrap();
        let _next_sender = start_sender(&mut next).await;
        let mut next_reader = next_peer
            .data()
            .accept()
            .await
            .unwrap()
            .into_video()
            .unwrap();
        assert_eq!(next_reader.scope().session_id, next_host.info().session);
        let _next_receiver = start_receiver(&mut next_reader).await;

        drop(next_host);
        let (old_end, new_end) = tokio::join!(client.shutdown(), next_peer.shutdown());
        old_end.unwrap();
        new_end.unwrap();
        fixture.host.shutdown().await.unwrap();
    })
    .await;
}
