use super::super::{EncoderRecoveryStage, LiveRecovery, RecoveryStage, RecoveryTrigger};
use super::*;
use std::cell::Cell;
use union_host_windows::stream::{Event, Flow, Stamp};

struct Camera<'a> {
    flow: Flow,
    live: &'a Admission,
    clock: Cell<Instant>,
    deadline: Instant,
    polls: usize,
    samples: usize,
    drops: Cell<usize>,
}

struct Sample<'a>(&'a Cell<usize>);
impl Drop for Sample<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get() + 1);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Cut {
    NoEvent,
    NeedInput,
    Sample,
    Fault,
    Revoked,
    HardStop,
    Fresh,
}

impl<'a> Camera<'a> {
    fn new(live: &'a Admission) -> Self {
        assert!(live.activate());
        let now = Instant::now();
        Self {
            flow: Flow::default(),
            live,
            clock: Cell::new(now),
            deadline: now + Duration::from_secs(2),
            polls: 0,
            samples: 0,
            drops: Cell::new(0),
        }
    }

    fn attempt(&mut self, cut: Cut) -> Result<Preparation<Sample<'_>>, String> {
        let clock = &self.clock;
        let end = clock.get() + Duration::from_millis(1);
        let window = InputWindow {
            live: self.live,
            frame_end: end,
            recovery_end: Some(self.deadline),
            now: || clock.get(),
        };
        window.prepare(
            &mut self.flow,
            |flow| {
                self.polls += 1;
                assert!(self.live.admit().is_none(), "native poll without a permit");
                if cut == Cut::NoEvent {
                    return Ok(Credit::Waiting);
                }
                if !flow.has_credit() {
                    flow.event(Event::NeedInput).unwrap();
                    if cut == Cut::NeedInput {
                        clock.set(end);
                    }
                    Ok(Credit::Event)
                } else {
                    Ok(Credit::Ready)
                }
            },
            |_| {
                assert!(
                    self.live.admit().is_none(),
                    "sample created outside admission"
                );
                self.samples += 1;
                match cut {
                    Cut::Sample => clock.set(end),
                    Cut::Fault => {
                        clock.set(end);
                        return Err("sample failure".to_owned());
                    }
                    Cut::Revoked => self.live.revoke(),
                    Cut::HardStop => clock.set(self.deadline),
                    _ => (),
                }
                Ok(Sample(&self.drops))
            },
            |time| {
                assert!(self.live.admit().is_some());
                clock.set(clock.get() + time);
            },
        )
    }
}

#[test]
fn expired_credit_wait_event_or_sample_yields_to_a_new_sequence_zero() {
    for cut in [Cut::NoEvent, Cut::NeedInput, Cut::Sample] {
        let live = Admission::new();
        let mut camera = Camera::new(&live);
        let mut recovery = LiveRecovery {
            old_frames_published: 60,
            successor_frames_published: 0,
            bootstrap: None,
            discarded_bootstrap: None,
            trigger: RecoveryTrigger::Encoder {
                stage: EncoderRecoveryStage::FrameAgeAfterSubmitBeforeHaveOutput,
            },
            stage: RecoveryStage::GenerationPublished,
            pre_input_expiry: None,
        };
        assert!(
            camera
                .attempt(cut)
                .unwrap()
                .into_input(&mut recovery.pre_input_expiry)
                .is_none()
        );
        assert_eq!(camera.flow.has_credit(), cut != Cut::NoEvent);
        assert_eq!(camera.polls, if cut == Cut::Sample { 2 } else { 1 });
        assert_eq!(camera.samples, usize::from(cut == Cut::Sample));
        assert_eq!(camera.drops.get(), camera.samples);
        let before = camera.polls;
        let input = camera
            .attempt(Cut::Fresh)
            .unwrap()
            .into_input(&mut recovery.pre_input_expiry)
            .expect("lost bootstrap");
        drop(input);
        let counts = recovery.pre_input_expiry.unwrap();
        assert_eq!(counts.waiting_for_credit, u64::from(cut != Cut::Sample));
        assert_eq!(counts.preparing_sample, u64::from(cut == Cut::Sample));
        assert_eq!(recovery.stage, RecoveryStage::GenerationPublished);
        assert_eq!(
            camera.polls - before,
            if cut == Cut::NoEvent { 2 } else { 1 }
        );
        let stamp = Stamp {
            capture_us: 300_000,
            duration_us: 33_333,
        };
        assert_eq!(camera.flow.submit(stamp), Ok(0));
        assert!(!camera.flow.has_credit());
        camera.flow.event(Event::HaveOutput).unwrap();
        camera.flow.check_output(stamp.native().unwrap()).unwrap();
    }
}

