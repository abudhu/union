#[allow(
    dead_code,
    reason = "raw control helpers are used only by the session suite"
)]
mod common;

use std::{
    future::poll_fn,
    task::{Context, Poll, Waker},
};

use common::{Fixture, within};
use union_core::{
    session::ClientUpdate,
    wire::{CAP_BULK, CAP_INPUT, CAP_VIDEO, HEADER_LEN},
};
use union_net::{
    ClientConnection, DATA_PREAMBLE_LEN, DataKind, STREAM_RECEIVE_WINDOW, StreamFailure,
};

#[tokio::test]
async fn control_and_video_progress_while_same_bulk_write_is_pending() {
    within(async {
        let fixture = Fixture::new(CAP_INPUT | CAP_VIDEO | CAP_BULK);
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
        let host_data = host.data();
        let mut status = host.control().status();
        let mut client = client.unwrap();
        let client_data = client.data();
        let exercise = async {
            client.enter_focus().await.unwrap();
            assert_eq!(client.receive().await.unwrap(), ClientUpdate::Acquired);
            let lease_id = client.lease_id();
            let mut bulk = host_data.open(DataKind::Bulk).await.unwrap();
            assert!(matches!(
                host_data.open(DataKind::Bulk).await,
                Err(StreamFailure::Capacity)
            ));
            // No peer read, not even of the stream preamble. Fill all and only
            // the initial per-stream credit, including preamble and header.
            let payload = vec![0x51; STREAM_RECEIVE_WINDOW - DATA_PREAMBLE_LEN - HEADER_LEN];
            bulk.send(&payload).await.unwrap();
            {
                let blocked = bulk.send(b"resume after credit");
                tokio::pin!(blocked);
                poll_fn(|cx| {
                    assert!(
                        blocked.as_mut().poll(cx).is_pending(),
                        "bulk write did not hit stream flow control"
                    );
                    Poll::Ready(())
                })
                .await;
                // Keep the same writer pending past the original unrenewed lease.
                let blocked_at = tokio::time::Instant::now();
                for expected in 1..=4 {
                    tokio::time::sleep_until(
                        blocked_at + std::time::Duration::from_millis(expected * 275),
                    )
                    .await;
                    client.heartbeat().await.unwrap();
                    let observed = status.wait_for(|s| s.heartbeats == expected).await.unwrap();
                    assert_eq!(observed.lease_id, lease_id);
                    poll_fn(|cx| {
                        assert!(
                            blocked.as_mut().poll(cx).is_pending(),
                            "bulk unblocked without peer reads"
                        );
                        Poll::Ready(())
                    })
                    .await;
                }
                // The first incoming stream is bulk. Accepting its preamble is
                // not sufficient to replenish credit, and its body stays unread.
                let mut down = client_data.accept().await.unwrap();
                assert_eq!(down.kind(), DataKind::Bulk);
                let mut video = host_data.open(DataKind::Video).await.unwrap();
                video.send(b"synthetic video").await.unwrap();
                let mut receive_video = client_data.accept().await.unwrap();
                assert_eq!(receive_video.kind(), DataKind::Video);
                assert_eq!(
                    receive_video.receive().await.unwrap().unwrap().bytes,
                    b"synthetic video"
                );
                let mut up = client_data.open(DataKind::Bulk).await.unwrap();
                up.send(b"independent bulk uplink").await.unwrap();
                let mut receive_up = host_data.accept().await.unwrap();
                assert_eq!(
                    receive_up.receive().await.unwrap().unwrap().bytes,
                    b"independent bulk uplink"
                );
                poll_fn(|cx| {
                    assert!(
                        blocked.as_mut().poll(cx).is_pending(),
                        "bulk read advanced unexpectedly"
                    );
                    Poll::Ready(())
                })
                .await;
                let (written, received) = tokio::join!(&mut blocked, async {
                    assert_eq!(down.receive().await.unwrap().unwrap().bytes, payload);
                    down.receive().await.unwrap().unwrap()
                });
                written.unwrap();
                assert_eq!(received.bytes, b"resume after credit");
                assert_eq!(received.header.sequence, 1);
            }
            client.shutdown().await.unwrap();
        };
        let (end, ()) = tokio::join!(host.run(), exercise);
        end.unwrap();
        fixture.host.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn shutdown_joins_a_pending_bulk_write_and_video_read() {
    within(async {
        let fixture = Fixture::new(CAP_INPUT | CAP_VIDEO | CAP_BULK);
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
        let host_data = host.data();
        let client_data = client.data();
        let mut status = host.control().status();
        let exercise = async {
            client.enter_focus().await.unwrap();
            assert_eq!(client.receive().await.unwrap(), ClientUpdate::Acquired);
            let video = host_data.open(DataKind::Video).await.unwrap();
            let mut reader = client_data.accept().await.unwrap();
            let mut writer = host_data.open(DataKind::Bulk).await.unwrap();
            writer
                .send(&vec![
                    0;
                    STREAM_RECEIVE_WINDOW - DATA_PREAMBLE_LEN - HEADER_LEN
                ])
                .await
                .unwrap();
            let read = reader.receive();
            let write = writer.send(b"blocked until shutdown");
            tokio::pin!(read, write);
            poll_fn(|cx| {
                assert!(read.as_mut().poll(cx).is_pending());
                assert!(write.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            let (read, write, closed) = tokio::join!(&mut read, &mut write, client.shutdown());
            closed.unwrap();
            assert!(matches!(read, Err(StreamFailure::Closed)));
            // The writer can observe the peer's close before the host's
            // control loop has retired its local data owner.
            assert!(
                matches!(&write, Err(StreamFailure::Closed))
                    || matches!(&write, Err(StreamFailure::Connection(quinn::ConnectionError::ApplicationClosed(close)))
                        if close.error_code.into_inner() == 0 && close.reason.as_ref() == b"session ended"),
                "expected local retirement or normal peer close, got {write:?}"
            );
            drop(video);
        };
        let (end, ()) = tokio::join!(host.run(), exercise);
        end.unwrap();
        assert!(matches!(
            host_data.open(DataKind::Bulk).await,
            Err(StreamFailure::Closed)
        ));
        assert_eq!(status.snapshot().lease_id, None);
        assert!(status.changed().await.is_err());
        fixture.host.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn both_pending_nominal_inbound_lanes_deliver_with_independent_readers() {
    within(async {
        let fixture = Fixture::new(CAP_BULK | CAP_VIDEO);
        let (host, client) = tokio::join!(fixture.host.accept(), fixture.dial_client());
        let host = host.unwrap();
        let client = client.unwrap();
        let data = host.data();
        let mut video = data.open(DataKind::Video).await.unwrap();
        let mut bulk = data.open(DataKind::Bulk).await.unwrap();
        video.send(b"video").await.unwrap();
        bulk.send(b"bulk").await.unwrap();
        let peer = client.data();
        let mut first = peer.accept().await.unwrap();
        let mut second = peer.accept().await.unwrap();
        assert_ne!(first.kind(), second.kind());
        let (first_record, second_record) = tokio::join!(first.receive(), second.receive());
        for (kind, record) in [(first.kind(), first_record), (second.kind(), second_record)] {
            let expected: &[u8] = if kind == DataKind::Video {
                b"video"
            } else {
                b"bulk"
            };
            assert_eq!(record.unwrap().unwrap().bytes, expected);
        }
        drop(host);
        client.shutdown().await.unwrap();
        fixture.host.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn capacity_bound_accept_wakes_on_normal_peer_close_without_control_reader() {
    within(async {
        let fixture = Fixture::new(CAP_BULK);
        let (host, client) = tokio::join!(fixture.host.accept(), fixture.dial_client());
        let host = host.unwrap();
        let client = client.unwrap();
        let incoming = host.data();
        let writer = client.data().open(DataKind::Bulk).await.unwrap();
        let mut reader = incoming.accept().await.unwrap();
        // This live reader occupies the host's only inbound lane. No call
        // to host.run() is polling control or retiring the host data owner.
        let (ready, registered) = tokio::sync::oneshot::channel();
        let mut accept_task = tokio::spawn(async move {
            let accept = incoming.accept();
            tokio::pin!(accept);
            let mut ready = Some(ready);
            poll_fn(|cx| {
                let result = accept.as_mut().poll(cx);
                if let Some(ready) = ready.take() {
                    assert!(result.is_pending());
                    ready.send(()).unwrap();
                }
                result
            })
            .await
        });
        registered.await.unwrap();
        // Register a different caller after accept. Don't repoll it or
        // release its slot to accidentally wake accept on peer close.
        let read = reader.receive();
        tokio::pin!(read);
        assert!(read.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());

        let peer_close = tokio::spawn(client.shutdown());
        // Await the accept task on its own waker and a test guard shorter
        // than the operation deadline. No caller re-polls the parked read.
        let error = tokio::select! {
            biased;
            _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {
                panic!("capacity-bound accept was not woken by peer close")
            }
            result = &mut accept_task => match result.unwrap() {
                Err(error) => error,
                Ok(_) => panic!("accepted a lane despite inbound capacity"),
            }
        };
        assert!(
            matches!(&error, StreamFailure::Connection(quinn::ConnectionError::ApplicationClosed(close))
                if close.reason.as_ref() == b"session ended"),
            "expected normal peer close, got {error:?}"
        );
        peer_close.await.unwrap().unwrap();
        drop((host, writer));
        fixture.host.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn stream_open_requires_direction_and_capability_and_video_is_once_per_generation() {
    async fn pair(fixture: &Fixture) -> (union_net::HostConnection<'_>, ClientConnection) {
        let (host, client) = tokio::join!(
            fixture.host.accept(),
            ClientConnection::connect(
                fixture.host.local_addr().unwrap(),
                &fixture.client,
                &fixture.pin,
                fixture.config
            )
        );
        (host.unwrap(), client.unwrap())
    }
    within(async {
        let fixture = Fixture::new(CAP_BULK);
        let (host, client) = pair(&fixture).await;
        assert!(matches!(
            host.data().open(DataKind::Video).await,
            Err(StreamFailure::Capability)
        ));
        assert!(matches!(
            client.data().open(DataKind::Video).await,
            Err(StreamFailure::Direction)
        ));
        drop((host, client));
        fixture.host.shutdown().await.unwrap();

        let fixture = Fixture::new(CAP_VIDEO | CAP_BULK);
        let (host, mut client) = pair(&fixture).await;
        let host_data = host.data();
        let client_data = client.data();
        let handle = host.control();
        let exercise = async {
            let mut video = host_data.open(DataKind::Video).await.unwrap();
            video.send(b"first generation").await.unwrap();
            let mut reader = client_data.accept().await.unwrap();
            assert_eq!(
                reader.receive().await.unwrap().unwrap().bytes,
                b"first generation"
            );
            assert!(matches!(
                host_data.open(DataKind::Video).await,
                Err(StreamFailure::Capacity)
            ));
            let mut old_bulk = host_data.open(DataKind::Bulk).await.unwrap();
            old_bulk.send(b"old bulk").await.unwrap();
            let mut old_bulk_reader = client_data.accept().await.unwrap();
            assert_eq!(
                old_bulk_reader.receive().await.unwrap().unwrap().bytes,
                b"old bulk"
            );
            // Neither previous stream finished; both QUIC uni credits are in
            // use, so clearing just the app slot cannot let fresh open succeed.
            handle.advance_generation().unwrap();
            assert_eq!(
                client.receive().await.unwrap(),
                ClientUpdate::GenerationChanged
            );
            // Both old handles stay idle and held through the next open.
            let mut fresh = host_data.open(DataKind::Video).await.unwrap();
            fresh.send(b"second generation").await.unwrap();
            let mut fresh_read = client_data.accept().await.unwrap();
            let frame = fresh_read.receive().await.unwrap().unwrap();
            assert_eq!((frame.header.generation, frame.header.sequence), (2, 0));
            let mut new_bulk = host_data.open(DataKind::Bulk).await.unwrap();
            let mut new_bulk_reader = client_data.accept().await.unwrap();
            // A dropped old ticket must not erase a replacement bulk slot.
            drop((old_bulk, old_bulk_reader));
            assert!(matches!(
                host_data.open(DataKind::Bulk).await,
                Err(StreamFailure::Capacity)
            ));
            new_bulk.send(b"fresh bulk").await.unwrap();
            assert_eq!(
                new_bulk_reader.receive().await.unwrap().unwrap().bytes,
                b"fresh bulk"
            );
            assert!(matches!(
                video.send(b"stale").await,
                Err(StreamFailure::StaleGeneration)
            ));
            assert!(matches!(
                reader.receive().await,
                Err(StreamFailure::StaleGeneration)
            ));
            drop((video, reader));
            fresh.send(b"still current").await.unwrap();
            assert_eq!(
                fresh_read.receive().await.unwrap().unwrap().bytes,
                b"still current"
            );
            let (written, eof) = tokio::join!(fresh.finish(), fresh_read.receive());
            written.unwrap();
            assert!(eof.unwrap().is_none());
            assert!(matches!(
                host_data.open(DataKind::Video).await,
                Err(StreamFailure::Capacity)
            ));
            client.shutdown().await.unwrap();
        };
        let (end, ()) = tokio::join!(host.run(), exercise);
        end.unwrap();
        fixture.host.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn video_open_cancellation_preserves_only_unallocated_allowance() {
    within(async {
        let fixture = Fixture::new(CAP_BULK | CAP_VIDEO);
        let (host, client) = tokio::join!(fixture.host.accept(), fixture.dial_client());
        let host = host.unwrap();
        let mut client = client.unwrap();
        let outgoing = host.data();
        let incoming = client.data();
        let command = host.control();
        let mut status = command.status();
        let exercise = async {
            let old_video = outgoing.open(DataKind::Video).await.unwrap();
            let old_bulk = outgoing.open(DataKind::Bulk).await.unwrap();
            let old_first = incoming.accept().await.unwrap();
            let old_second = incoming.accept().await.unwrap();
            assert_ne!(old_first.kind(), old_second.kind());
            command.advance_generation().unwrap();
            status
                .wait_for(|snap| snap.info.generation == 2)
                .await
                .unwrap();

            // Hold both client readers in generation 1: the host's generation
            // 2 slot is free, but neither QUIC stream credit has been released.
            {
                let blocked_open = outgoing.open(DataKind::Video);
                tokio::pin!(blocked_open);
                poll_fn(|cx| {
                    assert!(blocked_open.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                assert!(matches!(
                    outgoing.open(DataKind::Video).await,
                    Err(StreamFailure::Capacity)
                ));
            }
            assert_eq!(
                client.receive().await.unwrap(),
                ClientUpdate::GenerationChanged
            );
            let mut video = outgoing
                .open(DataKind::Video)
                .await
                .unwrap_or_else(|error| {
                    panic!("cancelled before allocation but could not retry: {error}")
                });
            let reader = incoming.accept().await.unwrap();
            assert_eq!(reader.kind(), DataKind::Video);
            drop((old_video, old_bulk, old_first, old_second));

            // Allocation is now confirmed by the peer. Cancel an owned write
            // while its reader holds credit; the lane dies but remains used.
            video
                .send(&vec![
                    0;
                    STREAM_RECEIVE_WINDOW - DATA_PREAMBLE_LEN - HEADER_LEN
                ])
                .await
                .unwrap();
            {
                let blocked_write = video.send(b"cancel after allocation");
                tokio::pin!(blocked_write);
                poll_fn(|cx| {
                    assert!(blocked_write.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
            }
            assert!(matches!(
                outgoing.open(DataKind::Video).await,
                Err(StreamFailure::Capacity)
            ));
            client.shutdown().await.unwrap();
        };
        let (end, ()) = tokio::join!(host.run(), exercise);
        end.unwrap();
        fixture.host.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn cancelling_partial_bulk_write_retires_it_and_frees_the_lane() {
    within(async {
        let fixture = Fixture::new(CAP_BULK);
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
        let client = client.unwrap();
        let outgoing = client.data();
        let incoming = host.data();
        let mut writer = outgoing.open(DataKind::Bulk).await.unwrap();
        let mut reader = incoming.accept().await.unwrap();
        // Leave two bytes of credit: the write can emit part of its next header.
        let body = vec![0x51; STREAM_RECEIVE_WINDOW - DATA_PREAMBLE_LEN - HEADER_LEN - 2];
        writer.send(&body).await.unwrap();
        {
            let partial = writer.send(b"interrupted");
            tokio::pin!(partial);
            poll_fn(|cx| {
                assert!(partial.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
        }
        assert!(matches!(
            writer.send(b"do not restart").await,
            Err(StreamFailure::Closed)
        ));
        use quinn::{ReadError, ReadExactError};
        let reset = match reader.receive().await {
            Ok(Some(frame)) => {
                assert_eq!(frame.bytes, body);
                reader.receive().await
            }
            ended => ended,
        };
        assert!(
            matches!(reset,
            Err(StreamFailure::Read(ReadError::Reset(code)) |
                StreamFailure::Truncated(ReadExactError::ReadError(ReadError::Reset(code))))
                if code.into_inner() == 0x110),
            "expected the lane reset code, got {reset:?}"
        );
        // Both cancelled/failed handles still exist. The lane was retired,
        // and a different stream can carry an independent sequence from zero.
        let mut retry = outgoing.open(DataKind::Bulk).await.unwrap();
        retry.send(b"fresh frame").await.unwrap();
        let mut receive_retry = incoming.accept().await.unwrap();
        let frame = receive_retry.receive().await.unwrap().unwrap();
        assert_eq!(
            (frame.header.sequence, frame.bytes.as_slice()),
            (0, b"fresh frame".as_slice())
        );
        drop(host);
        client.shutdown().await.unwrap();
        fixture.host.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn video_two_generations_ahead_waits_for_both_ordered_control_notices() {
    within(async {
        let fixture = Fixture::new(CAP_VIDEO);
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
        let command = host.control();
        let mut status = command.status();
        let host_data = host.data();
        let mut client = client.unwrap();
        let client_data = client.data();
        let exercise = async {
            assert!(matches!(
                client_data.open(DataKind::Bulk).await,
                Err(StreamFailure::Capability)
            ));
            command.advance_generation().unwrap();
            status
                .wait_for(|snap| snap.info.generation == 2)
                .await
                .unwrap();
            command.advance_generation().unwrap();
            status
                .wait_for(|snap| snap.info.generation == 3)
                .await
                .unwrap();
            let mut video = host_data.open(DataKind::Video).await.unwrap();
            video.send(b"third-generation video").await.unwrap();
            // Confirm QUIC received the bytes. The client application has not
            // polled the control stream, so it must not deliver video yet.
            video.finish().await.unwrap();
            assert_eq!(client.info().generation, 1);
            let accept = client_data.accept();
            tokio::pin!(accept);
            for unconfirmed_at in 1..=2 {
                assert_eq!(client.info().generation, unconfirmed_at);
                poll_fn(|cx| {
                    match accept.as_mut().poll(cx) {
                        Poll::Pending => {}
                        Poll::Ready(Ok(_)) => panic!("delivered before verifying generation 3"),
                        Poll::Ready(Err(error)) => panic!("discarded valid future video: {error}"),
                    }
                    Poll::Ready(())
                })
                .await;
                assert_eq!(
                    client.receive().await.unwrap(),
                    ClientUpdate::GenerationChanged
                );
            }
            assert_eq!(client.info().generation, 3);
            let mut receiver = accept.await.unwrap();
            let frame = receiver.receive().await.unwrap().unwrap();
            assert_eq!(frame.header.generation, 3);
            assert_eq!(frame.bytes, b"third-generation video");
            client.shutdown().await.unwrap();
        };
        let (end, ()) = tokio::join!(host.run(), exercise);
        end.unwrap();
    })
    .await;
}
