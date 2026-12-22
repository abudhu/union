use std::{cell::Cell, sync::mpsc, time::Duration};

use super::*;
use crate::{
    presentation::{EnqueueStatus, PictureStamp, Presenter, Renderer, test_support::TestAuthority},
    stream::tests::{FIRST, NEXT, au, au_with_duration, config},
};

const LIMIT: Duration = Duration::from_secs(2);

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum Step {
    Config,
    Picture(u64),
    Eof,
    Pending,
    Reset,
    Deadline,
    Closed,
    Dropped,
}

struct Script {
    steps: std::vec::IntoIter<Step>,
    log: mpsc::Sender<Step>,
}

fn script(steps: Vec<Step>) -> (Script, mpsc::Receiver<Step>) {
    let (log, seen) = mpsc::channel();
    (
        Script {
            steps: steps.into_iter(),
            log,
        },
        seen,
    )
}

impl LaneReader for Script {
    type Owned = Record<'static>;

    async fn read(&mut self) -> Result<Option<Self::Owned>, ReadFailure> {
        let step = self.steps.next().expect("read after terminal");
        self.log.send(step).unwrap();
        match step {
            Step::Config => Ok(Some(config(FIRST))),
            Step::Picture(seq) => Ok(Some(au(FIRST, seq, 100 + seq))),
            Step::Eof => Ok(None),
            Step::Pending => std::future::pending().await,
            Step::Reset => Err(ReadFailure::Reset),
            Step::Deadline => Err(VideoFailure::ReadDeadline.into()),
            Step::Closed => Err(VideoFailure::Stream(StreamFailure::Closed).into()),
            Step::Dropped => unreachable!(),
        }
    }

    fn unpack(record: &Self::Owned) -> (VideoScope, Record<'_>) {
        (FIRST, *record)
    }
}

impl Drop for Script {
    fn drop(&mut self) {
        let _ = self.log.send(Step::Dropped);
    }
}

struct Device<'a> {
    complete: &'a dyn Fn(Timing),
    shutdown: &'a Cell<usize>,
    fail_shutdown: bool,
}

impl DecodeBackend for Device<'_> {
    type Image = ();
    fn submit(&mut self, _: &[u8], _: Timing) -> Result<(), String> {
        Ok(())
    }
    fn complete(&mut self, timing: Timing) -> Result<(), String> {
        (self.complete)(timing);
        Ok(())
    }
    fn shutdown(&mut self) -> Result<(), String> {
        self.shutdown.set(self.shutdown.get() + 1);
        if self.fail_shutdown {
            return Err("drain failed".into());
        }
        Ok(())
    }
    fn stats(&self) -> NativeStats {
        NativeStats::default()
    }
}

fn gate() -> (
    watch::Sender<Option<LaneEnd>>,
    watch::Sender<Option<EnqueueAttempt>>,
    DecoderGate,
) {
    let (stop, receiver) = watch::channel(None);
    let (ui, presentation) = watch::channel(None);
    (
        stop,
        ui,
        DecoderGate {
            frame_ready: Default::default(),
            presentation,
            stop: receiver,
        },
    )
}

struct Display {
    scope: VideoScope,
    ready: bool,
    next: u64,
}

impl Renderer<()> for Display {
    fn enqueue(
        &mut self,
        scope: VideoScope,
        meta: AuMeta,
        _: &(),
        _: PictureStamp,
    ) -> Result<EnqueueStatus, String> {
        assert_eq!((scope, meta.sequence), (self.scope, self.next));
        if self.ready {
            self.next += 1;
        }
        Ok(if self.ready {
            EnqueueStatus::Enqueued(0)
        } else {
            EnqueueStatus::Started
        })
    }