#[test]
fn bootstrap_drops_slow_preparation_without_spending_credit_or_sequence_zero() {
    use crate::{cli::Access, report::live_timing::CapturePace};
    let live = Admission::new();
    assert!(live.activate());
    let source = Instant::now();
    let now = Cell::new(source);
    let stop = source + Duration::from_secs(5);
    let pace = CapturePace::new(source);
    let plan = pace.plan(Access::Control, true, true, stop);
    let end = source + Duration::from_millis(250);
    let cutoff = plan.prepare_until(end);
    assert!(!plan.skip_queued(end, || cutoff - Duration::from_nanos(1)));
    assert!(plan.skip_queued(end, || cutoff));
    let mut flow = Flow::default();
    flow.event(Event::NeedInput).unwrap();
    let mut expiry = None;
    for slow in [true, false] {
        let window = InputWindow {
            live: &live,
            frame_end: plan.prepare_until(now.get() + Duration::from_millis(250)),
            recovery_end: Some(stop),
            now: || now.get(),
        };
        let prepared = window
            .prepare(
                &mut flow,
                |f| {
                    assert!(f.has_credit());
                    Ok(Credit::Ready)
                },
                |_| {
                    if slow {
                        now.set(source + Duration::from_millis(126));
                    }
                    Ok(Stamp {
                        capture_us: if slow { 10 } else { 126_010 },
                        duration_us: 16_667,
                    })
                },
                |_| panic!("unexpected credit wait"),
            )
            .unwrap();
        if let Some(stamp) = prepared.into_input(&mut expiry) {
            assert_eq!(stamp.capture_us, 126_010);
            assert_eq!(flow.submit(stamp), Ok(0));
        }
    }
    assert_eq!(expiry.unwrap().preparing_sample, 1);
    assert!(!flow.has_credit());
    assert!(!live.input_enabled(None));
    for (access, published, recovering) in [
        (Access::Control, true, false),
        (Access::Control, false, false),
        (Access::View, true, true),
    ] {
        assert_eq!(
            pace.plan(access, published, recovering, stop)
                .prepare_until(end),
            end
        );
    }
}

#[test]
fn staging_expiry_before_map_or_during_retry_keeps_lane_usable() {
    for busy in [false, true] {
        let live = Admission::new();
        assert!(live.activate());
        let start = Instant::now();
        let end = start + Duration::from_micros(200);
        let clock = Cell::new(if busy { start } else { end });
        let window = InputWindow {
            live: &live,
            frame_end: end,
            recovery_end: None,
            now: || clock.get(),
        };
        let mut calls = 0;
        let result = window.map::<u8>(
            || {
                assert!(live.admit().is_none());
                calls += 1;
                Ok(None)
            },
            |time| {
                assert!(live.admit().is_some());
                assert!(time <= end - start);
                clock.set(end);
            },
        );
        assert_eq!(result, Ok(None));
        assert_eq!(calls, usize::from(busy));
        let next = InputWindow {
            frame_end: end + Duration::from_secs(1),
            ..window
        };
        assert_eq!(
            next.map(|| Ok(Some(42)), |_| panic!("unexpected wait")),
            Ok(Some(42))
        );
    }
}

