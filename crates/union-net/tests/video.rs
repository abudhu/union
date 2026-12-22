#[allow(
    dead_code,
    reason = "raw control helpers are used only by the session suite"
)]
mod common;

use std::{
    future::{Future, poll_fn},
    task::Poll,
    time::Duration,
};

use common::{
    Fixture,
    video::{au, avcc, config, receive_au, receive_config, submit},
    within,
};
use tokio::time::Instant;
use union_core::{
    session::ClientUpdate,
    video::{
        FRAME_AGE_LIMIT_US, MAX_AU_BYTES, Record, VideoError, VideoReceiver, VideoScope,
        VideoSender,
    },
    wire::{CAP_BULK, CAP_VIDEO},
};
use union_net::{
    DataKind, MAX_DATA_BODY, SessionFailure, StreamFailure, VideoClock, VideoFailure, VideoReader,
    VideoWriter,
};

async fn transfer_config(
    writer: &mut VideoWriter,
    reader: &mut VideoReader,
    sender: &mut VideoSender<()>,
    receiver: &mut VideoReceiver,
) {
    writer
        .send_config(sender, config(writer.scope()))
        .await
        .unwrap();
    receive_config(reader, receiver).await;
}

#[tokio::test]
async fn presentation_authority_tracks_verified_control_across_the_same_pinned_read() {
    within(async {
        let fixture = Fixture::new(CAP_VIDEO);
        let (host, client) = tokio::join!(fixture.host.accept(), fixture.dial_client());
        let host = host.unwrap();
        let mut client = client.unwrap();
        let incoming = client.data();
        let outgoing = host.data();
        let command = host.control();
        let mut status = command.status();
        let clock = VideoClock::new();
        let open = || async {
            outgoing
                .open(DataKind::Video)
                .await
                .unwrap()
                .into_video(clock)
                .unwrap()
        };
        let writer = open().await;
        let mut reader = incoming.accept().await.unwrap().into_video().unwrap();
        let first = reader.scope();
        let authority = reader.presentation_authority();
        assert!(authority == client.presentation_authority());
        let (finished, eof) = tokio::join!(writer.finish(), reader.receive());
        finished.unwrap();
        assert!(eof.unwrap().is_none());
        assert_eq!(reader.presentation_authority().current_scope(), Some(first));
        drop(reader);

        let (ran, ()) = tokio::join!(host.run(), async {
            let next_reader = {
                let mut read = std::pin::pin!(client.receive());
                // Poll the real receive while the peer has sent no new control.
                poll_fn(|cx| {
                    assert!(read.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                assert_eq!(authority.current_scope(), Some(first));
                command.advance_generation().unwrap();
                status.wait_for(|s| s.info.generation == 2).await.unwrap();
                let next_writer = open().await;
                assert_eq!(authority.current_scope(), Some(first));
                assert_eq!(read.await.unwrap(), ClientUpdate::GenerationChanged);
                let next = next_writer.scope();
                assert_ne!(next, first);
                assert_eq!(authority.current_scope(), Some(next));
                let mut next_reader = incoming.accept().await.unwrap().into_video().unwrap();
                assert_eq!(next_reader.scope(), next);
                assert!(authority == next_reader.presentation_authority());
                let (finished, eof) = tokio::join!(next_writer.finish(), next_reader.receive());
                finished.unwrap();
                assert!(eof.unwrap().is_none());
                next_reader
            };

            let next = next_reader.scope();
            {
                let mut read = std::pin::pin!(client.receive());
                poll_fn(|cx| {
                    assert!(read.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                assert_eq!(authority.current_scope(), Some(next));
                let (closed, update) = tokio::join!(fixture.host.shutdown(), read);
                closed.unwrap();
                assert!(matches!(update, Err(SessionFailure::Connection(
                    quinn::ConnectionError::ApplicationClosed(close)
                )) if close.error_code.into_inner() == 0));
                assert_eq!(authority.current_scope(), None);
                assert_eq!(next_reader.presentation_authority().current_scope(), None);
            }
            assert_eq!(client.info().generation, next.control_generation);
            client.shutdown().await.unwrap();
        });
        ran.unwrap();
        assert_eq!(authority.current_scope(), None);
    })
    .await;
}

#[tokio::test]
async fn rejected_raw_video_operations_leave_the_same_lane_available_for_typed_io() {
    within(async {
        let fixture = Fixture::new(CAP_VIDEO);
        let (host, client) = tokio::join!(fixture.host.accept(), fixture.dial_client());
        let host = host.unwrap();
        let client = client.unwrap();
        let clock = VideoClock::new();
        let mut writer = host.data().open(DataKind::Video).await.unwrap();
        let mut reader = client.data().accept().await.unwrap();
        assert_eq!(reader.kind(), DataKind::Video);

        // The kind check wins even over empty-payload validation. No raw
        // bytes are supplied, and the raw read cannot park on an empty lane.
        assert!(matches!(
            writer.send(&[]).await,
            Err(StreamFailure::TypedVideoRequired)
        ));
        assert!(matches!(
            writer.finish().await,
            Err(StreamFailure::TypedVideoRequired)
        ));
        {
            let read = reader.receive();
            tokio::pin!(read);
            poll_fn(|cx| {
                assert!(matches!(
                    read.as_mut().poll(cx),
                    Poll::Ready(Err(StreamFailure::TypedVideoRequired))
                ));
                Poll::Ready(())
            })
            .await;
        }

        let mut writer = writer.into_video(clock).unwrap();
        let mut reader = reader.into_video().unwrap();
        let scope = VideoScope {
            session_id: host.info().session,
            control_generation: 1,
            video_generation: 1,
        };
        assert_eq!(writer.scope(), scope);
        assert_eq!(reader.scope(), scope);
        let mut sender = VideoSender::new(scope).unwrap();
        let mut receiver = VideoReceiver::new(scope).unwrap();
        transfer_config(&mut writer, &mut reader, &mut sender, &mut receiver).await;
        let ticket = submit(&mut sender, scope, clock);
        assert_eq!(ticket.sequence(), 0);
        let bytes = avcc(6, true);
        let idr = au(ticket, &bytes);
        writer.send_au(&mut sender, ticket, idr).await.unwrap();
        receive_au(&mut reader, &mut receiver, idr).await;
        let (finished, eof) = tokio::join!(writer.finish(), reader.receive());
        finished.unwrap();
        assert!(eof.unwrap().is_none());
        drop(host);
        client.shutdown().await.unwrap();
        fixture.host.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn ordered_config_and_aus_over_mixed_lanes_and_verified_rollover() {
    within(async {
        let fixture = Fixture::new(CAP_VIDEO | CAP_BULK);
        let (host, client) = tokio::join!(fixture.host.accept(), fixture.dial_client());
        let host = host.unwrap();
        let mut client = client.unwrap();
        let expected_session = host.info().session;
        let outgoing = host.data();
        let incoming = client.data();
        let command = host.control();
        let mut status = command.status();
        let exercise = async {
            let clock = VideoClock::new();
            let mut bulk = outgoing.open(DataKind::Bulk).await.unwrap();
            bulk.send(b"independent synthetic bytes").await.unwrap();
            let mut bulk_read = incoming.accept().await.unwrap();
            assert_eq!(bulk_read.kind(), DataKind::Bulk);
            let mut writer = outgoing
                .open(DataKind::Video)
                .await
                .unwrap()
                .into_video(clock)
                .unwrap();
            let mut reader = incoming.accept().await.unwrap().into_video().unwrap();
            let first = VideoScope {
                session_id: expected_session,
                control_generation: 1,
                video_generation: 1,
            };
            assert_eq!(writer.scope(), first);
            assert_eq!(reader.scope(), first);
            let mut sender = VideoSender::new(writer.scope()).unwrap();
            let mut receiver = VideoReceiver::new(reader.scope()).unwrap();
            transfer_config(&mut writer, &mut reader, &mut sender, &mut receiver).await;
            assert_eq!(
                bulk_read.receive().await.unwrap().unwrap().bytes,
                b"independent synthetic bytes"
            );
            // Return the independent bulk stream credit before opening the
            // successor. The old video handles themselves remain retained.
            let (finished, eof) = tokio::join!(bulk.finish(), bulk_read.receive());
            finished.unwrap();
            assert!(eof.unwrap().is_none());

            let first_ticket = submit(&mut sender, first, clock);
            let second_ticket = submit(&mut sender, first, clock);
            let payload = avcc(MAX_AU_BYTES, true);
            let first_au = au(first_ticket, &payload);
            let old_record = {
                let send = writer.send_au(&mut sender, first_ticket, first_au);
                tokio::pin!(send);
                poll_fn(|cx| {
                    assert!(
                        send.as_mut().poll(cx).is_pending(),
                        "fragmented record completed before the peer drained credit"
                    );
                    Poll::Ready(())
                })
                .await;
                let (sent, received) =
                    tokio::join!(&mut send, receive_au(&mut reader, &mut receiver, first_au));
                sent.unwrap();
                received
            };
            let third_ticket = submit(&mut sender, first, clock);
            assert_eq!(third_ticket.sequence(), 2);
            for ticket in [second_ticket, third_ticket] {
                let bytes = avcc(24, false);
                let au = au(ticket, &bytes);
                writer.send_au(&mut sender, ticket, au).await.unwrap();
                receive_au(&mut reader, &mut receiver, au).await;
            }

            command.advance_generation().unwrap();
            status
                .wait_for(|snap| snap.info.generation == 2)
                .await
                .unwrap();
            assert!(matches!(
                outgoing
                    .open_video_with_bootstrap_deadline(Instant::now())
                    .await,
                Err(StreamFailure::VideoBootstrapDeadline),
            ));
            // The expired operation did not reserve or consume a video lane.
            let bootstrap_end = Instant::now() + Duration::from_secs(2);
            let mut next_writer = outgoing
                .open_video_with_bootstrap_deadline(bootstrap_end)
                .await
                .unwrap()
                .into_video(clock)
                .unwrap();
            // Valid future-generation preamble is not exposed until the client
            // processes the authorized control message.
            let accept = incoming.accept();
            tokio::pin!(accept);
            poll_fn(|cx| {
                assert!(accept.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            assert_eq!(
                client.receive().await.unwrap(),
                ClientUpdate::GenerationChanged
            );
            let mut next_reader = accept.await.unwrap().into_video().unwrap();
            let next = VideoScope {
                control_generation: 2,
                video_generation: 2,
                ..first
            };
            assert_eq!(next_writer.scope(), next);
            assert_eq!(next_reader.scope(), next);
            sender.retire(first).unwrap();
            sender.advance(next_writer.scope()).unwrap();
            receiver.retire(first).unwrap();
            receiver.advance(next_reader.scope()).unwrap();
            assert!(matches!(
                reader.receive().await,
                Err(VideoFailure::Stream(StreamFailure::StaleGeneration))
            ));
            assert!(matches!(
                writer.send_config(&mut sender, config(first)).await,
                Err(VideoFailure::Stream(StreamFailure::StaleGeneration))
            ));
            // A delayed setup call must not close the successor's lane before
            // its actual sender has had a chance to write the configuration.
            let mut previous_sender = VideoSender::<()>::new(first).unwrap();
            assert!(matches!(
                next_writer
                    .send_config(&mut previous_sender, config(next))
                    .await,
                Err(VideoFailure::Codec(VideoError::WrongControl))
            ));
            let first_capture_us = clock.now_us().unwrap();
            next_writer
                .send_bootstrap_config(&mut sender, config(next), first_capture_us)
                .await
                .unwrap();
            receive_config(&mut next_reader, &mut receiver).await;
            assert!(matches!(
                next_writer
                    .send_au(&mut sender, first_ticket, first_au)
                    .await,
                Err(VideoFailure::Scope)
            ));
            let Record::AccessUnit(old_au) = old_record.record() else {
                panic!("expected retained AU");
            };
            assert_eq!(
                receiver.accept(old_record.scope(), old_au),
                Err(VideoError::WrongControl)
            );
            let idr = avcc(6, true);
            let ticket = next_writer
                .reserve_bootstrap(&mut sender, first_capture_us)
                .unwrap()
                .unwrap();
            assert_eq!(
                (ticket.scope(), ticket.sequence(), ticket.capture_us()),
                (next, 0, first_capture_us)
            );
            let first_au = au(ticket, &idr);
            assert!(matches!(
                writer.send_au(&mut sender, ticket, first_au).await,
                Err(VideoFailure::Stream(StreamFailure::StaleGeneration))
            ));
            drop((reader, writer));
            next_writer
                .send_au(&mut sender, ticket, first_au)
                .await
                .unwrap();
            receive_au(&mut next_reader, &mut receiver, first_au).await;

            // Fresh frames after a completed bootstrap are no longer capped
            // by recovery. Do not jump the clock of the live QUIC timers.
            tokio::time::sleep_until(bootstrap_end).await;
            let ticket = submit(&mut sender, next, clock);
            assert!(Instant::now() >= bootstrap_end);
            assert_eq!(ticket.sequence(), 1);
            let bytes = avcc(6, false);
            let next_au = au(ticket, &bytes);
            next_writer
                .send_au(&mut sender, ticket, next_au)
                .await
                .unwrap();
            receive_au(&mut next_reader, &mut receiver, next_au).await;
            let (finished, eof) = tokio::join!(next_writer.finish(), next_reader.receive());
            finished.unwrap();
            assert!(eof.unwrap().is_none());
            client.shutdown().await.unwrap();
        };
        let (end, ()) = tokio::join!(host.run(), exercise);
        end.unwrap();
        fixture.host.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn successor_reservation_rejects_at_and_after_cutoff_without_mutation() {
    for late in [Duration::ZERO, Duration::from_micros(1)] {
        successor_reservation_time_edge(ReservationEdge::Cutoff(late)).await;
    }
}

#[tokio::test]
async fn successor_reservation_rejects_source_age_before_the_cutoff_without_mutation() {
    successor_reservation_time_edge(ReservationEdge::SourceAge).await;
}

#[tokio::test]
async fn successor_reservation_before_cutoff_holds_fifo_through_later_write_refusal() {
    successor_reservation_time_edge(ReservationEdge::HoldTicket).await;
}

enum ReservationEdge {
    Cutoff(Duration),
    SourceAge,
    HoldTicket,
}

async fn successor_reservation_time_edge(edge: ReservationEdge) {
    within(async {
        let fixture = Fixture::new(CAP_VIDEO);
        let (host, client) =
            tokio::try_join!(fixture.host.accept(), fixture.dial_client()).unwrap();
        let mut client = client;
        let command = host.control();
        let mut status = command.status();
        let outgoing = host.data();
        let incoming = client.data();
        let (ran, ()) = tokio::join!(host.run(), async {
            command.advance_generation().unwrap();
            status
                .wait_for(|snap| snap.info.generation == 2)
                .await
                .unwrap();
            assert_eq!(
                client.receive().await.unwrap(),
                ClientUpdate::GenerationChanged
            );
            let cutoff = Instant::now() + Duration::from_secs(2);
            let lane = outgoing
                .open_video_with_bootstrap_deadline(cutoff)
                .await
                .unwrap();
            let mut reader = incoming.accept().await.unwrap().into_video().unwrap();
            let scope = reader.scope();
            assert_eq!(scope.video_generation, 2);
            // Advance only the writer's Tokio clock, not the endpoint drivers'.
            // As on Windows, the writer uses a separate timer-only runtime.
            let writer = tokio::task::spawn_blocking(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .start_paused(true)
                    .build()
                    .unwrap()
                    .block_on(async {
                        let clock = VideoClock::new();
                        let mut writer = lane.into_video(clock).unwrap();
                        assert_eq!(writer.scope(), scope);
                        let mut sender = VideoSender::new(scope).unwrap();
                        let until_cutoff = match edge {
                            ReservationEdge::SourceAge => FRAME_AGE_LIMIT_US + 2,
                            _ => 1,
                        };
                        let capture_at = cutoff - Duration::from_micros(until_cutoff);
                        tokio::time::advance(
                            capture_at.checked_duration_since(Instant::now()).unwrap(),
                        )
                        .await;
                        let capture_us = clock.now_us().unwrap();
                        writer
                            .send_bootstrap_config(&mut sender, config(scope), capture_us)
                            .await
                            .unwrap();
                        assert_eq!(
                            Instant::now(),
                            capture_at,
                            "config completed before cutover"
                        );
                        let (at, expected_age) = match edge {
                            ReservationEdge::Cutoff(late) => (cutoff + late, false),
                            ReservationEdge::SourceAge => (cutoff - Duration::from_micros(1), true),
                            ReservationEdge::HoldTicket => {
                                let ticket = writer
                                    .reserve_bootstrap(&mut sender, capture_us)
                                    .unwrap()
                                    .unwrap();
                                assert_eq!(
                                    (ticket.scope(), ticket.sequence(), ticket.capture_us()),
                                    (scope, 0, capture_us)
                                );
                                assert_eq!(
                                    sender.release_retired(ticket),
                                    Err(VideoError::NotRetired)
                                );
                                tokio::time::advance(Duration::from_micros(1)).await;
                                let idr = avcc(6, true);
                                assert!(matches!(
                                    writer.send_au(&mut sender, ticket, au(ticket, &idr)).await,
                                    Err(VideoFailure::Stream(
                                        StreamFailure::VideoBootstrapDeadline
                                    ))
                                ));
                                let next = VideoScope {
                                    control_generation: 3,
                                    video_generation: 3,
                                    ..scope
                                };
                                assert_eq!(sender.advance(next), Err(VideoError::Outstanding));
                                sender.release_retired(ticket).unwrap();
                                sender.advance(next).unwrap();
                                return None;
                            }
                        };
                        tokio::time::advance(at - Instant::now()).await;
                        assert_eq!(Instant::now(), at);
                        let now_us = clock.now_us().unwrap();
                        assert_eq!(now_us - capture_us > FRAME_AGE_LIMIT_US, expected_age);
                        let before = format!("{sender:?}");
                        let result = writer.reserve_bootstrap(&mut sender, capture_us);
                        assert_reservation_unchanged(&mut sender, scope, now_us, &before, &result);
                        if expected_age {
                            assert!(matches!(result, Err(VideoFailure::FrameAge)), "{result:?}");
                        } else {
                            assert!(
                                matches!(
                                    result,
                                    Err(VideoFailure::Stream(
                                        StreamFailure::VideoBootstrapDeadline
                                    ))
                                ),
                                "{result:?}"
                            );
                        }
                        Some(writer)
                    })
            })
            .await
            .unwrap();
            if let Some(writer) = writer {
                let mut receiver = VideoReceiver::new(scope).unwrap();
                receive_config(&mut reader, &mut receiver).await;
                drop(writer);
                assert!(reader.receive().await.unwrap_err().is_retired_lane_reset());
            }
            drop(reader);
            client.shutdown().await.unwrap();
        });
        ran.unwrap();
        fixture.host.shutdown().await.unwrap();
    })
    .await;
}

fn assert_reservation_unchanged(
    sender: &mut VideoSender<()>,
    scope: VideoScope,
    now_us: u64,
    before: &str,
    result: &Result<Option<union_core::video::Submission>, VideoFailure>,
) {
    // Debug includes the offered capture/watermark, outstanding FIFO, next
    // sequence, last time and retirement state. Compare before probing them.
    assert_eq!(
        format!("{sender:?}"),
        before,
        "reservation changed sender: {result:?}"
    );
    assert!(
        sender.submit(scope, now_us).unwrap().is_none(),
        "no capture left by offer"
    );
    // Disposable core-only probe: no bytes or new work go through the lane.
    sender.offer(scope, now_us, ()).unwrap();
    let (ticket, ()) = sender.submit(scope, now_us).unwrap().unwrap();
    assert_eq!(ticket.sequence(), 0, "no sequence consumed");
    sender.retire(scope).unwrap();
    sender.release_retired(ticket).unwrap();
}

#[tokio::test]
async fn successor_reservation_rejects_stale_authority_after_config_without_mutation() {
    within(async {
        let fixture = Fixture::new(CAP_VIDEO);
        let (host, client) =
            tokio::try_join!(fixture.host.accept(), fixture.dial_client()).unwrap();
        let mut client = client;
        let command = host.control();
        let mut status = command.status();
        let outgoing = host.data();
        let incoming = client.data();
        let (ran, ()) = tokio::join!(host.run(), async {
            command.advance_generation().unwrap();
            status
                .wait_for(|snap| snap.info.generation == 2)
                .await
                .unwrap();
            assert_eq!(
                client.receive().await.unwrap(),
                ClientUpdate::GenerationChanged
            );
            let cutoff = Instant::now() + Duration::from_secs(2);
            let clock = VideoClock::new();
            let mut writer = outgoing
                .open_video_with_bootstrap_deadline(cutoff)
                .await
                .unwrap()
                .into_video(clock)
                .unwrap();
            let scope = writer.scope();
            assert_eq!(scope.video_generation, 2);
            let mut sender = VideoSender::new(scope).unwrap();
            let mut reader = incoming.accept().await.unwrap().into_video().unwrap();
            let mut receiver = VideoReceiver::new(scope).unwrap();
            let capture_us = clock.now_us().unwrap();
            writer
                .send_bootstrap_config(&mut sender, config(scope), capture_us)
                .await
                .unwrap();
            receive_config(&mut reader, &mut receiver).await;

            // General B2 loopback allows another verified advance to let us
            // witness a stale handle while the bound sender itself is active.
            command.advance_generation().unwrap();
            status
                .wait_for(|snap| snap.info.generation == 3)
                .await
                .unwrap();
            assert_eq!(
                client.receive().await.unwrap(),
                ClientUpdate::GenerationChanged
            );
            let now_us = clock.now_us().unwrap();
            assert!(Instant::now() < cutoff && now_us - capture_us <= FRAME_AGE_LIMIT_US);
            let before = format!("{sender:?}");
            let result = writer.reserve_bootstrap(&mut sender, capture_us);
            assert_reservation_unchanged(&mut sender, scope, now_us, &before, &result);
            assert!(
                matches!(
                    result,
                    Err(VideoFailure::Stream(StreamFailure::StaleGeneration))
                ),
                "{result:?}"
            );
            drop((reader, writer));
            client.shutdown().await.unwrap();
        });
        ran.unwrap();
        fixture.host.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn cancel_the_same_pending_video_write_retires_lane_and_fifo() {
    pending_video_write_retires_lane_and_fifo(PendingWriteEnd::Cancel).await;
}

#[tokio::test]
async fn frame_age_alone_wakes_the_pending_video_write_and_retires_lane_and_fifo() {
    pending_video_write_retires_lane_and_fifo(PendingWriteEnd::FrameAge).await;
}

enum PendingWriteEnd {
    Cancel,
    FrameAge,
}

async fn before_watchdog<T>(deadline: Instant, work: impl Future<Output = T>) -> Option<T> {
    let watchdog = tokio::time::sleep_until(deadline);
    tokio::pin!(watchdog, work);
    poll_fn(|cx| {
        // Unlike timeout_at, never let the watchdog's wake poll the work
        // after the deadline and turn a missing wake into a passing test.
        if watchdog.as_mut().poll(cx).is_ready() || Instant::now() >= deadline {
            return Poll::Ready(None);
        }
        work.as_mut().poll(cx).map(Some)
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn watchdog_never_polls_work_after_it_expires() {
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut polled = false;
    let work = poll_fn(|_| {
        polled = true;
        // Simulate work that can finish if polled late but never wakes itself.
        if Instant::now() >= deadline {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    });
    assert_eq!(before_watchdog(deadline, work).await, None);
    assert!(polled);
}

async fn pending_video_write_retires_lane_and_fifo(end: PendingWriteEnd) {
    within(async {
        let fixture = Fixture::new(CAP_VIDEO);
        let (host, client) = tokio::join!(fixture.host.accept(), fixture.dial_client());
        let host = host.unwrap();
        let client = client.unwrap();
        let outgoing = host.data();
        let incoming = client.data();
        let clock = VideoClock::new();
        let mut writer = outgoing
            .open(DataKind::Video)
            .await
            .unwrap()
            .into_video(clock)
            .unwrap();
        let mut reader = incoming.accept().await.unwrap().into_video().unwrap();
        let scope = writer.scope();
        let mut sender = VideoSender::new(scope).unwrap();
        let mut receiver = VideoReceiver::new(reader.scope()).unwrap();
        transfer_config(&mut writer, &mut reader, &mut sender, &mut receiver).await;
        let head = submit(&mut sender, scope, clock);
        let tail = submit(&mut sender, scope, clock);
        let bytes = avcc(3 * MAX_DATA_BODY, true);
        let au = au(head, &bytes);
        {
            let pending = writer.send_au(&mut sender, head, au);
            tokio::pin!(pending);
            poll_fn(|cx| {
                assert!(pending.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            match end {
                PendingWriteEnd::Cancel => {
                    // Dropping the same pending write resets the partial AU.
                }
                PendingWriteEnd::FrameAge => {
                    // No application read can replenish credit before this
                    // returns. The test guard is shorter than B2's I/O limit.
                    let watchdog_at = Instant::now() + Duration::from_secs(1);
                    let result = before_watchdog(watchdog_at, &mut pending)
                        .await
                        .expect("the pending write did not wake on frame age");
                    assert!(
                        matches!(
                            result,
                            Err(VideoFailure::Codec(VideoError::Retired) | VideoFailure::FrameAge)
                        ),
                        "expected frame-age retirement, got {result:?}"
                    );
                }
            }
        }
        assert!(matches!(
            writer.send_au(&mut sender, head, au).await,
            Err(VideoFailure::Stream(StreamFailure::Closed))
        ));
        assert!(matches!(
            outgoing.open(DataKind::Video).await,
            Err(StreamFailure::Capacity)
        ));
        assert_eq!(
            sender.finish_delivered(head, clock.now_us().unwrap()),
            Err(VideoError::Retired)
        );
        assert_eq!(sender.release_retired(tail), Err(VideoError::WrongSequence));
        sender.release_retired(head).unwrap();
        sender.release_retired(tail).unwrap();
        use quinn::{ReadError, ReadExactError};
        let error = reader.receive().await.unwrap_err();
        assert!(
            matches!(error,
            VideoFailure::Stream(StreamFailure::Read(ReadError::Reset(code)) |
                StreamFailure::Truncated(ReadExactError::ReadError(ReadError::Reset(code))))
            if code.into_inner() == 0x110),
            "expected transport reset, got {error:?}"
        );
        assert!(matches!(
            reader.receive().await,
            Err(VideoFailure::Stream(StreamFailure::Closed))
        ));
        drop(host);
        client.shutdown().await.unwrap();
        fixture.host.shutdown().await.unwrap();
    })
    .await;
}
