//! The two WGC pool slots are the entire lookahead budget. Keep the first
//! lease alive until the second has proved usable, never a cached texture.
use super::{LiveCandidate, Report, live_boundary::SourceTimeRejection};
use std::fmt::Display;

struct Lease<F> {
    frame: F,
    disposition: Disposition,
}

enum Disposition {
    Unclassified,
    Rejected(SourceTimeRejection),
    Superseded,
}

impl<F> Lease<F> {
    fn received(frame: F, report: &mut Report) -> Self {
        report.capture_frames_received += 1;
        Self {
            frame,
            disposition: Disposition::Unclassified,
        }
    }

    fn release<E: Display>(
        self,
        report: &mut Report,
        close: impl FnOnce(F) -> Result<(), E>,
    ) -> Result<(), E> {
        if let Err(error) = close(self.frame) {
            report
                .cleanup_errors
                .push(format!("CaptureFrame.Close: {error}"));
            return Err(error);
        }
        report.capture_frames_released += 1;
        match self.disposition {
            Disposition::Unclassified => (),
            Disposition::Rejected(reason) => report
                .live_view
                .as_mut()
                .expect("live mode report")
                .capture_source_time_rejected
                .record(reason),
            Disposition::Superseded => {
                report
                    .live_view
                    .as_mut()
                    .expect("live mode report")
                    .superseded_queued_frames += 1
            }
        }
        Ok(())
    }
}

pub(crate) trait CapturePool: Sized {
    type Frame;
    type Error: Display;

    fn dequeue(&mut self) -> Result<Option<Self::Frame>, Self::Error>;
    fn close(frame: Self::Frame) -> Result<(), Self::Error>;

    /// A permit covers only its own dequeue. The handler owns all source-time
    /// checks and copy admission, including on fallback after a rejected lead.
    fn with_candidate<P, Stamp: Ord + Copy, T>(
        &mut self,
        report: &mut Report,
        latest: bool,
        admit: impl Fn() -> Result<Option<P>, Self::Error>,
        inspect: impl Fn(&Self, &Self::Frame) -> Result<Stamp, Self::Error>,
        mut handle: impl FnMut(
            &mut Self,
            &Self::Frame,
            Stamp,
            &mut Report,
        ) -> Result<Option<LiveCandidate<T>>, Self::Error>,
    ) -> Result<Option<LiveCandidate<T>>, Self::Error> {
        use LiveCandidate::*;
        let first = {
            let Some(_permit) = admit()? else {
                return Ok(Some(PastCaptureWindow));
            };
            self.dequeue()?
        };
        let Some(first) = first else { return Ok(None) };
        let mut first = Lease::received(first, report);
        let mut second = None;
        let result = (|| {
            let first_stamp = inspect(self, &first.frame)?;
            if !latest {
                return handle(self, &first.frame, first_stamp, report);
            }
            let next = {
                let Some(_permit) = admit()? else {
                    return Ok(Some(PastCaptureWindow));
                };
                self.dequeue()?
            };
            let mut preferred = (&mut first, first_stamp);
            let mut alternate = None;
            if let Some(frame) = next {
                let lease = second.insert(Lease::received(frame, report));
                let stamp = inspect(self, &lease.frame)?;
                let mut other = (lease, stamp);
                if stamp > first_stamp {
                    std::mem::swap(&mut preferred, &mut other);
                }
                alternate = Some(other);
            } else {
                report
                    .live_view
                    .as_mut()
                    .expect("live mode report")
                    .capture_empty_polls += 1;
            }
            let (newest, stamp) = preferred;
            let candidate = handle(self, &newest.frame, stamp, report)?;
            let Some(SourceTimeRejected(reason)) = candidate else {
                if matches!(candidate, Some(Copied(_) | RecoveredShortLead(_)))
                    && let Some((other, _)) = alternate
                {
                    other.disposition = Disposition::Superseded;
                }
                return Ok(candidate);
            };
            newest.disposition = Disposition::Rejected(reason);
            let Some((other, older)) = alternate else {
                return Ok(Some(QueueExhausted));
            };
            if stamp == older {
                // A second lease cannot buy another QPC wait for the same pixels.
                other.disposition = Disposition::Superseded;
                return Ok(Some(QueueExhausted));
            }
            match handle(self, &other.frame, older, report)? {
                Some(SourceTimeRejected(reason)) => {
                    other.disposition = Disposition::Rejected(reason);
                    Ok(Some(QueueExhausted))
                }
                candidate => Ok(candidate),
            }
        })();
        // Neither a native error nor a failed Close may skip the other Close.
        // Preserve the primary error and withhold even a successful copy on failure.
        let a = first.release(report, Self::close);
        let b = second.map_or(Ok(()), |lease| lease.release(report, Self::close));
        result.and_then(|candidate| a.and(b).map(|()| candidate))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cli::Mode,
        report::{LivePoll, live_boundary::SourceEpoch, tests::report},
    };
    use std::{cell::Cell, time::Duration};

