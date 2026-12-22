//! One speculative WGC intake per pending hardware input. The slot is local to
//! the submission, not the encoder or capture session. It carries metadata for
//! the owned BGRA texture, never a WGC lease, MF sample or writer reservation.
use super::{LivePoll, Report, live_boundary::CaptureWindow};
use std::time::Instant;
use union_core::session::ViewRate;

pub(crate) enum Prefetch<T> {
    Inactive,
    Armed { due: Instant, before: Instant },
    Copied(T, Instant),
    Failed,
}

impl<T> Prefetch<T> {
    pub(crate) fn for_submission(
        rate: ViewRate,
        gpu_control: bool,
        sequence: u64,
        due: Instant,
        input_end: Instant,
    ) -> Self {
        // Never speculate across an initial or successor bootstrap. Leave a
        // cadence of headroom for the outstanding output and its publication;
        // that cutoff fences admission, not cleanup of an in-flight copy.
        if !gpu_control
            || rate != ViewRate::Hz60
            || sequence == 0
            || input_end.saturating_duration_since(due) <= rate.period()
        {
            return Self::Inactive;
        }
        Self::Armed {
            due,
            before: input_end - rate.period(),
        }
    }

    /// Called only after an admitted, nonblocking MFT poll found no event
    /// and released its permit. An attempt replaces one sleep, not a poll.
    pub(crate) fn on_idle<E>(
        &mut self,
        window: &CaptureWindow<'_>,
        report: &mut Report,
        now: impl Fn() -> Instant,
        capture: impl FnOnce(&CaptureWindow<'_>, &mut Report) -> Result<LivePoll<T>, E>,
    ) -> Result<bool, E> {
        let Self::Armed { due, before } = *self else {
            return Ok(false);
        };
        let at = now();
        if at < due {
            return Ok(false);
        }
        *self = Self::Inactive;
        let stop = before.min(window.stop);
        if at >= stop.min(window.stall) || !window.live.is_live() {
            return Ok(false);
        }
        // Carry the cutoff through both dequeues, QPC lead rechecks and
        // admission at GPU submission. An empty/rejected pool does not start
        // a burst of speculative polls or an idle-session refresh.
        let bounded = CaptureWindow { stop, ..*window };
        let poll = capture(&bounded, report).inspect_err(|_| *self = Self::Failed)?;
        if let LivePoll::Copied(frame) = poll {
            *self = Self::Copied(frame, now());
            // Count completed copies with verified lease close, even if the
            // preceding reference subsequently fails and this slot is lost.
            report
                .live_view
                .as_mut()
                .expect("live mode report")
                .pipeline_prefetches += 1;
        }
        Ok(true)
    }

    pub(crate) fn after_publish(self) -> Option<(T, Instant)> {
        match self {
            Self::Copied(frame, at) => Some((frame, at)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cli::Mode,
        report::{
            live_boundary::{
                Admission, EncodeFailure, EncoderAdmission, wait_for_submitted_output,
            },
            tests::report,
        },
    };
    use std::{cell::Cell, time::Duration};
    use union_host_windows::stream::Event;
    use union_net::VideoFailure;

    const FAST: ViewRate = ViewRate::Hz60;

    fn window(live: &Admission, start: Instant) -> CaptureWindow<'_> {
        let stop = start + Duration::from_secs(1);
        CaptureWindow {
            live,
            before_epoch: start,
            stop,
            stall: stop,
        }
    }

    #[test]
    fn no_speculation_for_bootstrap_serial_modes_or_closed_windows() {
        let start = Instant::now();
        let due = start + FAST.period();
        let end = start + Duration::from_millis(250);
        let mut r = report(Mode::ServeControl);
        for (rate, gpu, sequence, at, stop, stall, revoked) in [
            (FAST, true, 0, due, end, end, false),
            (ViewRate::Hz30, true, 1, due, end, end, false),
            (FAST, false, 1, due, end, end, false),
            (FAST, true, 1, due, due, end, false),
            (FAST, true, 1, due, end, due, false),
            (FAST, true, 1, due, end, end, true),
            (FAST, true, 1, end - FAST.period(), end, end, false),
        ] {
            let live = Admission::new();
            assert!(live.activate());
            if revoked {
                live.revoke();
            }
            let w = CaptureWindow {
                stop,
                stall,
                ..window(&live, start)
            };
            let mut slot = Prefetch::<()>::for_submission(rate, gpu, sequence, due, end);
            assert!(
                !slot
                    .on_idle::<()>(
                        &w,
                        &mut r,
                        || at,
                        |_, _| panic!("late or unauthorized WGC poll")
                    )
                    .unwrap()
            );
            assert!(slot.after_publish().is_none());
        }
    }

    #[test]
    fn only_one_due_copy_in_an_event_gap_and_no_retimestamp_at_publish() {
        let live = Admission::new();
        assert!(live.activate());
        let start = Instant::now();
        let w = window(&live, start);
        let due = start + FAST.period();
        let end = start + Duration::from_millis(250);
        let copied = due + Duration::from_millis(2);
        let mut r = report(Mode::ServeControl);
        let mut slot = Prefetch::for_submission(FAST, true, 1, due, end);
        let now = Cell::new(start);
        let mut events = [
            (start, Some(Event::NeedInput)),
            (due - Duration::from_nanos(1), None),
            (due, None),
            (copied, None),
            (copied + FAST.period(), Some(Event::HaveOutput)),
        ]
        .into_iter();
        let mut waits = Vec::new();
        wait_for_submitted_output(
            || live.admit().ok_or(EncoderAdmission::Native("revoked")),
            || {
                let (at, event) = events.next().expect("polled after output");
                now.set(at);
                Ok(event)
            },
            || {
                let worked = slot.on_idle(
                    &w,
                    &mut r,
                    || now.get(),
                    |bounded, _| {
                        let _permit = bounded.live.admit().expect("MFT held the capture permit");
                        assert_eq!(now.get(), due);
                        assert_eq!(bounded.stop, end - FAST.period());
                        now.set(copied);
                        Ok::<_, &'static str>(LivePoll::Copied(due))
                    },
                )?;
                waits.push(worked);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(waits, [false, true, false]);
        assert_eq!(slot.after_publish(), Some((due, copied)));
        let view = r.live_view.unwrap();
        assert_eq!((view.pipeline_prefetches, view.frames_published), (1, 0));
    }

    #[test]
    fn empty_rejected_or_failed_intake_never_replays_the_owned_texture() {
        let live = Admission::new();
        assert!(live.activate());
        let start = Instant::now();
        let w = window(&live, start);
        let mut r = report(Mode::ServeControl);
        for result in [
            Ok(LivePoll::Pending),
            Ok(LivePoll::Stopped),
            Err("frame close"),
        ] {
            let mut slot = Prefetch::<()>::for_submission(FAST, true, 1, start, w.stop);
            let failed = result.is_err();
            let work = slot.on_idle(&w, &mut r, || start, |_, _| result);
            if failed {
                assert_eq!(work, Err("frame close"));
                assert!(matches!(slot, Prefetch::Failed));
            } else {
                assert_eq!(work, Ok(true));
                assert!(
                    !slot
                        .on_idle::<()>(&w, &mut r, || start, |_, _| panic!("retried intake"))
                        .unwrap()
                );
                assert!(slot.after_publish().is_none());
            }
        }
        assert_eq!(r.live_view.unwrap().pipeline_prefetches, 0);
    }

    #[test]
    fn submitted_age_after_copy_keeps_recovery_classification_and_no_publication() {
        let live = Admission::new();
        assert!(live.activate());
        let start = Instant::now();
        let w = window(&live, start);
        let mut r = report(Mode::ServeControl);
        let mut slot = Prefetch::for_submission(FAST, true, 1, start, w.stop);
        let copied = Cell::new(false);
        let failure = wait_for_submitted_output(
            || {
                if copied.get() {
                    return Err(EncoderAdmission::Writer(VideoFailure::FrameAge.into()));
                }
                live.admit().ok_or(EncoderAdmission::Native("revoked"))
            },
            || {
                assert!(!copied.get(), "repolled expired input");
                Ok(None)
            },
            || {
                slot.on_idle(
                    &w,
                    &mut r,
                    || start,
                    |_, _| {
                        copied.set(true);
                        Ok::<_, &'static str>(LivePoll::Copied(start))
                    },
                )?;
                Ok(())
            },
        )
        .unwrap_err();
        assert!(matches!(failure, EncodeFailure::SubmittedAge));
        let view = r.live_view.unwrap();
        assert_eq!((view.pipeline_prefetches, view.frames_published), (1, 0));
        assert!(!live.input_enabled(None));
    }
}