    fn flush(&mut self) -> Result<bool, String> {
        panic!("no rollover during ordered playback")
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn one_ordered_read_ahead_during_open_decode_and_enqueue() {
    use Step::*;
    let (reader, seen) = script(vec![Config, Picture(0), Picture(1), Picture(2), Eof]);
    let owner = TestAuthority::new(FIRST);
    let (_stop, ui, gate) = gate();
    let shutdown = Cell::new(0);
    let decoded = Cell::new(0);
    let ready = gate.frame_ready.clone();
    let complete = |timing: Timing| {
        let seq = decoded.get();
        assert_eq!(timing.pts_us, seq * 33333);
        if seq == 0 {
            assert_eq!(
                seen.recv_timeout(LIMIT),
                Ok(Picture(1)),
                "decode stalled intake"
            );
        }
        decoded.set(seq + 1);
    };
    let mut chain = Chain::new(owner.source(FIRST)).unwrap();
    let (mut output, mut presenter) = Presenter::pair(owner.clone());
    output.bind(&chain.source).unwrap();
    chain.presentation = Some(output);
    let playback = play(
        &mut chain,
        reader,
        gate,
        false,
        |_| {
            assert_eq!(seen.recv_timeout(LIMIT), Ok(Config));
            assert_eq!(
                seen.recv_timeout(LIMIT),
                Ok(Picture(0)),
                "open stalled intake"
            );
            Ok(Device {
                complete: &complete,
                shutdown: &shutdown,
                fail_shutdown: false,
            })
        },
        || panic!("unexpected reset"),
    );
    let renderer = async {
        let mut display = Display {
            scope: FIRST,
            ready: false,
            next: 0,
        };
        for n in 1..=3 {
            ready.notified().await;
            display.ready = false;
            presenter.service(&owner, &mut display).unwrap();
            if n == 2 {
                assert_eq!(
                    seen.recv_timeout(LIMIT),
                    Ok(Picture(2)),
                    "ack stalled intake"
                );
            }
            if n == 3 {
                assert_eq!(seen.recv_timeout(LIMIT), Ok(Eof));
                assert_eq!(seen.recv_timeout(LIMIT), Ok(Dropped));
            }
            assert!(seen.try_recv().is_err(), "more than one read ahead");
            assert_eq!(decoded.get(), n, "decoded without renderer acknowledgment");
            assert_eq!(shutdown.get(), 0, "premature drain on read-ahead FIN");
            display.ready = true;
            presenter.service(&owner, &mut display).unwrap();
            assert_eq!(display.next, n as u64);
            ui.send(presenter.report().last_attempt).unwrap();
        }
        Instant::now()
    };
    let (end, acknowledged) = tokio::time::timeout(LIMIT + LIMIT, async {
        tokio::join!(biased; playback, renderer)
    })
    .await
    .unwrap();
    assert_eq!(end.result, Ok(()));
    assert_eq!(end.end, LaneEnd::Eof);
    assert!(end.eof_observed_at.unwrap() <= acknowledged);
    assert!(end.configured && chain.report.clean_eof);
    assert_eq!(chain.report.completed, 3);
    assert_eq!(shutdown.get(), 1);
}

// The test supplies the next wire record only when its receipt clock is due.
// A separate FIN lets us observe that the reader exited before the final ACK.
struct Feed {
    scope: VideoScope,
    records: tokio::sync::mpsc::Receiver<Option<Record<'static>>>,
}

impl LaneReader for Feed {
    type Owned = (VideoScope, Record<'static>);

    async fn read(&mut self) -> Result<Option<Self::Owned>, ReadFailure> {
        Ok(self.records.recv().await.unwrap().map(|r| (self.scope, r)))
    }

    fn unpack(record: &Self::Owned) -> (VideoScope, Record<'_>) {
        *record
    }
}

// Keep virtual time fixed while the real reader thread completes a handoff.
async fn drive_until(
    mut playback: std::pin::Pin<&mut impl Future<Output = LanePlayback>>,
    ready: impl Fn() -> bool,
) {
    let deadline = Instant::now() + LIMIT;
    loop {
        let turn = poll_fn(|cx| Poll::Ready(playback.as_mut().poll(cx))).await;
        assert!(turn.is_pending(), "playback ended before the final ACK");
        if ready() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "ordered intake stopped at fixed virtual time"
        );
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn sharp_decode_overlaps_one_render_job_without_acknowledging_it() {
    use tokio::time::{Instant as Clock, advance};

    // The next 60 Hz AU arrives 16.667 ms into a 24 ms Sharp job.
    // View-only is the serial control: both runs use the same rendered sequence.
    for interactive in [false, true] {
        let owner = TestAuthority::new(FIRST);
        let (_stop, ui, gate) = gate();
        let (tx, records) = tokio::sync::mpsc::channel(2);
        let duration = union_core::session::ViewRate::Hz60.duration_us();
        let picture = |seq| {
            tx.try_send(Some(au_with_duration(
                FIRST,
                seq,
                100 + seq * u64::from(duration),
                duration,
            )))
            .unwrap();
        };
        let shutdown = Cell::new(0);
        let decoded = Cell::new(0);
        let third_decode = Cell::new(None);
        let complete = |timing: Timing| {
            assert_eq!(timing.pts_us, decoded.get() * i64::from(duration));
            if decoded.get() == 2 {
                third_decode.set(Some(Clock::now()));
            }
            decoded.set(decoded.get() + 1);
        };
        let (mut output, mut presenter) = Presenter::pair(owner.clone());
        let mut display = Display {
            scope: FIRST,
            ready: true,
            next: 0,
        };
        let mut chain = Chain::new(owner.source(FIRST)).unwrap();
        output.bind(&chain.source).unwrap();
        chain.presentation = Some(output);
        let end = {
            let mut playback = pin!(play(
                &mut chain,
                Feed {
                    scope: FIRST,
                    records,
                },
                gate,
                interactive,
                |_| Ok(Device {
                    complete: &complete,
                    shutdown: &shutdown,
                    fail_shutdown: false,
                }),
                || panic!("no reset"),
            ));
            tx.try_send(Some(config(FIRST))).unwrap();
            picture(0);
            drive_until(playback.as_mut(), || decoded.get() == 1).await;
            display.ready = false;
            presenter.service(&owner, &mut display).unwrap();
            ui.send(presenter.report().last_attempt).unwrap();
            picture(1);
            drive_until(playback.as_mut(), || tx.capacity() == 2).await;
            advance(ENQUEUE_GRACE + Duration::from_millis(1)).await;
            drive_until(playback.as_mut(), || true).await;
            assert_eq!(decoded.get(), 1, "a Started first IDR is not an enqueue");
            display.ready = true;
            presenter.service(&owner, &mut display).unwrap();
            ui.send(presenter.report().last_attempt).unwrap();

            drive_until(playback.as_mut(), || decoded.get() == 2).await;
            display.ready = false;
            presenter.service(&owner, &mut display).unwrap();
            ui.send(presenter.report().last_attempt).unwrap();
            advance(Duration::from_micros(u64::from(duration))).await;
            let arrival = Clock::now();
            picture(2);
            if interactive {
                drive_until(playback.as_mut(), || decoded.get() == 3).await;
                assert_eq!(display.next, 1, "decode must not enqueue the pinned image");
            } else {
                drive_until(playback.as_mut(), || tx.capacity() == 2).await;
            }
            let remaining = Duration::from_micros(7_333);
            advance(remaining).await;
            display.ready = true;
            presenter.service(&owner, &mut display).unwrap();
            ui.send(presenter.report().last_attempt).unwrap();
            drive_until(playback.as_mut(), || decoded.get() == 3).await;
            let wait = third_decode.get().unwrap() - arrival;
            eprintln!(
                "interactive={interactive} synthetic arrival-to-decode: {} us",
                wait.as_micros()
            );
            assert_eq!(
                wait,
                if interactive {
                    Duration::ZERO
                } else {
                    remaining
                }
            );

            tx.try_send(None).unwrap();
            drive_until(playback.as_mut(), || tx.is_closed()).await;
            assert_eq!(shutdown.get(), 0, "prior enqueue cannot ACK the last image");
            presenter.service(&owner, &mut display).unwrap();
            ui.send(presenter.report().last_attempt).unwrap();
            assert_eq!(display.next, 3);
            playback.await
        };
        assert_eq!(end.end, LaneEnd::Eof);
        assert_eq!(end.result, Ok(()));
        assert_eq!(shutdown.get(), 1);
        assert!(chain.report.clean_eof);
        assert_eq!(chain.report.replaced_images, 0);
        assert_eq!(
            chain.report.decoded_ahead_of_enqueue,
            usize::from(interactive)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn blocked_ui_drains_only_interactive_lanes_and_waits_for_the_actual_last_enqueue() {
    use tokio::time::{Instant as Clock, advance};

    for (interactive, scope, terminal) in [
        (false, FIRST, LaneEnd::Eof),
        (true, NEXT, LaneEnd::Eof),
        (true, FIRST, LaneEnd::Notice),
        (true, NEXT, LaneEnd::Cancelled),
    ] {
        let owner = TestAuthority::new(FIRST);
        let (stop, ui, gate) = gate();
        let (tx, records) = tokio::sync::mpsc::channel(2);
        let picture = |seq| tx.try_send(Some(au(scope, seq, 100 + seq))).unwrap();
        let shutdown = Cell::new(0);
        let decoded = Cell::new(0);
        let complete = |timing: Timing| {
            assert_eq!(timing.pts_us, decoded.get() * 33333);
            decoded.set(decoded.get() + 1);
        };
        let (mut output, mut presenter) = Presenter::pair(owner.clone());
        let mut display = Display {
            scope,
            ready: true,
            next: 0,
        };
        let mut chain = Chain::new(owner.source(FIRST)).unwrap();
        output.bind(&chain.source).unwrap();
        chain.presentation = Some(output);
        if scope == NEXT {
            chain.retire().unwrap();
            owner.set(Some(NEXT));
            chain.advance(owner.source(NEXT)).unwrap();
        }
        let end = {
            let mut playback = pin!(play(
                &mut chain,
                Feed { scope, records },
                gate,
                interactive,
                |_| Ok(Device {
                    complete: &complete,
                    shutdown: &shutdown,
                    fail_shutdown: false,
                }),
                || panic!("no reset"),
            ));
            tx.try_send(Some(config(scope))).unwrap();
            picture(0);
            drive_until(playback.as_mut(), || decoded.get() == 1).await;
            picture(1);
            drive_until(playback.as_mut(), || tx.capacity() == 2).await;
            advance(Duration::from_millis(300)).await;
            drive_until(playback.as_mut(), || true).await;
            assert_eq!(decoded.get(), 1, "first IDR replaced before enqueue");
            presenter.service(&owner, &mut display).unwrap();
            ui.send(presenter.report().last_attempt).unwrap();
            drive_until(playback.as_mut(), || decoded.get() == 2).await;
            picture(2);
            drive_until(playback.as_mut(), || tx.capacity() == 2).await;
            advance(ENQUEUE_GRACE - Duration::from_millis(1)).await;
            drive_until(playback.as_mut(), || true).await;
            assert_eq!(decoded.get(), 2, "a healthy turn lost its image");
            if interactive {
                advance(Duration::from_millis(2)).await;
                drive_until(playback.as_mut(), || decoded.get() == 3).await;
                // A >250 ms AppKit stall, with a new AU every 16 ms. No
                // further per-image grace may slow the ordered decoder.
                struct Busy;
                impl Renderer<()> for Busy {
                    fn enqueue(
                        &mut self,
                        _: VideoScope,
                        _: AuMeta,
                        _: &(),
                        _: PictureStamp,
                    ) -> Result<EnqueueStatus, String> {
                        Ok(EnqueueStatus::Busy)
                    }
                    fn flush(&mut self) -> Result<bool, String> {
                        unreachable!()
                    }
                }
                for seq in 3..=20 {
                    // A responsive UI polling the old job is still blocked.
                    // No new source was accepted; no additional grace is due.
                    let previous = presenter.report().last_attempt;
                    presenter.service(&owner, &mut Busy).unwrap();
                    assert_eq!(presenter.report().last_attempt, previous);
                    advance(Duration::from_millis(16)).await;
                    picture(seq);
                    drive_until(playback.as_mut(), || decoded.get() == seq as i64 + 1).await;
                }
                assert!(presenter.image_deadline().is_none());
                assert_eq!(presenter.report().enqueued, 1);
                if terminal == LaneEnd::Eof {
                    let received = Clock::now();
                    // On resume, Sharp pins the borrowed source so its
                    // successor can decode into the only waiting slot.
                    display.ready = false;
                    display.next = 20;
                    presenter.service(&owner, &mut display).unwrap();
                    ui.send(presenter.report().last_attempt).unwrap();
                    drive_until(playback.as_mut(), || true).await;
                    picture(21);
                    drive_until(playback.as_mut(), || decoded.get() == 22).await;
                    picture(22);
                    drive_until(playback.as_mut(), || tx.capacity() == 2).await;
                    advance(Duration::from_millis(12)).await;
                    drive_until(playback.as_mut(), || true).await;
                    assert_eq!(decoded.get(), 22, "only one decode ahead of Sharp");
                    display.ready = true;
                    presenter.service(&owner, &mut display).unwrap();
                    presenter.observe(presenter.last_submission());
                    assert_eq!(
                        presenter.image_deadline(),
                        Some(received + Duration::from_millis(250))
                    );
                    ui.send(presenter.report().last_attempt).unwrap();
                    drive_until(playback.as_mut(), || true).await;
                    assert_eq!(
                        decoded.get(),
                        22,
                        "old ACK cannot release the waiting frame"
                    );
                    // The stalled renderer still allows ordered decoding
                    // after the waiting frame's grace has elapsed.
                    advance(ENQUEUE_GRACE).await;
                    drive_until(playback.as_mut(), || decoded.get() == 23).await;
                    display.next = 22;
                }
            } else {
                advance(Duration::from_millis(300)).await;
                drive_until(playback.as_mut(), || true).await;
                assert_eq!(decoded.get(), 2, "view-only bypassed its enqueue gate");
                presenter.service(&owner, &mut display).unwrap();
                ui.send(presenter.report().last_attempt).unwrap();
                drive_until(playback.as_mut(), || decoded.get() == 3).await;
            }

            if terminal == LaneEnd::Eof {
                tx.try_send(None).unwrap();
                drive_until(playback.as_mut(), || tx.is_closed()).await;
                // Even after FIN, a delayed ACK for the prior image and
                // backpressure on the last one cannot authorize a drain.
                if interactive {
                    ui.send(presenter.report().last_attempt).unwrap();
                    drive_until(playback.as_mut(), || true).await;
                }
                display.ready = false;
                presenter.service(&owner, &mut display).unwrap();
                ui.send(presenter.report().last_attempt).unwrap();
                advance(Duration::from_millis(300)).await;
                drive_until(playback.as_mut(), || true).await;
                assert_eq!(shutdown.get(), 0);
                display.ready = true;
                presenter.service(&owner, &mut display).unwrap();
                assert!(presenter.image_deadline().is_none());
                ui.send(presenter.report().last_attempt).unwrap();
            } else {
                if terminal == LaneEnd::Notice {
                    owner.set(Some(NEXT));
                }
                stop.send(Some(terminal)).unwrap();
            }
            playback.await
        };
        assert_eq!(end.end, terminal);
        assert_eq!(end.result, Ok(()));
        assert_eq!(shutdown.get(), 1);
        assert_eq!(chain.report.clean_eof, terminal == LaneEnd::Eof);
        let completed = decoded.get() as usize;
        assert_eq!(chain.report.received, completed);
        assert_eq!(chain.report.submitted, completed);
        assert_eq!(chain.report.completed, completed);
        assert_eq!(
            chain.report.replaced_images,
            if interactive && terminal == LaneEnd::Eof {
                20
            } else if interactive {
                19
            } else {
                0
            }
        );
        assert_eq!(
            presenter.report().enqueued,
            if terminal == LaneEnd::Eof { 3 } else { 1 }
        );
        assert!(presenter.image_deadline().is_none());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn retirement_cancels_partial_and_queued_records_before_rebinding() {
    use Step::*;
    for pending in [Pending, Picture(0)] {
        let (reader, seen) = script(vec![Config, pending]);
        let owner = TestAuthority::new(FIRST);
        let (stop, _ui, gate) = gate();
        let shutdown = Cell::new(0);
        let mut chain = Chain::new(owner.source(FIRST)).unwrap();
        let end = play(
            &mut chain,
            reader,
            gate,
            false,
            |_| {
                assert_eq!(seen.recv_timeout(LIMIT), Ok(Config));
                assert_eq!(seen.recv_timeout(LIMIT), Ok(pending));
                owner.set(Some(NEXT));
                stop.send(Some(LaneEnd::Notice)).unwrap();
                assert_eq!(seen.recv_timeout(LIMIT), Ok(Dropped));
                Ok(Device {
                    complete: &|_| panic!("retired record reached decoder"),
                    shutdown: &shutdown,
                    fail_shutdown: false,
                })
            },
            || panic!("cancellation is not RESET"),
        )
        .await;
        assert_eq!(end.end, LaneEnd::Notice);
        assert_eq!(end.result, Ok(()));
        assert!(end.configured && !chain.report.clean_eof);
        assert_eq!(chain.report.received, 0);
        assert_eq!(end.received_picture, pending == Picture(0));
        assert_eq!(shutdown.get(), 1);
        assert!(
            chain
                .advance(TestAuthority::new(NEXT).source(NEXT))
                .is_err()
        );
        chain.advance(owner.source(NEXT)).unwrap();
        assert!(
            chain.session.is_none(),
            "rebind created a decoder before config"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn delayed_read_ahead_can_decode_but_cannot_rearm_input() {
    use std::{future::poll_fn, pin::pin, task::Poll};
    let (reader, _seen) = script(vec![Step::Picture(0), Step::Pending]);
    let (_stop, _ui, gate) = gate();
    let (slot, mut queued) = tokio::sync::mpsc::channel(1);
    let mut received = false;
    let mut read = pin!(read_ahead(
        reader,
        gate.stop,
        slot,
        || panic!(),
        &mut received
    ));
    assert!(
        poll_fn(|cx| Poll::Ready(read.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    tokio::time::advance(Duration::from_millis(251)).await;
    let (picture, received) = queued.try_recv().unwrap();
    let shutdown = Cell::new(0);
    let owner = TestAuthority::new(FIRST);
    let (mut output, mut presenter) = Presenter::pair(owner.clone());
    let mut chain = Chain::new(owner.source(FIRST)).unwrap();
    output.bind(&chain.source).unwrap();
    chain.presentation = Some(output);
    chain
        .admit(FIRST, config(FIRST), |_| {
            Ok(Device {
                complete: &|_| (),
                shutdown: &shutdown,
                fail_shutdown: false,
            })
        })
        .unwrap();
    chain
        .admit_received(FIRST, picture, received, |_| unreachable!(), None)
        .unwrap();
    let mut display = Display {
        scope: FIRST,
        ready: true,
        next: 0,
    };
    presenter.service(&owner, &mut display).unwrap();
    assert_eq!(display.next, 1);
    presenter.observe(presenter.last_submission());
    assert_eq!(
        presenter.timing().receive_to_submit.max,
        Duration::from_millis(251)
    );
    assert!(presenter.image_deadline().is_none());
    chain
        .admit(FIRST, au(FIRST, 1, 101), |_| unreachable!())
        .unwrap();
    presenter.service(&owner, &mut display).unwrap();
    presenter.observe(presenter.last_submission());
    assert!(presenter.image_deadline().is_some());
    chain.retire().unwrap();
}

#[tokio::test]
async fn full_slot_blocks_even_the_start_of_the_next_read() {
    use Step::*;
    use std::{future::poll_fn, pin::pin, task::Poll};

    let (reader, seen) = script(vec![Config, Picture(0), Picture(1)]);
    let (_stop, _ui, gate) = gate();
    let (slot, mut queued) = tokio::sync::mpsc::channel(1);
    let mut received = false;
    let mut read = pin!(read_ahead(
        reader,
        gate.stop,
        slot,
        || panic!(),
        &mut received
    ));
    for expected in [Config, Picture(0)] {
        let poll = poll_fn(|cx| Poll::Ready(read.as_mut().poll(cx))).await;
        assert!(poll.is_pending());
        assert_eq!(seen.try_recv(), Ok(expected));
        assert_eq!(seen.try_recv(), Err(mpsc::TryRecvError::Empty));
        queued.try_recv().unwrap();
    }
    drop(queued);
    assert!(matches!(read.await, ReadEnd::Stopped));
    assert_eq!(seen.try_recv(), Ok(Dropped));
}

#[tokio::test]
async fn cancel_joins_partial_reader_and_notice_before_start_reads_nothing() {
    use Step::*;
    use std::{future::poll_fn, pin::pin, task::Poll};

    for early in [true, false] {
        let (reader, seen) = script(vec![Pending]);
        let owner = TestAuthority::new(FIRST);
        let (stop, _ui, gate) = gate();
        let mut chain = Chain::<Device<'_>, _>::new(owner.source(FIRST)).unwrap();
        if early {
            stop.send(Some(LaneEnd::Notice)).unwrap();
        }
        {
            let mut playback = pin!(play(
                &mut chain,
                reader,
                gate,
                false,
                |_| panic!("opened decoder without config"),
                || panic!("mistook cancellation for RESET"),
            ));
            if early {
                assert_eq!(playback.await.end, LaneEnd::Notice);
            } else {
                let poll = poll_fn(|cx| Poll::Ready(playback.as_mut().poll(cx))).await;
                assert!(poll.is_pending());
                assert_eq!(seen.recv_timeout(LIMIT), Ok(Pending));
            }
        }
        assert_eq!(seen.try_recv(), Ok(Dropped), "reader outlived playback");
    }
}

#[tokio::test]
async fn authorization_lost_with_an_assembled_picture_refuses_submission() {
    use Step::*;
    let (reader, seen) = script(vec![Config, Picture(0), Pending]);
    let owner = TestAuthority::new(FIRST);
    let (_stop, _ui, gate) = gate();
    let shutdown = Cell::new(0);
    let mut chain = Chain::new(owner.source(FIRST)).unwrap();
    let end = play(
        &mut chain,
        reader,
        gate,
        false,
        |_| {
            assert_eq!(seen.recv_timeout(LIMIT), Ok(Config));
            assert_eq!(seen.recv_timeout(LIMIT), Ok(Picture(0)));
            owner.set(Some(NEXT));
            Ok(Device {
                complete: &|_| panic!("admitted a retired picture"),
                shutdown: &shutdown,
                fail_shutdown: false,
            })
        },
        || panic!("stale is not reset"),
    )
    .await;
    assert_eq!(end.end, LaneEnd::Stale);
    assert_eq!(chain.report.submitted, 0);
    assert_eq!(shutdown.get(), 1);
    assert_eq!(seen.try_iter().last(), Some(Dropped));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn disconnect_during_decode_discards_the_image_but_preserves_drain_failure() {
    use Step::*;
    for fail_shutdown in [false, true] {
        let (reader, seen) = script(vec![Config, Picture(0), Pending]);
        let owner = TestAuthority::new(FIRST);
        let (stop, _ui, gate) = gate();
        let shutdown = Cell::new(0);
        let (mut output, presenter) = Presenter::pair(owner.clone());
        let presenter = Cell::new(Some(presenter));
        let complete = |_: Timing| {
            for step in [Config, Picture(0), Pending] {
                assert_eq!(seen.recv_timeout(LIMIT), Ok(step));
            }
            stop.send(Some(LaneEnd::Cancelled)).unwrap();
            owner.set(None);
            drop(presenter.take());
        };
        let mut chain = Chain::new(owner.source(FIRST)).unwrap();
        output.bind(&chain.source).unwrap();
        chain.presentation = Some(output);
        let end = play(
            &mut chain,
            reader,
            gate,
            false,
            |_| {
                Ok(Device {
                    complete: &complete,
                    shutdown: &shutdown,
                    fail_shutdown,
                })
            },
            || panic!("cancellation is not a retired-lane reset"),
        )
        .await;
        assert_eq!(end.end, LaneEnd::Cancelled);
        assert_eq!(
            end.result,
            if fail_shutdown {
                Err("decoder teardown: drain failed".into())
            } else {
                Ok(())
            }
        );
        assert_eq!(shutdown.get(), 1);
        assert_eq!(seen.try_recv(), Ok(Dropped));
        assert_eq!(chain.report.completed, 1);
        assert!(!chain.report.clean_eof);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn observed_terminals_survive_notice_and_shutdown_during_decode() {
    use Step::*;
    for terminal in [Reset, Eof, Deadline, Closed] {
        for notice in [false, true] {
            let (reader, seen) = script(vec![Config, Picture(0), terminal]);
            let owner = TestAuthority::new(FIRST);
            let (stop, _ui, gate) = gate();
            let stop = Cell::new(Some(stop));
            let shutdown = Cell::new(0);
            let (reset, observed) = mpsc::channel();
            let complete = |_: Timing| {
                for step in [Config, Picture(0), terminal, Dropped] {
                    assert_eq!(seen.recv_timeout(LIMIT), Ok(step));
                }
                assert_eq!(observed.try_recv().is_ok(), terminal == Reset);
                let stop = stop.take().unwrap();
                if notice {
                    owner.set(Some(NEXT));
                    stop.send(Some(LaneEnd::Notice)).unwrap();
                } else {
                    stop.send(Some(LaneEnd::Cancelled)).unwrap();
                }
            };
            let mut chain = Chain::new(owner.source(FIRST)).unwrap();
            let end = play(
                &mut chain,
                reader,
                gate,
                false,
                |_| {
                    Ok(Device {
                        complete: &complete,
                        shutdown: &shutdown,
                        fail_shutdown: terminal == Deadline,
                    })
                },
                move || reset.send(()).unwrap(),
            )
            .await;
            assert_eq!(shutdown.get(), 1);
            assert!(!chain.report.clean_eof, "unacknowledged last image");
            assert_eq!(end.eof_observed_at.is_some(), terminal == Eof);
            assert_eq!(end.teardown_failed, terminal == Deadline);
            match terminal {
                Reset => assert_eq!(end.end, LaneEnd::Reset),
                Eof => assert_eq!(end.end, LaneEnd::Eof),
                Closed => {
                    assert_eq!(end.end, LaneEnd::Failed);
                    assert!(
                        end.result
                            .unwrap_err()
                            .contains(&StreamFailure::Closed.to_string())
                    );
                }
                Deadline => {
                    assert_eq!(end.end, LaneEnd::Failed);
                    let error = end.result.unwrap_err();
                    assert!(error.contains("read deadline") && error.contains("drain failed"));
                    assert!(chain.advance(owner.source(NEXT)).is_err());
                }
                _ => unreachable!(),
            }
        }
    }
}