    type Fault = &'static str;
    const EARLIER: i64 = 3_000_000;
    const LATER: i64 = 3_200_000;
    const FUTURE: i64 = 4_500_000;

    struct Frame {
        timestamp: Result<i64, Fault>,
        close: Result<(), Fault>,
        closed: Cell<u8>,
    }

    impl Frame {
        fn at(timestamp: i64) -> Self {
            Self {
                timestamp: Ok(timestamp),
                close: Ok(()),
                closed: Cell::new(0),
            }
        }
    }

    struct Pool<'a> {
        frames: std::array::IntoIter<Result<Option<&'a Frame>, Fault>, 2>,
    }

    impl<'a> CapturePool for Pool<'a> {
        type Frame = &'a Frame;
        type Error = Fault;

        fn dequeue(&mut self) -> Result<Option<Self::Frame>, Fault> {
            self.frames.next().expect("read beyond the two pool slots")
        }

        fn close(frame: Self::Frame) -> Result<(), Fault> {
            frame.closed.set(frame.closed.get() + 1);
            frame.close
        }
    }

    fn poll(
        r: &mut Report,
        frames: [Result<Option<&Frame>, Fault>; 2],
        latest: bool,
        admit: impl Fn() -> Result<Option<()>, Fault>,
        mut handle: impl FnMut(i64) -> Result<LiveCandidate<i64>, Fault>,
    ) -> Result<LivePoll<i64>, Fault> {
        let mut pool = Pool {
            frames: frames.into_iter(),
        };
        r.poll_live_frame(
            || true,
            |r| {
                pool.with_candidate(
                    r,
                    latest,
                    &admit,
                    |_, frame| frame.timestamp,
                    |_, _, time, _| handle(time).map(Some),
                )
            },
        )
    }

    fn eligible(time: i64) -> Result<LiveCandidate<i64>, Fault> {
        let epoch = SourceEpoch::new(0, 10_000_000).unwrap();
        Ok(epoch
            .map(time, 4_000_000, Duration::from_millis(400), None)
            .map_or_else(LiveCandidate::SourceTimeRejected, |_| {
                LiveCandidate::Copied(time)
            }))
    }

    #[test]
    fn recovery_uses_the_fresh_slot_instead_of_an_almost_expired_first_lease() {
        use crate::{cli::Access, report::live_timing::CapturePace};
        let now = std::time::Instant::now();
        let plan =
            CapturePace::new(now).plan(Access::Control, true, true, now + Duration::from_secs(5));
        let mut r = report(Mode::ServeControl);
        // Both timestamps are valid, but one already spent 228.619 ms
        // queued behind the preceding keyframe and encoder retirement.
        let old = Frame::at(4_000_000 - 2_286_190);
        let fresh = Frame::at(3_950_000);
        let result = poll(
            &mut r,
            [Ok(Some(&old)), Ok(Some(&fresh))],
            plan.established_control,
            || Ok(Some(())),
            eligible,
        );
        assert!(matches!(result, Ok(LivePoll::Copied(3_950_000))));
        assert_eq!((old.closed.get(), fresh.closed.get()), (1, 1));
        assert_eq!(r.live_view.unwrap().superseded_queued_frames, 1);
    }

    #[test]
    fn recovery_releases_old_candidates_before_copy_and_waits_for_fresh_pixels() {
        use crate::{cli::Access, report::live_timing::CapturePace};
        let epoch = std::time::Instant::now();
        let now = epoch + Duration::from_millis(400);
        let plan =
            CapturePace::new(epoch).plan(Access::Control, true, true, now + Duration::from_secs(5));
        let mut r = report(Mode::ServeControl);
        let mut copies = vec![];
        for (a, b) in [
            (1_713_810, Some(1_820_000)),
            (1_713_810, None),
            (3_950_000, None),
        ] {
            let first = Frame::at(a);
            let second = b.map(Frame::at);
            let result = poll(
                &mut r,
                [Ok(Some(&first)), Ok(second.as_ref())],
                plan.established_control,
                || Ok(Some(())),
                |stamp| {
                    let sample = SourceEpoch::new(0, 10_000_000)
                        .unwrap()
                        .map(stamp, 4_000_000, now - epoch, None)
                        .unwrap();
                    let end = sample.copy_deadline(epoch, || now).unwrap();
                    if plan.skip_queued(end, || now) {
                        return Ok(LiveCandidate::SourceTimeRejected(
                            SourceTimeRejection::InsufficientBootstrapTime,
                        ));
                    }
                    copies.push(stamp);
                    Ok(LiveCandidate::Copied(stamp))
                },
            )
            .unwrap();
            assert_eq!(first.closed.get(), 1);
            if let Some(other) = second {
                assert_eq!(other.closed.get(), 1);
            }
            if a == 3_950_000 {
                assert!(matches!(result, LivePoll::Copied(3_950_000)));
            } else {
                assert!(matches!(result, LivePoll::Pending));
            }
        }
        assert_eq!(copies, [3_950_000]);
        assert_eq!(
            r.live_view
                .unwrap()
                .capture_source_time_rejected
                .insufficient_bootstrap_time,
            3
        );
    }

    #[test]
    fn newest_only_in_either_order_and_single_slot_when_disabled() {
        for (a, b, latest, expected) in [
            (EARLIER, LATER, true, LATER),
            (LATER, EARLIER, true, LATER),
            (LATER, LATER, true, LATER),
            (EARLIER, LATER, false, EARLIER),
        ] {
            let mut r = report(Mode::ServeControl);
            let (first, second) = (Frame::at(a), Frame::at(b));
            let mut attempted = Vec::new();
            let result = poll(
                &mut r,
                [Ok(Some(&first)), Ok(Some(&second))],
                latest,
                || Ok(Some(())),
                |time| {
                    attempted.push(time);
                    eligible(time)
                },
            );
            assert!(matches!(result, Ok(LivePoll::Copied(stamp)) if stamp == expected));
            assert_eq!(attempted, [expected]);
            assert_eq!(
                (first.closed.get(), second.closed.get()),
                (1, u8::from(latest))
            );
            assert_eq!(r.capture_frames_received, 1 + u64::from(latest));
            assert_eq!(r.capture_frames_released, r.capture_frames_received);
            assert_eq!(
                r.live_view.unwrap().superseded_queued_frames,
                u64::from(latest)
            );
        }
    }

    #[test]
    fn empty_or_future_second_slot_preserves_the_only_usable_update() {
        for empty in [false, true] {
            let mut r = report(Mode::ServeControl);
            let (first, second) = (Frame::at(EARLIER), Frame::at(FUTURE));
            let result = poll(
                &mut r,
                [Ok(Some(&first)), Ok((!empty).then_some(&second))],
                true,
                || Ok(Some(())),
                eligible,
            );
            assert!(matches!(result, Ok(LivePoll::Copied(EARLIER))));
            assert_eq!(
                (first.closed.get(), second.closed.get()),
                (1, u8::from(!empty))
            );
            let live = r.live_view.unwrap();
            assert_eq!(live.capture_empty_polls, u64::from(empty));
            assert_eq!(
                live.capture_source_time_rejected.future_vs_qpc,
                u64::from(!empty)
            );
            assert_eq!(live.superseded_queued_frames, 0);
        }
    }

    #[test]
    fn rejected_queue_neither_retries_a_duplicate_nor_reads_a_third_slot() {
        for (first_time, second_time, checks) in [
            (FUTURE, Some(FUTURE), 1),
            (100_000, Some(FUTURE), 2),
            (100_000, Some(200_000), 2),
            (100_000, None, 1),
        ] {
            let mut r = report(Mode::ServeControl);
            let first = Frame::at(first_time);
            let second = second_time.map(Frame::at);
            let mut attempts = 0;
            let result = poll(
                &mut r,
                [Ok(Some(&first)), Ok(second.as_ref())],
                true,
                || Ok(Some(())),
                |time| {
                    attempts += 1;
                    eligible(time)
                },
            );
            assert!(matches!(result, Ok(LivePoll::Pending)));
            assert_eq!(attempts, checks);
            assert_eq!(r.capture_frames_received, 1 + u64::from(second.is_some()));
            assert_eq!(r.capture_frames_released, r.capture_frames_received);
            let rejected = r.live_view.unwrap().capture_source_time_rejected;
            assert_eq!(rejected.expired_age + rejected.future_vs_qpc, attempts);
        }
    }

    #[test]
    fn stop_revocation_and_poll_failure_release_the_first_without_copy() {
        for refusal in [Ok(None), Err("revoked"), Ok(Some(()))] {
            let mut r = report(Mode::ServeControl);
            let first = Frame::at(EARLIER);
            let initial = Cell::new(true);
            let result = poll(
                &mut r,
                [Ok(Some(&first)), Err("dequeue")],
                true,
                || {
                    if initial.replace(false) {
                        Ok(Some(()))
                    } else {
                        refusal
                    }
                },
                |_| panic!("copy after stop, revocation or error"),
            );
            match refusal {
                Ok(None) => assert!(matches!(result, Ok(LivePoll::Stopped))),
                Err(_) => assert!(matches!(result, Err("revoked"))),
                Ok(Some(())) => assert!(matches!(result, Err("dequeue"))),
            }
            assert_eq!(first.closed.get(), 1);
            assert_eq!(
                (r.capture_frames_received, r.capture_frames_released),
                (1, 1)
            );
        }
    }

    #[test]
    fn metadata_and_copy_errors_close_every_acquired_lease_even_if_both_closes_fail() {
        for broken in [0, 1, 2] {
            let mut r = report(Mode::ServeControl);
            let mut pair = [Frame::at(EARLIER), Frame::at(LATER)];
            if let Some(frame) = pair.get_mut(broken) {
                frame.timestamp = Err("resize");
            }
            for frame in &mut pair {
                frame.close = Err("close");
            }
            let result = poll(
                &mut r,
                [Ok(Some(&pair[0])), Ok(Some(&pair[1]))],
                true,
                || Ok(Some(())),
                |_| Err("copy"),
            );
            if broken == 2 {
                assert!(matches!(result, Err("copy")));
            } else {
                assert!(matches!(result, Err("resize")));
            }
            assert_eq!(
                (pair[0].closed.get(), pair[1].closed.get()),
                (1, u8::from(broken != 0))
            );
            assert_eq!(r.capture_frames_released, 0);
            assert_eq!(r.cleanup_errors.len(), 1 + usize::from(broken != 0));
        }
    }

    #[test]
    fn either_close_failure_withholds_the_copy_and_unreleased_evidence() {
        for failed in [0, 1] {
            for second in [LATER, FUTURE] {
                let mut r = report(Mode::ServeControl);
                let mut pair = [Frame::at(EARLIER), Frame::at(second)];
                pair[failed].close = Err("close");
                let result = poll(
                    &mut r,
                    [Ok(Some(&pair[0])), Ok(Some(&pair[1]))],
                    true,
                    || Ok(Some(())),
                    eligible,
                );
                assert!(matches!(result, Err("close")));
                assert_eq!((pair[0].closed.get(), pair[1].closed.get()), (1, 1));
                assert_eq!(
                    (r.capture_frames_received, r.capture_frames_released),
                    (2, 1)
                );
                assert_eq!(r.cleanup_errors, ["CaptureFrame.Close: close"]);
                let live = r.live_view.unwrap();
                assert_eq!(
                    live.capture_source_time_rejected.future_vs_qpc,
                    u64::from(second == FUTURE && failed != 1)
                );
                assert_eq!(
                    live.superseded_queued_frames,
                    u64::from(second == LATER && failed != 0)
                );
            }
        }
    }
}