#[test]
fn desktop_disconnect_during_map_preserves_a_native_failure() {
    for failed in [true, false] {
        let live = Admission::desktop();
        assert!(live.activate());
        let now = Instant::now();
        let window = InputWindow {
            live: &live,
            frame_end: now + Duration::from_millis(10),
            recovery_end: None,
            now: || now,
        };
        let error = window
            .map::<u8>(
                || {
                    live.revoke();
                    if failed {
                        Err("mapping fault".into())
                    } else {
                        Ok(None)
                    }
                },
                |_| panic!("retired map cannot retry"),
            )
            .unwrap_err();
        if failed {
            assert_eq!(error, "mapping fault");
            assert_eq!(live.desktop_cancellation(), None);
        } else {
            assert_eq!(
                live.desktop_cancellation(),
                Some(super::super::DesktopCancellation::AuthorityRevoked)
            );
        }
    }
}

#[test]
fn staging_fault_revocation_and_recovery_cutoff_are_not_source_drops() {
    for reason in ["mapping fault", "authority", "deadline"] {
        let live = Admission::new();
        assert!(live.activate());
        let start = Instant::now();
        let end = start + Duration::from_micros(200);
        let clock = Cell::new(start);
        let window = InputWindow {
            live: &live,
            frame_end: end,
            recovery_end: Some(end),
            now: || clock.get(),
        };
        let result = window.map::<u8>(
            || {
                clock.set(end);
                if reason == "mapping fault" {
                    return Err("mapping fault".into());
                }
                if reason == "authority" {
                    live.revoke();
                }
                Ok(None)
            },
            |_| {},
        );
        assert!(result.unwrap_err().contains(reason));
    }
}

#[test]
fn stale_established_input_does_not_advance_the_reference_sequence() {
    let live = Admission::new();
    assert!(live.activate());
    let start = Instant::now();
    let end = start + Duration::from_millis(10);
    let clock = Cell::new(start);
    let mut flow = Flow::default();
    let stamp = Stamp {
        capture_us: 100,
        duration_us: 33_333,
    };
    flow.event(Event::NeedInput).unwrap();
    assert_eq!(flow.submit(stamp), Ok(0));
    flow.event(Event::HaveOutput).unwrap();
    flow.check_output(stamp.native().unwrap()).unwrap();
    flow.complete_output();

    let window = InputWindow {
        live: &live,
        frame_end: end,
        recovery_end: None,
        now: || clock.get(),
    };
    let mut expiry = None;
    let prepared = window
        .prepare(
            &mut flow,
            |flow| {
                if flow.has_credit() {
                    return Ok(Credit::Ready);
                }
                flow.event(Event::NeedInput).unwrap();
                Ok(Credit::Event)
            },
            |_| {
                clock.set(end);
                Ok(())
            },
            |_| panic!("credit already available"),
        )
        .unwrap();
    assert!(prepared.into_input(&mut expiry).is_none());
    assert_eq!(expiry.unwrap().preparing_sample, 1);
    assert_eq!(
        flow.submit(Stamp {
            capture_us: 300_000,
            ..stamp
        }),
        Ok(1)
    );
}

#[test]
fn recovery_stop_wins_over_age_even_while_waiting_for_credit() {
    let live = Admission::new();
    assert!(live.activate());
    let start = Instant::now();
    let clock = Cell::new(start);
    let stop = start + Duration::from_micros(50);
    let window = InputWindow {
        live: &live,
        frame_end: stop,
        recovery_end: Some(stop),
        now: || clock.get(),
    };
    let mut polls = 0;
    let result = window.prepare(
        &mut polls,
        |polls| {
            *polls += 1;
            Ok(Credit::Waiting)
        },
        |_| -> Result<(), String> { panic!("sample without credit") },
        |time| {
            assert_eq!(time, stop - start);
            clock.set(stop);
        },
    );
    assert_eq!(polls, 1);
    assert!(matches!(result, Err(e) if e.contains("deadline")));
}

#[test]
fn failed_preparation_lost_authority_and_hard_cutoff_never_become_drops() {
    for (cut, reason) in [
        (Cut::Fault, "sample failure"),
        (Cut::Revoked, "authority"),
        (Cut::HardStop, "deadline"),
    ] {
        let live = Admission::new();
        let mut camera = Camera::new(&live);
        let Err(error) = camera.attempt(cut) else {
            panic!("terminal failure suppressed")
        };
        assert!(error.contains(reason), "{error}");
        assert_eq!(camera.drops.get(), usize::from(cut != Cut::Fault));
    }
}
