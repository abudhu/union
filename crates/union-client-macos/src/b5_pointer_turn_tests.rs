use super::*;
use std::task::Waker;
use union_core::{
    PROTOCOL_VERSION,
    lease::LeaseError,
    session::{ClientOpening, ClientSession, ClientUpdate, SessionError},
    wire::{CAP_INPUT, Control, Header, Kind, WireError, encode_control},
};

const EPOCH: u64 = 0; // Zero is valid when the native flags confirm ownership.
const SESSION: [u8; 16] = [2; 16];
// The existing aspect-fit map floors 25% of the 199-pixel span.
const EVENT: InputEvent = InputEvent::Pointer { x: -151, y: -26 };

fn header(generation: u64, sequence: u64, control: Control) -> Header {
    let len = encode_control(&control, &mut [0; 64]).unwrap().len() as u32;
    Header::new(Kind::Control, generation, sequence, len).unwrap()
}

fn opened() -> ClientSession {
    let instance = [1; 16];
    let welcome = Control::Welcome {
        version: PROTOCOL_VERSION,
        instance,
        session: SESSION,
        capabilities: CAP_INPUT,
    };
    ClientOpening::new([3; 16], instance, CAP_INPUT)
        .unwrap()
        .accept(&header(1, 0, welcome), welcome)
        .unwrap()
}

fn ack(client: &mut ClientSession, generation: u64, sequence: u64, id: u64) {
    client.enter_focus().unwrap();
    let grant = Control::AcquireAck {
        session: SESSION,
        request_id: id,
        lease_id: id,
    };
    assert_eq!(
        client.receive(&header(generation, sequence, grant), grant),
        Ok(ClientUpdate::Acquired)
    );
}

fn active() -> ClientSession {
    let mut client = opened();
    ack(&mut client, 1, 1, 1);
    client
}

fn tick(scope: &ClientInputScope, flags: u32, epoch: u64, point: bool) -> B5FocusTick<'_> {
    B5FocusTick::from_native(
        0,
        B5FocusObservation { flags, epoch },
        RawFocusMotion {
            x: 25.0,
            y: 25.0,
            width: 100.0,
            height: 100.0,
            flipped: 1,
            present: u32::from(point),
            ..RawFocusMotion::default()
        },
        EPOCH,
        scope,
        &B5PointerGeometry {
            viewport: Rect {
                x: 0.0,
                y: 0.0,
                w: 100.0,
                h: 100.0,
            },
            pixels: (200, 200),
            origin: (-200, -75),
        },
    )
    .unwrap()
}

fn once(
    write: impl Future<Output = Result<(), SessionFailure>>,
) -> Poll<Result<(), SessionFailure>> {
    poll_b5_pointer_write(&mut Context::from_waker(Waker::noop()), write)
}

#[test]
fn without_acknowledged_scope_there_is_no_observation_or_send() {
    let mut client = opened();
    client.enter_focus().unwrap(); // Pending is not ACKed.
    assert!(matches!(
        b5_pointer_turn(
            client.input_scope(),
            EPOCH,
            &Cell::new(false),
            |_| panic!("must not pump without a scope"),
            |_| panic!("must not send without a scope"),
        ),
        B5PointerOutcome::NoAcknowledgedScope
    ));
}

#[test]
fn live_point_passes_the_original_scope_to_one_local_write() {
    let client = active();
    let original = Cell::new(std::ptr::null());
    let writes = RefCell::new(Vec::new());
    let outcome = b5_pointer_turn(
        client.input_scope(),
        EPOCH,
        &Cell::new(false),
        |scope| {
            original.set(std::ptr::from_ref(scope));
            Ok(tick(scope, 7, EPOCH, true))
        },
        |motion| {
            assert!(std::ptr::eq(original.get(), motion.scope));
            B5PointerOutcome::from_write(
                once(async {
                    writes
                        .borrow_mut()
                        .push(client.input_message(motion.scope, motion.event)?);
                    Ok(())
                }),
                || panic!("success needs no error readback"),
            )
        },
    );
    assert!(matches!(outcome, B5PointerOutcome::AcceptedLocally));
    assert_eq!(
        *writes.borrow(),
        [Control::Pointer {
            session: SESSION,
            lease_id: 1,
            x: -151,
            y: -26,
        }]
    );
}

#[test]
fn observed_lifecycle_precedes_sample_selection() {
    let client = active();
    let turn = |flags, epoch, point| {
        b5_pointer_turn(
            client.input_scope(),
            EPOCH,
            &Cell::new(false),
            |scope| Ok(tick(scope, flags, epoch, point)),
            |_| panic!("refused or empty tick must not attempt a send"),
        )
    };
    assert!(matches!(turn(7, EPOCH, false), B5PointerOutcome::NoSample));
    for point in [false, true] {
        for (flags, epoch) in [(7, EPOCH + 1), (23, EPOCH), (3, EPOCH), (135, EPOCH)] {
            assert!(
                matches!(
                    turn(flags, epoch, point),
                    B5PointerOutcome::FocusVeto(v) if v.flags == flags && v.epoch == epoch
                ),
                "flags={flags} epoch={epoch} point={point}"
            );
        }
        assert!(matches!(turn(13, EPOCH, point), B5PointerOutcome::Exited));
        assert!(matches!(
            turn(67, EPOCH, point),
            B5PointerOutcome::WindowClosed
        ));
    }
    assert!(matches!(
        b5_pointer_turn(
            client.input_scope(),
            EPOCH,
            &Cell::new(false),
            |_| Err("synthetic native failure".into()),
            |_| panic!("error must not start a send"),
        ),
        B5PointerOutcome::NativeFailure(e) if e == "synthetic native failure"
    ));
}

#[test]
fn no_rebinding_when_the_sender_sees_an_applied_scope_change() {
    // Supply a deliberately stale scope to the socket-free boundary. A real
    // turn exclusively borrows ClientConnection and does not poll control.
    for advance in [false, true] {
        let mut client = active();
        let scope = client.input_scope();
        if advance {
            let change = Control::GenerationChanged {
                session: SESSION,
                generation: 2,
            };
            assert_eq!(
                client.receive(&header(1, 2, change), change),
                Ok(ClientUpdate::GenerationChanged)
            );
        } else {
            assert!(client.leave_focus().is_some());
        }
        assert!(client.input_scope().is_none());
        let outcome = b5_pointer_turn(
            client.input_scope(),
            EPOCH,
            &Cell::new(false),
            |_| panic!("an applied invalidation vetoes before observation"),
            |_| panic!("no current scope"),
        );
        assert!(matches!(outcome, B5PointerOutcome::NoAcknowledgedScope));
        let (generation, sequence) = if advance { (2, 0) } else { (1, 2) };
        ack(&mut client, generation, sequence, 2);
        let outcome = b5_pointer_turn(
            scope,
            EPOCH,
            &Cell::new(false),
            |scope| Ok(tick(scope, 7, EPOCH, true)),
            |motion| {
                B5PointerOutcome::from_write(
                    once(async {
                        client
                            .input_message(motion.scope, motion.event)
                            .map(|_| ())
                            .map_err(Into::into)
                    }),
                    || true,
                )
            },
        );
        match outcome {
            B5PointerOutcome::WriteFailed(SessionFailure::Wire(WireError::WrongGeneration))
                if advance => {}
            B5PointerOutcome::WriteFailed(SessionFailure::Authority(e)) if !advance => {
                assert_eq!(e, SessionError::from(LeaseError::WrongId))
            }
            other => panic!("old scope was not explicitly rejected: {other:?}"),
        }
    }
}

#[test]
fn latch_observed_without_a_point_and_initial_guard_veto_leaves_cleanup_possible() {
    let client = active();
    for point in [false, true] {
        let veto = Cell::new(false);
        let outcome = b5_pointer_turn(
            client.input_scope(),
            EPOCH,
            &veto,
            |scope| {
                veto.set(true);
                Ok(tick(scope, 7, EPOCH, point))
            },
            |motion| {
                assert!(point, "no point, no send attempt");
                B5PointerOutcome::from_write(
                    once(async {
                        client.input_message(motion.scope, motion.event)?;
                        if veto.get() {
                            return Err(SessionFailure::LocalInputVeto);
                        }
                        panic!("must not reserve or write after initial guard veto")
                    }),
                    || true,
                )
            },
        );
        if point {
            assert!(matches!(outcome, B5PointerOutcome::GuardVetoLive));
        } else {
            assert!(matches!(outcome, B5PointerOutcome::LatchedVeto));
        }
    }
    assert!(matches!(
        B5PointerOutcome::from_write(Poll::Ready(Err(SessionFailure::LocalInputVeto)), || false),
        B5PointerOutcome::WriteFailed(SessionFailure::LocalInputVeto)
    ));
}

struct PendingWrite<'a> {
    polls: &'a Cell<u32>,
    prefixes: &'a Cell<u32>,
    drops: &'a Cell<u32>,
    armed: bool,
}

impl Future for PendingWrite<'_> {
    type Output = Result<(), SessionFailure>;

    fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        assert!(!self.armed, "must never poll again to complete the suffix");
        self.polls.set(self.polls.get() + 1);
        self.armed = true;
        self.prefixes.set(self.prefixes.get() + 1);
        cx.waker().wake_by_ref(); // Even a ready wake cannot cause a second poll.
        Poll::Pending
    }
}

impl Drop for PendingWrite<'_> {
    fn drop(&mut self) {
        assert!(self.armed);
        self.drops.set(self.drops.get() + 1);
    }
}

#[test]
fn pending_write_is_dropped_before_the_turn_returns() {
    let client = active();
    let (polls, prefixes, drops) = (Cell::new(0), Cell::new(0), Cell::new(0));
    let outcome = b5_pointer_turn(
        client.input_scope(),
        EPOCH,
        &Cell::new(false),
        |scope| Ok(tick(scope, 7, EPOCH, true)),
        |motion| {
            assert_eq!(motion.event, EVENT);
            let result = once(PendingWrite {
                polls: &polls,
                prefixes: &prefixes,
                drops: &drops,
                armed: false,
            });
            B5PointerOutcome::from_write(result, || panic!("must not try cleanup via the sender"))
        },
    );
    // This proves abandonment of an armed-shaped double, not Quinn retirement.
    assert_eq!((polls.get(), prefixes.get(), drops.get()), (1, 1, 1));
    assert!(matches!(outcome, B5PointerOutcome::PendingAbandoned));
}

mod left_shift {
    use super::*;
    use union_core::lease::{HeldInput, Key};

    const LEFT: Key = Key {
        scan: 0x2a,
        extended: false,
    };

    fn shift(flags: u32, epoch: u64, edge: u32) -> Result<B5ShiftTick, String> {
        B5ShiftTick::from_native(0, B5FocusObservation { flags, epoch }, edge)
    }

    #[test]
    fn viewer_confirmation_has_no_replacement_deadline_argument() {
        let _: fn(&mut B5TrialViewer, B5ViewerAcquire, &ClientConnection) -> Result<(), String> =
            B5TrialViewer::confirm_ack;
    }

    #[test]
    fn viewer_shift_turn_requires_post_dispatch_binding_even_without_an_edge() {
        let client = active();
        let scope = client.input_scope().unwrap();
        for (case, expected) in [
            "no-ack",
            "owned",
            "empty-foreign",
            "foreign",
            "closed",
            "wrong-edge",
            "observe",
        ]
        .into_iter()
        .enumerate()
        {
            let veto = Cell::new(false);
            let (pumps, bindings, polls) = (Cell::new(0), Cell::new(0), Cell::new(0));
            let mode = if case == 6 {
                B5ShiftTurn::ObserveOnly
            } else {
                B5ShiftTurn::Expect(B5ShiftEdge::Down)
            };
            let outcome = b5_viewer_shift_turn(
                (case != 0).then_some((&scope, EPOCH)),
                &veto,
                mode,
                |epoch| {
                    assert_eq!(
                        (epoch, pumps.replace(1), bindings.get(), polls.get()),
                        (EPOCH, 0, 0, 0)
                    );
                    shift(
                        if case == 4 { 64 } else { 7 },
                        EPOCH,
                        if case == 2 || case == 4 {
                            0
                        } else if case == 5 || case == 6 {
                            2
                        } else {
                            1
                        },
                    )
                },
                || {
                    assert_eq!((pumps.get(), bindings.replace(1), polls.get()), (1, 0, 0));
                    (case != 2 && case != 3).then_some(|input: B5ScopedInput<'_>| {
                        B5InputOutcome::from_write(
                            once(async {
                                assert!(!veto.get());
                                assert_eq!(polls.replace(1), 0);
                                assert_eq!(
                                    client.input_message(input.scope, input.event)?,
                                    Control::Key {
                                        session: SESSION,
                                        lease_id: 1,
                                        key: LEFT,
                                        pressed: true,
                                    }
                                );
                                Ok(())
                            }),
                            || unreachable!("no readback after accepted local write"),
                        )
                    })
                },
            );
            assert_eq!(pumps.get(), u32::from(case != 0), "{expected}");
            assert_eq!(bindings.get(), u32::from(case != 0), "{expected}");
            assert_eq!(polls.get(), u32::from(case == 1), "{expected}");
            assert!(
                match case {
                    0 => matches!(outcome, B5InputOutcome::NoAcknowledgedScope),
                    1 => matches!(
                        outcome,
                        B5InputOutcome::ShiftAcceptedLocally(B5ShiftEdge::Down)
                    ),
                    2 | 3 => veto.get() && matches!(outcome, B5InputOutcome::LatchedVeto),
                    4 => matches!(outcome, B5InputOutcome::WindowClosed),
                    5 => matches!(outcome, B5InputOutcome::UnexpectedShiftEdge { .. }),
                    6 => matches!(outcome, B5InputOutcome::ShiftObserved(B5ShiftEdge::Up)),
                    _ => unreachable!(),
                },
                "{expected}: {outcome:?}"
            );
        }
    }

    #[test]
    fn left_shift_edges_use_the_original_acknowledged_scope_and_fixed_physical_key() {
        let client = active();
        for (edge, pressed, expected) in [(1, true, B5ShiftEdge::Down), (2, false, B5ShiftEdge::Up)]
        {
            let calls = Cell::new(0);
            let outcome = b5_shift_turn(
                client.input_scope(),
                EPOCH,
                &Cell::new(false),
                B5ShiftTurn::Expect(expected),
                || {
                    assert_eq!(calls.replace(1), 0);
                    shift(7, EPOCH, edge)
                },
                |sample| {
                    assert_eq!(calls.replace(2), 1);
                    B5PointerOutcome::from_write(
                        once(async {
                            assert_eq!(
                                client.input_message(sample.scope, sample.event)?,
                                Control::Key {
                                    session: SESSION,
                                    lease_id: 1,
                                    key: LEFT,
                                    pressed,
                                }
                            );
                            Ok(())
                        }),
                        || panic!("a local success needs no error readback"),
                    )
                },
            );
            assert!(
                matches!(outcome, B5InputOutcome::ShiftAcceptedLocally(edge) if edge == expected),
                "edge {edge}: {outcome:?}"
            );
            assert_eq!(calls.get(), 2);
        }
        let mut client = active();
        let old_scope = client.input_scope();
        assert!(client.leave_focus().is_some());
        ack(&mut client, 1, 2, 2);
        let outcome = b5_shift_turn(
            old_scope,
            EPOCH,
            &Cell::new(false),
            B5ShiftTurn::Expect(B5ShiftEdge::Down),
            || shift(7, EPOCH, 1),
            |sample| {
                B5PointerOutcome::from_write(
                    once(async {
                        client
                            .input_message(sample.scope, sample.event)
                            .map(|_| ())
                            .map_err(Into::into)
                    }),
                    || true,
                )
            },
        );
        assert!(
            matches!(outcome, B5PointerOutcome::WriteFailed(SessionFailure::Authority(e))
            if e == SessionError::from(LeaseError::WrongId)),
            "no restamping: {outcome:?}"
        );
    }

    #[test]
    fn left_shift_has_no_pump_without_ack_or_after_latched_veto() {
        let mut client = opened();
        client.enter_focus().unwrap();
        let turn = |scope, veto| {
            b5_shift_turn(
                scope,
                EPOCH,
                &Cell::new(veto),
                B5ShiftTurn::Expect(B5ShiftEdge::Down),
                || panic!("must not sample"),
                |_| panic!("must not send"),
            )
        };
        assert!(matches!(
            turn(client.input_scope(), false),
            B5PointerOutcome::NoAcknowledgedScope
        ));
        assert!(matches!(
            turn(active().input_scope(), true),
            B5PointerOutcome::LatchedVeto
        ));
    }

    #[test]
    fn left_shift_always_interprets_lifecycle_and_rejects_malformed_ffi_output() {
        let client = active();
        let turn = |status, flags, epoch, edge| {
            b5_shift_turn(
                client.input_scope(),
                EPOCH,
                &Cell::new(false),
                B5ShiftTurn::ObserveOnly,
                || B5ShiftTick::from_native(status, B5FocusObservation { flags, epoch }, edge),
                |_| panic!("must not send after lifecycle veto or malformed FFI"),
            )
        };
        assert!(matches!(turn(0, 7, EPOCH, 0), B5PointerOutcome::NoSample));
        for edge in [0, 1, 2] {
            for (flags, epoch) in [(7, EPOCH + 1), (23, EPOCH), (39, EPOCH), (135, EPOCH)] {
                assert!(
                    matches!(turn(0, flags, epoch, edge), B5PointerOutcome::FocusVeto(v)
                    if v.flags == flags && v.epoch == epoch)
                );
            }
            assert!(matches!(turn(0, 13, EPOCH, edge), B5PointerOutcome::Exited));
            assert!(matches!(
                turn(0, 71, EPOCH, edge),
                B5PointerOutcome::WindowClosed
            ));
        }
        for status in [-2, -1, 1] {
            assert!(matches!(
                turn(status, 7, EPOCH, 1),
                B5PointerOutcome::NativeFailure(_)
            ));
        }
        assert!(matches!(
            turn(0, 7, EPOCH, 3),
            B5PointerOutcome::NativeFailure(_)
        ));
    }

    #[test]
    fn left_shift_checks_the_same_veto_before_write_and_drops_pending_without_replay() {
        let client = active();
        let veto = Cell::new(false);
        let pending = b5_shift_turn(
            client.input_scope(),
            EPOCH,
            &veto,
            B5ShiftTurn::Expect(B5ShiftEdge::Down),
            || shift(7, EPOCH, 1),
            |sample| {
                assert_eq!(sample.event, InputEvent::Down(HeldInput::Key(LEFT)));
                let eligible = || !veto.get();
                let (polls, prefixes, drops) = (Cell::new(0), Cell::new(0), Cell::new(0));
                let future = PendingWrite {
                    polls: &polls,
                    prefixes: &prefixes,
                    drops: &drops,
                    armed: false,
                };
                assert!(eligible());
                let result = once(future);
                assert_eq!((polls.get(), prefixes.get(), drops.get()), (1, 1, 1));
                B5PointerOutcome::from_write(result, || panic!("no follow-up on Pending"))
            },
        );
        assert!(matches!(pending, B5PointerOutcome::PendingAbandoned));
        for edge in [0, 2] {
            veto.set(false);
            let outcome = b5_shift_turn(
                client.input_scope(),
                EPOCH,
                &veto,
                B5ShiftTurn::Expect(B5ShiftEdge::Up),
                || {
                    veto.set(true);
                    shift(7, EPOCH, edge)
                },
                |_| panic!("must not attempt a write after the pump latched a veto"),
            );
            assert!(matches!(outcome, B5PointerOutcome::LatchedVeto));
        }
        let idle = b5_shift_turn(
            client.input_scope(),
            EPOCH,
            &Cell::new(false),
            B5ShiftTurn::Expect(B5ShiftEdge::Down),
            || shift(7, EPOCH, 0),
            |_| panic!("no replay from the abandoned turn"),
        );
        assert!(matches!(idle, B5PointerOutcome::NoSample));
    }

    #[test]
    fn left_shift_rejects_an_unexpected_edge_before_the_sender() {
        let client = active();
        for (raw, expected, observed) in [
            (2, B5ShiftEdge::Down, B5ShiftEdge::Up),
            (1, B5ShiftEdge::Up, B5ShiftEdge::Down),
        ] {
            let outcome = b5_shift_turn(
                client.input_scope(),
                EPOCH,
                &Cell::new(false),
                B5ShiftTurn::Expect(expected),
                || shift(7, EPOCH, raw),
                |_| panic!("unexpected Left Shift edge reached the sender"),
            );
            assert!(matches!(outcome, B5InputOutcome::UnexpectedShiftEdge {
                expected: want,
                observed: got,
            } if want == expected && got == observed));
        }
    }

    #[test]
    fn left_shift_observation_only_reports_edges_without_writing() {
        let client = active();
        for (raw, edge) in [(1, B5ShiftEdge::Down), (2, B5ShiftEdge::Up)] {
            let outcome = b5_shift_turn(
                client.input_scope(),
                EPOCH,
                &Cell::new(false),
                B5ShiftTurn::ObserveOnly,
                || shift(7, EPOCH, raw),
                |_| panic!("observation-only Left Shift turn reached the sender"),
            );
            assert!(matches!(outcome, B5InputOutcome::ShiftObserved(got) if got == edge));
        }
    }
}

mod pending_acquire {
    use super::*;
    use std::{
        pin::Pin,
        task::{Wake, Waker},
    };

    #[derive(Debug, Clone, Copy)]
    enum Work {
        Silent,
        Ack,
        AckAtStop,
        ErrorAtStop,
    }

    struct Script {
        owner: Rc<()>,
        now: Cell<Instant>,
        stop: Instant,
        click: Cell<Result<bool, &'static str>>,
        stop_on_observe: Cell<bool>,
        stop_on_arm: Cell<bool>,
        work: Cell<Work>,
        polls: Cell<u32>,
        work_waker: RefCell<Option<Waker>>,
        timer: RefCell<Option<(Instant, Waker)>>,
        begin_error: Cell<Option<&'static str>>,
        confirm_error: Cell<Option<&'static str>>,
        close_error: Cell<Option<&'static str>>,
        drain_error: Cell<Option<SessionFailure>>,
        button: Option<B5ButtonTrace>,
        retired: Cell<bool>,
        events: RefCell<Vec<&'static str>>,
    }

    impl Script {
        fn new() -> Self {
            let start = Instant::now();
            Self {
                owner: Rc::new(()),
                now: Cell::new(start),
                stop: start + Duration::from_millis(40),
                click: Cell::new(Ok(true)),
                stop_on_observe: Cell::new(false),
                stop_on_arm: Cell::new(false),
                work: Cell::new(Work::Silent),
                polls: Cell::new(0),
                work_waker: RefCell::new(None),
                timer: RefCell::new(None),
                begin_error: Cell::new(None),
                confirm_error: Cell::new(None),
                close_error: Cell::new(None),
                drain_error: Cell::new(None),
                button: None,
                retired: Cell::new(false),
                events: RefCell::default(),
            }
        }

        fn log(&self, effect: &'static str) {
            self.events.borrow_mut().push(effect);
        }

        fn fire_timer(&self) {
            let (at, waker) = self.timer.borrow_mut().take().expect("no periodic wake");
            assert_eq!(at, (self.now.get() + B5_ACQUIRE_TICK).min(self.stop));
            self.now.set(at);
            waker.wake();
        }

        async fn run(&self) -> Result<Client<'_>, String> {
            let mut viewer = Viewer {
                script: self,
                owner: Rc::clone(&self.owner),
                episode: Rc::new(()),
                button_raw: Cell::new(self.button),
                button_close: B5ButtonClose::default(),
            };
            let mut trace = self.button.map(|_| ShiftTapClientAcquire::default());
            drive_b5_acquire(
                &mut viewer,
                Client {
                    script: self,
                    owner: Rc::clone(&self.owner),
                },
                self.stop,
                || self.now.get(),
                |cx, at| *self.timer.borrow_mut() = Some((at, cx.waker().clone())),
                trace.as_mut(),
            )
            .await
        }
    }

    struct Client<'a> {
        script: &'a Script,
        owner: Rc<()>,
    }

    struct Viewer<'a> {
        script: &'a Script,
        owner: Rc<()>,
        episode: Rc<()>,
        button_raw: Cell<Option<B5ButtonTrace>>,
        button_close: B5ButtonClose,
    }

    impl Viewer<'_> {
        fn stop<T>(&mut self, why: &str) -> Result<T, String> {
            if self.script.button.is_some()
                && let Err(cleanup) = self.shutdown()
            {
                return Err(format!("{why}; {cleanup}"));
            }
            Err(why.into())
        }

        fn read_button_trace(
            script: &Script,
            raw: &Cell<Option<B5ButtonTrace>>,
        ) -> Option<B5ButtonTrace> {
            let trace = raw.get()?;
            script.log("snapshot");
            Some(trace)
        }
    }

    struct Ack {
        owner: Rc<()>,
        episode: Rc<()>,
    }

    struct Attempt<'client, 'a> {
        client: &'client mut Client<'a>,
        episode: Rc<()>,
        trace: Option<&'client mut ShiftTapClientAcquire>,
    }

    impl Future for Attempt<'_, '_> {
        type Output = Result<Ack, SessionFailure>;

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            let script = self.client.script;
            if matches!(script.work.get(), Work::Ack | Work::AckAtStop)
                && let Some(trace) = self.trace.as_deref_mut()
            {
                *trace = ShiftTapClientAcquire::AckActivated;
            }
            script.log("poll");
            script.polls.set(script.polls.get() + 1);
            match script.work.get() {
                Work::Silent => {
                    *script.work_waker.borrow_mut() = Some(cx.waker().clone());
                    Poll::Pending
                }
                Work::ErrorAtStop => {
                    script.now.set(script.stop);
                    script.click.set(Err("later viewer failure"));
                    Poll::Ready(Err(SessionFailure::Closed))
                }
                mode @ (Work::Ack | Work::AckAtStop) => {
                    if matches!(mode, Work::AckAtStop) {
                        script.now.set(script.stop);
                    }
                    Poll::Ready(Ok(Ack {
                        owner: Rc::clone(&self.client.owner),
                        episode: Rc::clone(&self.episode),
                    }))
                }
            }
        }
    }

    impl Drop for Attempt<'_, '_> {
        fn drop(&mut self) {
            self.client.script.log("drop");
        }
    }

    impl<'a> B5AcquireViewer for Viewer<'a> {
        type Client = Client<'a>;
        type Ack = Ack;

        fn observe_click(&mut self) -> Result<bool, String> {
            self.script.log("observe");
            if self.script.stop_on_observe.get() {
                self.script.now.set(self.script.stop);
            }
            match self.script.click.get() {
                Ok(ready) => Ok(ready),
                Err(error) => self.stop(error),
            }
        }

        fn arm<'client>(
            &mut self,
            client: &'client mut Self::Client,
            stop: Instant,
            trace: Option<&'client mut ShiftTapClientAcquire>,
        ) -> Result<
            impl Future<Output = Result<Self::Ack, SessionFailure>> + use<'client, 'a>,
            String,
        > {
            self.script.log("arm");
            assert_eq!(stop, self.script.stop);
            assert!(Rc::ptr_eq(&client.owner, &self.owner));
            if let Some(error) = self.script.begin_error.get() {
                return self.stop(error);
            }
            if self.script.stop_on_arm.get() {
                self.script.now.set(self.script.stop);
            }
            Ok(Attempt {
                client,
                episode: Rc::clone(&self.episode),
                trace,
            })
        }

        fn confirm(&mut self, ack: Ack, client: &Self::Client) -> Result<(), String> {
            self.script.log("confirm");
            assert!(Rc::ptr_eq(&ack.episode, &self.episode));
            assert!(Rc::ptr_eq(&ack.owner, &self.owner));
            assert!(Rc::ptr_eq(&ack.owner, &client.owner));
            match self.script.confirm_error.get() {
                Some(error) => self.stop(error),
                None => Ok(()),
            }
        }

        fn abort(client: Self::Client) -> impl Future<Output = Result<(), SessionFailure>> {
            assert!(Rc::ptr_eq(&client.owner, &client.script.owner));
            assert!(!client.script.retired.replace(true));
            client.script.log("abort");
            async move {
                client.script.log("drain");
                client.script.drain_error.take().map_or(Ok(()), Err)
            }
        }

        fn shutdown(&mut self) -> Result<(), String> {
            let script = self.script;
            let raw = &self.button_raw;
            if script.button.is_some() {
                return self.button_close.close(
                    || Self::read_button_trace(script, raw),
                    || {
                        if raw.take().is_none() {
                            return Ok(());
                        }
                        script.log("destroy");
                        script
                            .close_error
                            .get()
                            .map_or(Ok(()), |error| Err(error.into()))
                    },
                );
            }
            self.script.log("close");
            self.script
                .close_error
                .get()
                .map_or(Ok(()), |e| Err(e.into()))
        }

        fn tap_diagnostic_source(&self) -> Option<B5TapSource> {
            self.script.button.map(|_| B5TapSource::Button)
        }

        fn button_trace(&self) -> Option<B5ButtonTrace> {
            self.button_close
                .snapshot(|| Self::read_button_trace(self.script, &self.button_raw))
        }

        fn first_button_shutdown(&self) -> Option<&Result<(), String>> {
            self.button_close.first_shutdown()
        }
    }

    #[derive(Default)]
    struct Wakes(AtomicUsize);

    impl Wake for Wakes {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn failure<T>(poll: Poll<Result<T, String>>) -> String {
        match poll {
            Poll::Ready(Err(error)) => error,
            _ => panic!("expected a completed failure"),
        }
    }

    #[test]
    fn button_inline_close_preserves_trace_from_successful_destroy() {
        let cx = &mut Context::from_waker(Waker::noop());
        let mut script = Script::new();
        script.button = Some(B5ButtonTrace([1, 2, 12, 3, 31, 16, 2, 2]));
        let mut run = pin!(script.run());
        assert!(run.as_mut().poll(cx).is_pending());
        assert_eq!(script.polls.get(), 1);
        script.work.set(Work::Ack);
        script.click.set(Err("native owner veto"));
        script.fire_timer();

        let error = failure(run.as_mut().poll(cx));
        assert!(error.starts_with("native owner veto\n"), "{error}");
        assert!(
            error.contains("acquire_net=NotObserved viewer_ack_confirmed=false"),
            "{error}"
        );
        assert!(error.contains("source=button phase=revalidate_pending_acquire acquire_polls=1 gesture_checks=2 window_shutdown=ok endpoint_idle=ok"), "{error}");
        assert!(
            error.contains(
                "native_trace=recorded first_veto=button_release_sequence:12 first_event=3"
            ),
            "{error}"
        );
        assert_eq!(script.polls.get(), 1);
        assert!(script.retired.get());
        assert_eq!(
            *script.events.borrow(),
            [
                "observe", "arm", "poll", "observe", "snapshot", "destroy", "drop", "abort",
                "drain"
            ]
        );
    }

    #[test]
    fn button_inline_close_reports_failed_destroy_once() {
        let cx = &mut Context::from_waker(Waker::noop());
        let mut script = Script::new();
        script.button = Some(B5ButtonTrace([1, 2, 21, 0, 255, 0, 0, 0]));
        script.work.set(Work::Ack);
        script.confirm_error.set(Some("native ACK cue refused"));
        script.close_error.set(Some("native destroy failed: -42"));
        script.drain_error.set(Some(SessionFailure::Timeout));
        let mut run = pin!(script.run());

        let error = failure(run.as_mut().poll(cx));
        assert!(error.contains("source=button phase=confirm_ack acquire_polls=1 gesture_checks=1 window_shutdown=error endpoint_idle=error"), "{error}");
        assert!(
            error.starts_with("native ACK cue refused; native destroy failed: -42; client drain:"),
            "{error}"
        );
        assert_eq!(error.matches("native destroy failed: -42").count(), 1);
        assert_eq!(
            error
                .matches("acquire_net=AckActivated viewer_ack_confirmed=false")
                .count(),
            1,
            "{error}"
        );
        assert!(
            error.contains("native_trace=recorded first_veto=reentrant_pump:21"),
            "{error}"
        );
        assert!(script.retired.get());
        assert_eq!(
            *script.events.borrow(),
            [
                "observe", "arm", "poll", "drop", "confirm", "snapshot", "destroy", "abort",
                "drain"
            ]
        );
    }

    #[test]
    fn ready_ack_and_viewer_veto_never_repoll_the_pending_acquire() {
        let script = Script::new();
        let wakes = Arc::new(Wakes::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let cx = &mut Context::from_waker(&waker);
        let mut run = pin!(script.run());
        assert!(run.as_mut().poll(cx).is_pending());
        assert_eq!(script.polls.get(), 1);
        script.work.set(Work::Ack);
        script.click.set(Err("native owner veto"));
        script.work_waker.borrow_mut().take().unwrap().wake();
        script.fire_timer();
        assert_eq!(wakes.0.load(Ordering::Relaxed), 2);
        assert_eq!(failure(run.as_mut().poll(cx)), "native owner veto");
        assert_eq!(script.polls.get(), 1);
        assert_eq!(
            *script.events.borrow(),
            [
                "observe", "arm", "poll", "observe", "drop", "abort", "close", "drain"
            ]
        );
    }

    #[test]
    fn click_then_pending_ack_confirms_once_with_original_client_and_viewer() {
        let script = Script::new();
        let cx = &mut Context::from_waker(Waker::noop());
        script.click.set(Ok(false));
        let mut run = pin!(script.run());
        assert!(run.as_mut().poll(cx).is_pending());
        assert_eq!(script.polls.get(), 0);
        script.click.set(Ok(true));
        script.fire_timer();
        assert!(run.as_mut().poll(cx).is_pending());
        assert_eq!(script.polls.get(), 1);
        script.work.set(Work::Ack);
        script.work_waker.borrow_mut().take().unwrap().wake();
        let Poll::Ready(Ok(client)) = run.as_mut().poll(cx) else {
            panic!("same-owner ACK was not confirmed");
        };
        assert!(Rc::ptr_eq(&client.owner, &script.owner));
        assert_eq!(
            *script.events.borrow(),
            [
                "observe", "observe", "arm", "poll", "observe", "poll", "drop", "confirm"
            ]
        );
    }

    #[test]
    fn silent_pending_acquire_registers_a_periodic_wake_that_observes_loss() {
        let script = Script::new();
        let wakes = Arc::new(Wakes::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let cx = &mut Context::from_waker(&waker);
        let mut run = pin!(script.run());
        assert!(run.as_mut().poll(cx).is_pending());
        assert_eq!(wakes.0.load(Ordering::Relaxed), 0);
        script.click.set(Err("idle owner went away"));
        script.fire_timer(); // The transport remains silent.
        assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
        assert_eq!(failure(run.as_mut().poll(cx)), "idle owner went away");
        assert_eq!(
            *script.events.borrow(),
            [
                "observe", "arm", "poll", "observe", "drop", "abort", "close", "drain"
            ]
        );
    }

    #[test]
    fn owning_stop_at_entry_or_inside_click_never_arms_and_still_aborts() {
        for at_entry in [true, false] {
            let script = Script::new();
            if at_entry {
                script.now.set(script.stop);
            } else {
                script.stop_on_observe.set(true);
            }
            let mut run = pin!(script.run());
            assert_eq!(
                failure(run.as_mut().poll(&mut Context::from_waker(Waker::noop()))),
                if at_entry {
                    "trial viewer Acquire reached caller cutoff: waiting for local gesture"
                } else {
                    "trial viewer Acquire reached caller cutoff: gesture observed before Acquire"
                }
            );
            let mut expected = vec!["abort", "close", "drain"];
            if !at_entry {
                expected.insert(0, "observe");
            }
            assert_eq!(*script.events.borrow(), expected);
        }
    }

    #[test]
    fn cutoff_while_gesture_is_incomplete_never_arms() {
        let script = Script::new();
        script.click.set(Ok(false));
        let cx = &mut Context::from_waker(Waker::noop());
        let mut run = pin!(script.run());
        assert!(run.as_mut().poll(cx).is_pending());
        script.now.set(script.stop);
        assert_eq!(
            failure(run.as_mut().poll(cx)),
            "trial viewer Acquire reached caller cutoff: waiting for local gesture"
        );
        assert_eq!(
            *script.events.borrow(),
            ["observe", "abort", "close", "drain"]
        );
    }

    #[test]
    fn cutoff_after_arm_drops_without_polling() {
        let script = Script::new();
        script.stop_on_arm.set(true);
        let mut run = pin!(script.run());
        assert_eq!(
            failure(run.as_mut().poll(&mut Context::from_waker(Waker::noop()))),
            "trial viewer Acquire reached caller cutoff: Acquire armed but not polled"
        );
        assert_eq!(
            *script.events.borrow(),
            ["observe", "arm", "drop", "abort", "close", "drain"]
        );
    }

    #[test]
    fn owning_stop_at_repoll_or_inside_observation_beats_ready_work() {
        for before_observe in [true, false] {
            let script = Script::new();
            if before_observe {
                script.now.set(script.stop - Duration::from_millis(1));
            }
            let cx = &mut Context::from_waker(Waker::noop());
            let mut run = pin!(script.run());
            assert!(run.as_mut().poll(cx).is_pending());
            script.work.set(Work::Ack);
            script.work_waker.borrow_mut().take().unwrap().wake();
            if before_observe {
                script.fire_timer();
                assert_eq!(
                    script.now.get(),
                    script.stop,
                    "timer capped at the original stop"
                );
            } else {
                script.stop_on_observe.set(true);
            }
            assert_eq!(
                failure(run.as_mut().poll(cx)),
                "trial viewer Acquire reached caller cutoff: waiting for Acquire result"
            );
            let mut expected = vec!["observe", "arm", "poll", "drop", "abort", "close", "drain"];
            if !before_observe {
                expected.insert(3, "observe");
            }
            assert_eq!(*script.events.borrow(), expected);
        }
    }

    #[test]
    fn causal_errors_survive_a_late_clock_and_both_cleanup_failures() {
        for transport in [true, false] {
            let script = Script::new();
            let cause = if transport {
                SessionFailure::Closed.to_string()
            } else {
                script.click.set(Err("native pump failure"));
                script.stop_on_observe.set(true);
                "native pump failure".into()
            };
            script.close_error.set(Some("native teardown failure"));
            script.drain_error.set(Some(SessionFailure::Timeout));
            let mut run = pin!(script.run());
            let cx = &mut Context::from_waker(Waker::noop());
            if transport {
                assert!(run.as_mut().poll(cx).is_pending());
                script.work.set(Work::ErrorAtStop);
                script.work_waker.borrow_mut().take().unwrap().wake();
            }
            let error = failure(run.as_mut().poll(cx));
            assert_eq!(
                error,
                format!(
                    "{cause}; viewer shutdown: native teardown failure; client drain: {}",
                    SessionFailure::Timeout
                )
            );
            let mut expected = vec!["observe", "abort", "close", "drain"];
            if transport {
                expected.splice(1..1, ["arm", "poll", "observe", "poll", "drop"]);
            }
            assert_eq!(*script.events.borrow(), expected);
        }
    }

    #[test]
    fn ready_late_ack_or_rejected_exact_cue_retires_without_activation() {
        for late in [true, false] {
            let script = Script::new();
            let expected_error = if late {
                script.work.set(Work::AckAtStop);
                "trial viewer Acquire reached caller cutoff: ACK returned before viewer confirmation"
            } else {
                script.work.set(Work::Ack);
                script.confirm_error.set(Some("exact viewer cue rejected"));
                "exact viewer cue rejected"
            };
            let mut run = pin!(script.run());
            assert_eq!(
                failure(run.as_mut().poll(&mut Context::from_waker(Waker::noop()))),
                expected_error
            );
            let mut expected = vec!["observe", "arm", "poll", "drop", "abort", "close", "drain"];
            if !late {
                expected.insert(4, "confirm");
            }
            assert_eq!(*script.events.borrow(), expected);
        }
    }

    #[test]
    fn failed_arm_retires_the_client_without_polling_or_confirming() {
        let script = Script::new();
        script.begin_error.set(Some("foreign viewer binding"));
        let mut run = pin!(script.run());
        assert_eq!(
            failure(run.as_mut().poll(&mut Context::from_waker(Waker::noop()))),
            "foreign viewer binding"
        );
        assert_eq!(
            *script.events.borrow(),
            ["observe", "arm", "abort", "close", "drain"]
        );
    }
}

mod post_ack {
    use super::*;
    use std::{
        collections::VecDeque,
        pin::Pin,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        task::Wake,
    };

    #[derive(Debug, PartialEq, Eq)]
    enum Effect {
        ObserveGesture,
        Arm,
        PollAcquire,
        DropAcquire,
        Confirm,
        DropTapWrite,
        Receive,
        Pump,
        Send(B5ShiftEdge),
        Abort,
        Close,
        Idle,
    }
    use Effect::*;

    enum Sample {
        Edge(B5ShiftEdge),
        Veto,
        Exception,
    }

    struct Script {
        exact: Rc<()>,
        now: Cell<Instant>,
        lease: Instant,
        stop: Instant,
        timer: RefCell<Option<(Instant, Waker)>>,
        effects: RefCell<Vec<Effect>>,
        samples: RefCell<VecDeque<Sample>>,
        native_tap: Cell<(u32, u64, bool)>,
        native_source: Cell<B5TapSource>,
        acquire_source: B5TapSource,
        acquire_result: Cell<Poll<Result<u64, SessionFailure>>>,
        expire_in_tap_pump: Cell<bool>,
        replace_lease_in_tap_pump: Cell<bool>,
        control: Cell<Poll<B5TrialControl>>,
        stop_in_control: Cell<bool>,
        stop_in_pump: Cell<bool>,
        write: Cell<Poll<Result<(), SessionFailure>>>,
        fail_close: Cell<bool>,
        fail_idle: Cell<bool>,
    }

    impl Script {
        fn new() -> Self {
            let start = Instant::now();
            Self {
                exact: Rc::new(()),
                now: Cell::new(start),
                lease: start + Duration::from_millis(12),
                stop: start + Duration::from_millis(35),
                timer: RefCell::default(),
                effects: RefCell::default(),
                samples: RefCell::default(),
                native_tap: Cell::new((0, 0, false)),
                native_source: Cell::new(B5TapSource::Physical),
                acquire_source: B5TapSource::Physical,
                acquire_result: Cell::new(Poll::Pending),
                expire_in_tap_pump: Cell::new(false),
                replace_lease_in_tap_pump: Cell::new(false),
                control: Cell::new(Poll::Pending),
                stop_in_control: Cell::new(false),
                stop_in_pump: Cell::new(false),
                write: Cell::new(Poll::Ready(Ok(()))),
                fail_close: Cell::new(false),
                fail_idle: Cell::new(false),
            }
        }

        fn log(&self, effect: Effect) {
            self.effects.borrow_mut().push(effect);
        }

        fn assert_effects(&self, expected: &[Effect]) {
            assert_eq!(self.effects.borrow().as_slice(), expected);
        }

        fn queue(&self, sample: Sample) {
            self.samples.borrow_mut().push_back(sample);
        }

        fn peer_close(&self) {
            self.control
                .set(Poll::Ready(B5TrialControl::PeerNormalClose));
        }

        async fn run(&self, finish: B5TrialFinish) -> Result<B5LocalShiftEnd, B5PostAckFailure> {
            drive_b5_post_ack(
                &mut Viewer {
                    script: self,
                    clicked: None,
                    source: finish.tap_source().unwrap_or(B5TapSource::Physical),
                    tap_intent: finish.tap_source().map(|source| B5ViewerTapIntent {
                        episode: Rc::clone(&self.exact),
                        epoch: EPOCH,
                        source,
                    }),
                    tap_ack: finish.tap_source().map(|_| EPOCH),
                },
                Client {
                    script: self,
                    exact: Rc::clone(&self.exact),
                    core: active(),
                },
                finish,
                self.stop,
                || self.now.get(),
                |cx, at| *self.timer.borrow_mut() = Some((at, cx.waker().clone())),
            )
            .await
        }

        fn fire_timer(&self) -> Instant {
            let (at, waker) = self
                .timer
                .borrow_mut()
                .take()
                .expect("no deadline wake armed");
            self.now.set(at);
            waker.wake();
            at
        }
    }

    struct Client<'a> {
        script: &'a Script,
        exact: Rc<()>,
        core: ClientSession,
    }

    impl Client<'_> {
        fn exact(&self) {
            assert!(Rc::ptr_eq(&self.exact, &self.script.exact));
        }

        async fn idle(self) -> Result<(), SessionFailure> {
            self.exact();
            self.script.log(Idle);
            if self.script.fail_idle.get() {
                Err(SessionFailure::Timeout)
            } else {
                Ok(())
            }
        }
    }

    struct Viewer<'a> {
        script: &'a Script,
        clicked: Option<u64>,
        source: B5TapSource,
        tap_intent: Option<B5ViewerTapIntent>,
        tap_ack: Option<u64>,
    }

    struct TapAcquire<'client, 'script>(&'client mut Client<'script>);

    impl<'a> B5AcquireViewer for Viewer<'a> {
        type Client = Client<'a>;
        type Ack = u64;

        fn tap_diagnostic_source(&self) -> Option<B5TapSource> {
            Some(self.source)
        }

        fn observe_click(&mut self) -> Result<bool, String> {
            assert!(
                self.tap_ack.is_none(),
                "do not reobserve the click after ACK"
            );
            self.script.log(ObserveGesture);
            let (flags, epoch, ready) = self.script.native_tap.get();
            observe_b5_viewer_tap(
                tap_tick_data(
                    flags,
                    epoch,
                    ready.then(|| self.script.native_source.get()),
                    None,
                ),
                &mut self.clicked,
                &mut self.tap_intent,
                B5TapScope {
                    episode: &self.script.exact,
                    source: self.source,
                },
            )
        }

        fn arm<'client>(
            &mut self,
            client: &'client mut Self::Client,
            stop: Instant,
            _trace: Option<&'client mut ShiftTapClientAcquire>,
        ) -> Result<impl Future<Output = Result<u64, SessionFailure>> + use<'client, 'a>, String>
        {
            assert!(self.tap_ack.is_none());
            client.exact();
            assert!(std::ptr::eq(self.script, client.script));
            assert_eq!(stop, self.script.stop);
            self.script.log(Arm);
            Ok(TapAcquire(client))
        }

        fn confirm(&mut self, epoch: u64, client: &Self::Client) -> Result<(), String> {
            assert!(self.tap_ack.is_none());
            client.exact();
            self.script.log(Confirm);
            if self.clicked != Some(epoch) || self.script.now.get() >= self.script.lease {
                return Err("unmatched or expired ACK".into());
            }
            self.tap_ack = Some(epoch);
            Ok(())
        }

        fn abort(client: Self::Client) -> impl Future<Output = Result<(), SessionFailure>> {
            client.exact();
            client.script.log(Abort);
            client.idle()
        }

        fn shutdown(&mut self) -> Result<(), String> {
            self.script.log(Close);
            if self.script.fail_close.get() {
                Err("viewer destroy failed".into())
            } else {
                Ok(())
            }
        }
    }

    impl B5PostAckViewer for Viewer<'_> {
        fn poll_control(
            client: &mut Self::Client,
            _: &mut Context<'_>,
            stop: Instant,
        ) -> Poll<B5TrialControl> {
            client.exact();
            assert_eq!(stop, client.script.stop);
            assert!(client.script.now.get() < stop);
            client.script.log(Receive);
            if client.script.stop_in_control.get() {
                client.script.now.set(stop);
            }
            client.script.control.replace(Poll::Pending)
        }

        fn shift_tick(
            &mut self,
            client: &mut Self::Client,
            turn: B5ShiftTurn,
            cx: &mut Context<'_>,
            stop: Instant,
        ) -> B5InputOutcome {
            client.exact();
            let s = self.script;
            assert!(std::ptr::eq(client.script, s));
            assert_eq!(stop, s.stop);
            assert!(s.now.get() < stop);
            // Reuse the production one-turn classifier and one-poll writer;
            // only the native pump and exact-client write are scripted here.
            b5_shift_turn(
                client.core.input_scope(),
                EPOCH,
                &Cell::new(false),
                turn,
                || {
                    s.log(Pump);
                    if s.stop_in_pump.get() {
                        s.now.set(stop);
                    }
                    let (flags, edge) = match s.samples.borrow_mut().pop_front() {
                        None => (B5_OWNED_INSIDE, None),
                        Some(Sample::Edge(edge)) => (B5_OWNED_INSIDE, Some(edge)),
                        Some(Sample::Veto) => (0, None),
                        Some(Sample::Exception) => return Err("native pump exception".into()),
                    };
                    Ok(B5ShiftTick {
                        focus: B5FocusObservation {
                            flags,
                            epoch: EPOCH,
                        },
                        edge,
                    })
                },
                |sample| {
                    assert!(s.now.get() < s.lease, "no send after original lease cutoff");
                    let edge = match sample.event {
                        InputEvent::Down(_) => B5ShiftEdge::Down,
                        InputEvent::Up(_) => B5ShiftEdge::Up,
                        event => panic!("unexpected key trial write: {event:?}"),
                    };
                    let write = std::future::poll_fn(|_| {
                        s.log(Send(edge));
                        s.write.replace(Poll::Ready(Ok(())))
                    });
                    B5InputOutcome::from_write(poll_b5_pointer_write(cx, write), || true)
                },
            )
        }

        fn tap_tick(
            &mut self,
            client: &mut Self::Client,
            cx: &mut Context<'_>,
            stop: Instant,
        ) -> B5InputOutcome {
            let s = self.script;
            client.exact();
            assert!(std::ptr::eq(s, client.script));
            const ACK_LEASE: u64 = 71;
            let active_lease = Cell::new(ACK_LEASE);
            let timely = || s.now.get() < stop && s.now.get() < s.lease;
            b5_viewer_tap_turn(
                self.tap_ack,
                self.tap_intent.take(),
                B5TapScope {
                    episode: &s.exact,
                    source: self.source,
                },
                &Cell::new(false),
                timely,
                |epoch| {
                    s.log(Pump);
                    if s.expire_in_tap_pump.get() {
                        s.now.set(s.lease);
                    }
                    if s.replace_lease_in_tap_pump.get() {
                        active_lease.set(ACK_LEASE + 1);
                    }
                    let (flags, edge) = match s.samples.borrow_mut().pop_front() {
                        None => (B5_OWNED_INSIDE, None),
                        Some(Sample::Edge(edge)) => (B5_OWNED_INSIDE, Some(edge)),
                        Some(Sample::Veto) => (0, None),
                        Some(Sample::Exception) => return Err("native pump exception".into()),
                    };
                    Ok(tap_tick_data(
                        flags,
                        epoch,
                        (flags == B5_OWNED_INSIDE).then(|| s.native_source.get()),
                        edge,
                    ))
                },
                || {
                    if !b5_tap_write_authorized(
                        true,
                        || Some(active_lease.get()),
                        ACK_LEASE,
                        timely,
                    ) {
                        return B5InputOutcome::LatchedVeto;
                    }
                    B5InputOutcome::from_write(
                        poll_b5_pointer_write(cx, TapWrite { s, pending: false }),
                        || true,
                    )
                },
            )
        }

        fn idle_after_peer_close(
            client: Self::Client,
        ) -> impl Future<Output = Result<(), SessionFailure>> {
            client.idle()
        }
    }

    impl Future for TapAcquire<'_, '_> {
        type Output = Result<u64, SessionFailure>;

        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
            self.0.script.log(PollAcquire);
            self.0.script.acquire_result.replace(Poll::Pending)
        }
    }

    impl Drop for TapAcquire<'_, '_> {
        fn drop(&mut self) {
            self.0.script.log(DropAcquire);
        }
    }

    struct TapWrite<'a> {
        s: &'a Script,
        pending: bool,
    }

    impl Future for TapWrite<'_> {
        type Output = Result<(), SessionFailure>;

        fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
            self.s.log(Send(B5ShiftEdge::Down));
            let result = self.s.write.replace(Poll::Ready(Ok(())));
            self.pending = result.is_pending();
            result
        }
    }

    impl Drop for TapWrite<'_> {
        fn drop(&mut self) {
            if self.pending {
                self.s.log(DropTapWrite);
            }
        }
    }

    fn tap_tick_data(
        flags: u32,
        epoch: u64,
        tap_ready: Option<B5TapSource>,
        edge: Option<B5ShiftEdge>,
    ) -> B5TrialTick {
        B5TrialTick {
            shift: B5ShiftTick {
                focus: B5FocusObservation { flags, epoch },
                edge,
            },
            tap_ready,
        }
    }

    impl Script {
        async fn run_tap(&self) -> Result<Result<B5LocalShiftEnd, B5PostAckFailure>, String> {
            let mut viewer = Viewer {
                script: self,
                clicked: None,
                source: self.acquire_source,
                tap_intent: None,
                tap_ack: None,
            };
            let client = Client {
                script: self,
                exact: Rc::clone(&self.exact),
                core: active(),
            };
            let arm = |cx: &mut Context<'_>, at| {
                *self.timer.borrow_mut() = Some((at, cx.waker().clone()))
            };
            let client =
                drive_b5_acquire(&mut viewer, client, self.stop, || self.now.get(), arm, None)
                    .await?;
            Ok(drive_b5_post_ack(
                &mut viewer,
                client,
                match self.acquire_source {
                    B5TapSource::Physical => B5TrialFinish::Tap,
                    B5TapSource::Button => B5TrialFinish::TapButton,
                },
                self.stop,
                || self.now.get(),
                arm,
            )
            .await)
        }

        fn complete_tap(&self) {
            self.native_tap.set((B5_OWNED_INSIDE, EPOCH, true));
        }
    }

    #[test]
    fn tap_gesture_waits_for_completion_before_acquire_then_uses_exact_ack_without_new_key() {
        let s = Script::new();
        let mut work = pin!(s.run_tap());
        let cx = &mut Context::from_waker(Waker::noop());
        assert!(work.as_mut().poll(cx).is_pending()); // no accepted click
        s.native_tap.set((B5_OWNED_INSIDE, EPOCH, false)); // accepted click; incomplete tap
        assert!(work.as_mut().poll(cx).is_pending());
        s.assert_effects(&[ObserveGesture, ObserveGesture]);
        s.complete_tap();
        assert!(work.as_mut().poll(cx).is_pending()); // Acquire, still no original ACK
        s.assert_effects(&[
            ObserveGesture,
            ObserveGesture,
            ObserveGesture,
            Arm,
            PollAcquire,
        ]);
        s.acquire_result.set(Poll::Ready(Ok(EPOCH)));
        assert!(work.as_mut().poll(cx).is_pending()); // exact ACK, control, fresh validation, sole write
        s.peer_close();
        assert_eq!(
            ready(work.as_mut().poll(cx)).unwrap().unwrap(),
            B5LocalShiftEnd::TapRequestedThenPeerClose
        );
        s.assert_effects(&[
            ObserveGesture,
            ObserveGesture,
            ObserveGesture,
            Arm,
            PollAcquire,
            ObserveGesture,
            PollAcquire,
            DropAcquire,
            Confirm,
            Receive,
            Pump,
            Send(B5ShiftEdge::Down),
            Receive,
            Close,
            Idle,
        ]);
    }

    #[test]
    fn tap_gesture_waiting_and_pending_veto_or_stale_ack_never_reach_a_write() {
        for (complete, loss) in [
            (false, (0, 0, false)),
            (true, (0, 0, false)),
            (true, (B5_OWNED_INSIDE, EPOCH + 1, true)),
            (true, (B5_OWNED_INSIDE, EPOCH, false)),
            (true, (B5_WINDOW_CLOSED, 0, false)),
        ] {
            let s = Script::new();
            s.native_tap.set((B5_OWNED_INSIDE, EPOCH, complete));
            let mut work = pin!(s.run_tap());
            let cx = &mut Context::from_waker(Waker::noop());
            assert!(work.as_mut().poll(cx).is_pending());
            s.native_tap.set(loss);
            s.acquire_result.set(Poll::Ready(Ok(EPOCH)));
            assert!(ready(work.as_mut().poll(cx)).is_err());
            if complete {
                s.assert_effects(&[
                    ObserveGesture,
                    Arm,
                    PollAcquire,
                    ObserveGesture,
                    DropAcquire,
                    Abort,
                    Close,
                    Idle,
                ]);
            } else {
                s.assert_effects(&[ObserveGesture, ObserveGesture, Abort, Close, Idle]);
            }
        }
        let s = Script::new();
        s.complete_tap();
        s.acquire_result.set(Poll::Ready(Ok(EPOCH + 1)));
        let mut work = pin!(s.run_tap());
        assert!(ready(work.as_mut().poll(&mut Context::from_waker(Waker::noop()))).is_err());
        s.assert_effects(&[
            ObserveGesture,
            Arm,
            PollAcquire,
            DropAcquire,
            Confirm,
            Abort,
            Close,
            Idle,
        ]);
    }

    #[test]
    fn tap_failure_trace_separates_initial_refusal_pending_loss_and_ack_refusal() {
        for (phase, expected_polls) in [
            ("await_local_gesture", 0),
            ("revalidate_pending_acquire", 1),
            ("confirm_ack", 2),
        ] {
            let s = Script::new();
            let mut work = pin!(s.run_tap());
            let cx = &mut Context::from_waker(Waker::noop());
            if expected_polls != 0 {
                s.complete_tap();
                assert!(work.as_mut().poll(cx).is_pending());
            }
            if phase == "confirm_ack" {
                s.acquire_result.set(Poll::Ready(Ok(EPOCH + 1)));
            } else {
                s.native_tap.set((B5_WINDOW_CLOSED, 0, false));
                s.acquire_result.set(Poll::Ready(Ok(EPOCH)));
            }
            let error = ready(work.as_mut().poll(cx)).unwrap_err();
            assert!(
                error.contains(&format!(
                    "union_tap_diag_v1 source=physical phase={phase} acquire_polls={expected_polls} "
                )),
                "missing phase and real poll count: {error}"
            );
            assert!(error.contains("window_shutdown=ok endpoint_idle=ok"));
            let effects = s.effects.borrow();
            assert_eq!(
                effects
                    .iter()
                    .filter(|event| **event == PollAcquire)
                    .count(),
                expected_polls
            );
            assert_eq!(&effects[effects.len() - 3..], &[Abort, Close, Idle]);
        }
    }

    #[test]
    fn button_trace_names_the_first_veto_without_claiming_unknown_observations() {
        let mut message = String::new();
        B5ButtonTrace::append(
            &mut message,
            Some(B5ButtonTrace([1, 2, 12, 3, 31, 16, 2, 2])),
        );
        assert_eq!(
            message,
            " native_trace=recorded first_veto=button_release_sequence:12 first_event=3 \
            veto_flags=0x10 last_wait=press_missed_button:2 last_wait_event=2 \
            milestones=owner_eligible,press_seen,press_admitted,press_dispatched,release_seen milestone_bits=0x1f"
        );
        message.clear();
        B5ButtonTrace::append(
            &mut message,
            Some(B5ButtonTrace([2, 2, 12, 3, 31, 16, 2, 2])),
        );
        assert_eq!(
            message,
            " native_trace=unknown_schema native_version=2 native_source=2"
        );
        message.clear();
        B5ButtonTrace::append(&mut message, None);
        assert_eq!(message, " native_trace=unavailable");
    }

    #[test]
    fn tap_gesture_post_ack_revalidates_before_sending_and_expires_at_original_equality() {
        for (expire, sample) in [
            (true, None),
            (false, Some(Sample::Veto)),
            (false, Some(Sample::Edge(B5ShiftEdge::Down))),
        ] {
            let s = Script::new();
            s.expire_in_tap_pump.set(expire);
            if let Some(sample) = sample {
                s.queue(sample);
            }
            let mut work = pin!(s.run(B5TrialFinish::Tap));
            let terminal =
                ready(work.as_mut().poll(&mut Context::from_waker(Waker::noop()))).unwrap_err();
            assert!(!terminal.tap_locally_accepted);
            assert!(matches!(terminal.cause, Some(B5PostAckCause::Local(_))));
            if expire {
                assert_eq!(s.now.get(), s.lease);
            }
            s.assert_effects(&[Receive, Pump, Abort, Close, Idle]);
        }
    }

    #[test]
    fn tap_gesture_control_precedes_the_local_turn_and_pending_write_drops_without_retry() {
        for control in [
            B5TrialControl::PeerNormalClose,
            B5TrialControl::Update(ClientUpdate::Ignored),
            B5TrialControl::Failed(SessionFailure::Closed),
        ] {
            let s = Script::new();
            s.control.set(Poll::Ready(control));
            let mut work = pin!(s.run(B5TrialFinish::Tap));
            let terminal =
                ready(work.as_mut().poll(&mut Context::from_waker(Waker::noop()))).unwrap_err();
            assert!(matches!(
                terminal.cause,
                Some(
                    B5PostAckCause::PeerCloseBefore(B5ShiftEdge::Down)
                        | B5PostAckCause::UnexpectedControl(ClientUpdate::Ignored)
                        | B5PostAckCause::Control(SessionFailure::Closed)
                )
            ));
            assert!(!terminal.tap_locally_accepted);
            s.assert_effects(&[Receive, Abort, Close, Idle]);
        }
        let s = Script::new();
        s.write.set(Poll::Pending);
        let mut work = pin!(s.run(B5TrialFinish::Tap));
        let terminal =
            ready(work.as_mut().poll(&mut Context::from_waker(Waker::noop()))).unwrap_err();
        assert!(matches!(
            terminal.cause,
            Some(B5PostAckCause::Local(B5InputOutcome::PendingAbandoned))
        ));
        assert!(!terminal.tap_locally_accepted);
        assert!(s.timer.borrow().is_none());
        s.assert_effects(&[
            Receive,
            Pump,
            Send(B5ShiftEdge::Down),
            DropTapWrite,
            Abort,
            Close,
            Idle,
        ]);
    }

    #[test]
    fn tap_gesture_foreign_or_missing_intent_cannot_pump_or_write() {
        let episode = Rc::new(());
        for (ack, intent) in [
            (None, None),
            (Some(EPOCH), None),
            (
                Some(EPOCH),
                Some(B5ViewerTapIntent {
                    episode: Rc::new(()),
                    epoch: EPOCH,
                    source: B5TapSource::Physical,
                }),
            ),
            (
                Some(EPOCH),
                Some(B5ViewerTapIntent {
                    episode: Rc::clone(&episode),
                    epoch: EPOCH + 1,
                    source: B5TapSource::Physical,
                }),
            ),
        ] {
            let result = b5_viewer_tap_turn(
                ack,
                intent,
                B5TapScope {
                    episode: &episode,
                    source: B5TapSource::Physical,
                },
                &Cell::new(false),
                || true,
                |_| panic!("no pump without the exact intent and ACK"),
                || panic!("no write"),
            );
            assert!(matches!(
                result,
                B5InputOutcome::NoAcknowledgedScope | B5InputOutcome::LatchedVeto
            ));
        }
    }

    #[test]
    fn button_tap_scheduler_rejects_source_confusion_before_acquire_and_write() {
        for (source, wrong_source, finish) in [
            (
                B5TapSource::Button,
                B5TapSource::Physical,
                B5TrialFinish::TapButton,
            ),
            (
                B5TapSource::Physical,
                B5TapSource::Button,
                B5TrialFinish::Tap,
            ),
        ] {
            let s = Script {
                acquire_source: source,
                ..Script::new()
            };
            s.native_source.set(wrong_source);
            s.complete_tap();
            let mut task = pin!(s.run_tap());
            let cx = &mut Context::from_waker(Waker::noop());
            assert!(ready(task.as_mut().poll(cx)).is_err());
            s.assert_effects(&[ObserveGesture, Abort, Close, Idle]);

            let s = Script::new();
            s.native_source.set(wrong_source);
            let mut task = pin!(s.run(finish));
            let failure = ready(task.as_mut().poll(cx)).unwrap_err();
            assert!(matches!(
                failure.cause,
                Some(B5PostAckCause::Local(B5InputOutcome::LatchedVeto))
            ));
            assert!(!failure.tap_locally_accepted);
            s.assert_effects(&[Receive, Pump, Abort, Close, Idle]);

            // A Rust intent tagged for another source/episode/epoch is not a
            // permit to pump, even if the potential subsequent sample matches.
            let scope = B5TapScope {
                episode: &s.exact,
                source,
            };
            for (episode, epoch, source) in [
                (s.exact.clone(), EPOCH, wrong_source),
                (Rc::new(()), EPOCH, source),
                (s.exact.clone(), EPOCH + 1, source),
            ] {
                let result = b5_viewer_tap_turn(
                    Some(EPOCH),
                    Some(B5ViewerTapIntent {
                        episode,
                        epoch,
                        source,
                    }),
                    scope,
                    &Cell::new(false),
                    || true,
                    |_| panic!("stale intent pumped"),
                    || panic!("stale intent wrote"),
                );
                assert!(matches!(result, B5InputOutcome::LatchedVeto));
            }
        }
    }

    #[test]
    fn button_tap_scheduler_preserves_original_control_cutoffs_and_pending_abandonment() {
        let cx = &mut Context::from_waker(Waker::noop());
        for (kind, expected) in [
            (0, vec![Receive, Abort, Close, Idle]),
            (1, vec![Receive, Pump, Abort, Close, Idle]),
            (
                2,
                vec![
                    Receive,
                    Pump,
                    Send(B5ShiftEdge::Down),
                    DropTapWrite,
                    Abort,
                    Close,
                    Idle,
                ],
            ),
            (3, vec![Abort, Close, Idle]),
            (4, vec![Receive, Pump, Abort, Close, Idle]),
        ] {
            let s = Script::new();
            s.native_source.set(B5TapSource::Button);
            match kind {
                0 => s.peer_close(),
                1 => s.expire_in_tap_pump.set(true),
                2 => s.write.set(Poll::Pending),
                3 => s.now.set(s.stop),
                4 => s.replace_lease_in_tap_pump.set(true),
                _ => unreachable!(),
            }
            let mut task = pin!(s.run(B5TrialFinish::TapButton));
            let failure = ready(task.as_mut().poll(cx)).unwrap_err();
            assert!(!failure.tap_locally_accepted);
            assert!(matches!(
                (kind, failure.cause),
                (0, Some(B5PostAckCause::PeerCloseBefore(B5ShiftEdge::Down)))
                    | (1, Some(B5PostAckCause::Local(B5InputOutcome::LatchedVeto)))
                    | (
                        2,
                        Some(B5PostAckCause::Local(B5InputOutcome::PendingAbandoned))
                    )
                    | (3, Some(B5PostAckCause::OwningCutoff))
                    | (4, Some(B5PostAckCause::Local(B5InputOutcome::LatchedVeto)))
            ));
            s.assert_effects(&expected);
        }
        let s = Script {
            acquire_source: B5TapSource::Button,
            ..Script::new()
        };
        s.native_source.set(B5TapSource::Button);
        s.complete_tap();
        s.acquire_result.set(Poll::Ready(Ok(EPOCH)));
        let mut task = pin!(s.run_tap());
        assert!(task.as_mut().poll(cx).is_pending());
        s.peer_close();
        assert_eq!(
            ready(task.as_mut().poll(cx)).unwrap().unwrap(),
            B5LocalShiftEnd::TapRequestedThenPeerClose
        );
        s.assert_effects(&[
            ObserveGesture,
            Arm,
            PollAcquire,
            DropAcquire,
            Confirm,
            Receive,
            Pump,
            Send(B5ShiftEdge::Down),
            Receive,
            Close,
            Idle,
        ]);
    }

    fn ready<T>(result: Poll<T>) -> T {
        let Poll::Ready(value) = result else {
            panic!("expected a terminal turn")
        };
        value
    }

    #[test]
    fn tap_local_acceptance_survives_timeout_without_more_pumping() {
        let s = Script::new();
        let mut work = pin!(s.run(B5TrialFinish::Tap));
        let cx = &mut Context::from_waker(Waker::noop());
        assert!(work.as_mut().poll(cx).is_pending());
        assert_eq!(s.fire_timer(), s.stop);
        let terminal = ready(work.as_mut().poll(cx)).unwrap_err();
        assert!(terminal.tap_locally_accepted);
        assert!(matches!(terminal.cause, Some(B5PostAckCause::OwningCutoff)));
        s.assert_effects(&[Receive, Pump, Send(B5ShiftEdge::Down), Abort, Close, Idle]);
    }

    #[test]
    fn tap_waits_only_for_local_terminal_after_one_down() {
        let s = Script::new();
        let mut work = pin!(s.run(B5TrialFinish::Tap));
        let cx = &mut Context::from_waker(Waker::noop());
        assert!(work.as_mut().poll(cx).is_pending());
        s.assert_effects(&[Receive, Pump, Send(B5ShiftEdge::Down)]);
        assert_eq!(s.timer.borrow().as_ref().unwrap().0, s.stop);
        s.queue(Sample::Edge(B5ShiftEdge::Up));
        assert!(work.as_mut().poll(cx).is_pending());
        s.peer_close();
        assert_eq!(
            ready(work.as_mut().poll(cx)).unwrap(),
            B5LocalShiftEnd::TapRequestedThenPeerClose
        );
        assert_eq!(s.samples.borrow().len(), 1);
        s.assert_effects(&[
            Receive,
            Pump,
            Send(B5ShiftEdge::Down),
            Receive,
            Receive,
            Close,
            Idle,
        ]);
    }

    #[test]
    fn peer_close_precedes_ready_local_edges() {
        for (finish, after_down) in [
            (B5TrialFinish::MatchingUp, false),
            (B5TrialFinish::MatchingUp, true),
            (B5TrialFinish::LeaseExpiry, true),
        ] {
            let s = Script::new();
            let mut work = pin!(s.run(finish));
            let cx = &mut Context::from_waker(Waker::noop());
            if after_down {
                s.queue(Sample::Edge(B5ShiftEdge::Down));
                assert!(work.as_mut().poll(cx).is_pending());
                s.queue(Sample::Edge(B5ShiftEdge::Up));
            } else {
                s.queue(Sample::Edge(B5ShiftEdge::Down));
            }
            s.peer_close();
            let terminal = ready(work.as_mut().poll(cx));
            assert_eq!(
                s.samples.borrow().len(),
                1,
                "close must not pump the ready event"
            );
            match (finish, after_down) {
                (B5TrialFinish::MatchingUp, false) => {
                    assert!(matches!(
                        terminal.unwrap_err().cause,
                        Some(B5PostAckCause::PeerCloseBefore(B5ShiftEdge::Down))
                    ));
                    s.assert_effects(&[Receive, Abort, Close, Idle]);
                }
                (B5TrialFinish::MatchingUp, true) => {
                    assert!(matches!(
                        terminal.unwrap_err().cause,
                        Some(B5PostAckCause::PeerCloseBefore(B5ShiftEdge::Up))
                    ));
                    s.assert_effects(&[
                        Receive,
                        Pump,
                        Send(B5ShiftEdge::Down),
                        Receive,
                        Abort,
                        Close,
                        Idle,
                    ]);
                }
                (B5TrialFinish::LeaseExpiry, true) => {
                    assert_eq!(terminal.unwrap(), B5LocalShiftEnd::DownOnlyThenPeerClose);
                    s.assert_effects(&[
                        Receive,
                        Pump,
                        Send(B5ShiftEdge::Down),
                        Receive,
                        Close,
                        Idle,
                    ]);
                }
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn wrong_close_eof_and_unexpected_updates_are_not_settlement() {
        for observation in [
            B5TrialControl::Failed(SessionFailure::EndOfControl),
            B5TrialControl::Failed(SessionFailure::Closed),
            B5TrialControl::Failed(SessionFailure::Rejected(union_net::Reject::Busy)),
            B5TrialControl::Update(ClientUpdate::Ignored),
            B5TrialControl::Update(ClientUpdate::Acquired),
            B5TrialControl::Update(ClientUpdate::GenerationChanged),
        ] {
            let s = Script::new();
            let cx = &mut Context::from_waker(Waker::noop());
            let mut work = pin!(s.run(B5TrialFinish::LeaseExpiry));
            s.queue(Sample::Edge(B5ShiftEdge::Down));
            assert!(work.as_mut().poll(cx).is_pending());
            let failure = match &observation {
                B5TrialControl::Failed(e) => format!("Control({e:?})"),
                B5TrialControl::Update(u) => format!("{:?}", B5PostAckCause::UnexpectedControl(*u)),
                B5TrialControl::PeerNormalClose => unreachable!(),
            };
            s.control.set(Poll::Ready(observation));
            let error = ready(work.as_mut().poll(cx)).unwrap_err();
            assert_eq!(format!("{:?}", error.cause.unwrap()), failure);
            assert!(error.observed_end.is_none());
            s.assert_effects(&[
                Receive,
                Pump,
                Send(B5ShiftEdge::Down),
                Receive,
                Abort,
                Close,
                Idle,
            ]);
        }
    }

    #[test]
    fn ordered_down_then_up_closes_same_tick_then_only_observes_close() {
        for fail_close in [false, true] {
            let s = Script::new();
            let cx = &mut Context::from_waker(Waker::noop());
            let mut work = pin!(s.run(B5TrialFinish::MatchingUp));
            s.queue(Sample::Edge(B5ShiftEdge::Down));
            assert!(work.as_mut().poll(cx).is_pending());
            s.fail_close.set(fail_close);
            s.queue(Sample::Edge(B5ShiftEdge::Up));
            let after_up = work.as_mut().poll(cx);
            let mut expected = vec![
                Receive,
                Pump,
                Send(B5ShiftEdge::Down),
                Receive,
                Pump,
                Send(B5ShiftEdge::Up),
                Close,
            ];
            if fail_close {
                let error = ready(after_up).unwrap_err();
                assert!(matches!(
                    error.cause,
                    Some(B5PostAckCause::UpWindowShutdown)
                ));
                assert_eq!(
                    error.window_shutdown.as_deref(),
                    Some("viewer destroy failed")
                );
                expected.extend([Abort, Idle]);
            } else {
                assert!(after_up.is_pending());
                assert_eq!(s.timer.borrow().as_ref().unwrap().0, s.stop);
                s.assert_effects(&expected);
                s.queue(Sample::Edge(B5ShiftEdge::Down));
                assert!(work.as_mut().poll(cx).is_pending());
                s.peer_close();
                assert_eq!(
                    ready(work.as_mut().poll(cx)).unwrap(),
                    B5LocalShiftEnd::DownAndUpThenPeerClose
                );
                assert_eq!(s.samples.borrow().len(), 1);
                expected.extend([Receive, Receive, Idle]);
            }
            s.assert_effects(&expected);
        }
    }

    #[test]
    fn observed_peer_close_does_not_hide_cleanup_failures() {
        let s = Script::new();
        let cx = &mut Context::from_waker(Waker::noop());
        let mut work = pin!(s.run(B5TrialFinish::LeaseExpiry));
        s.queue(Sample::Edge(B5ShiftEdge::Down));
        assert!(work.as_mut().poll(cx).is_pending());
        s.fail_close.set(true);
        s.fail_idle.set(true);
        s.peer_close();
        let error = ready(work.as_mut().poll(cx)).unwrap_err();
        assert!(error.cause.is_none());
        assert_eq!(
            error.observed_end,
            Some(B5LocalShiftEnd::DownOnlyThenPeerClose)
        );
        assert_eq!(
            error.window_shutdown.as_deref(),
            Some("viewer destroy failed")
        );
        assert!(matches!(error.client_idle, Some(SessionFailure::Timeout)));
        s.assert_effects(&[
            Receive,
            Pump,
            Send(B5ShiftEdge::Down),
            Receive,
            Close,
            Abort,
            Idle,
        ]);
    }

    #[test]
    fn expiry_observes_after_the_client_lease_without_completing_from_time() {
        let s = Script::new();
        let cx = &mut Context::from_waker(Waker::noop());
        let mut work = pin!(s.run(B5TrialFinish::LeaseExpiry));
        s.queue(Sample::Edge(B5ShiftEdge::Down));
        assert!(work.as_mut().poll(cx).is_pending());
        s.now.set(s.lease);
        assert!(work.as_mut().poll(cx).is_pending());
        s.assert_effects(&[Receive, Pump, Send(B5ShiftEdge::Down), Receive, Pump]);
        s.peer_close();
        assert_eq!(
            ready(work.as_mut().poll(cx)).unwrap(),
            B5LocalShiftEnd::DownOnlyThenPeerClose
        );
        s.assert_effects(&[
            Receive,
            Pump,
            Send(B5ShiftEdge::Down),
            Receive,
            Pump,
            Receive,
            Close,
            Idle,
        ]);
    }

    #[test]
    fn early_up_extra_down_veto_and_exception_are_not_no_sample() {
        for (finish, down, sample, wanted) in [
            (
                B5TrialFinish::MatchingUp,
                false,
                Sample::Edge(B5ShiftEdge::Up),
                "UnexpectedShiftEdge",
            ),
            (
                B5TrialFinish::MatchingUp,
                true,
                Sample::Edge(B5ShiftEdge::Down),
                "UnexpectedShiftEdge",
            ),
            (
                B5TrialFinish::LeaseExpiry,
                true,
                Sample::Edge(B5ShiftEdge::Up),
                "ShiftObserved",
            ),
            (
                B5TrialFinish::LeaseExpiry,
                true,
                Sample::Edge(B5ShiftEdge::Down),
                "ShiftObserved",
            ),
            (B5TrialFinish::LeaseExpiry, true, Sample::Veto, "FocusVeto"),
            (
                B5TrialFinish::LeaseExpiry,
                true,
                Sample::Exception,
                "NativeFailure",
            ),
        ] {
            let s = Script::new();
            let mut work = pin!(s.run(finish));
            let cx = &mut Context::from_waker(Waker::noop());
            let mut expected = vec![];
            if down {
                s.queue(Sample::Edge(B5ShiftEdge::Down));
                assert!(work.as_mut().poll(cx).is_pending());
                expected.extend([Receive, Pump, Send(B5ShiftEdge::Down)]);
            }
            s.queue(sample);
            let error = ready(work.as_mut().poll(cx)).unwrap_err();
            let Some(B5PostAckCause::Local(cause)) = error.cause else {
                panic!("{error:?}")
            };
            assert!(
                format!("{cause:?}").starts_with(wanted),
                "{cause:?} is not {wanted}"
            );
            expected.extend([Receive, Pump, Abort, Close, Idle]);
            s.assert_effects(&expected);
        }
    }

    #[test]
    fn pending_write_is_not_repolled_and_causal_errors_survive_cleanup() {
        for write in [
            Poll::Pending,
            Poll::Ready(Err(SessionFailure::LocalShiftCutoff)),
        ] {
            let s = Script::new();
            let pending = write.is_pending();
            s.write.set(write);
            s.queue(Sample::Edge(B5ShiftEdge::Down));
            s.fail_close.set(true);
            s.fail_idle.set(true);
            let mut work = pin!(s.run(B5TrialFinish::MatchingUp));
            let error =
                ready(work.as_mut().poll(&mut Context::from_waker(Waker::noop()))).unwrap_err();
            assert!(match error.cause {
                Some(B5PostAckCause::Local(B5InputOutcome::PendingAbandoned)) => pending,
                Some(B5PostAckCause::Local(B5InputOutcome::WriteFailed(
                    SessionFailure::LocalShiftCutoff,
                ))) => !pending,
                _ => false,
            });
            assert_eq!(
                error.window_shutdown.as_deref(),
                Some("viewer destroy failed")
            );
            assert!(matches!(error.client_idle, Some(SessionFailure::Timeout)));
            s.assert_effects(&[Receive, Pump, Send(B5ShiftEdge::Down), Abort, Close, Idle]);
        }
    }

    #[test]
    fn silent_pending_uses_timer_and_never_repolls_work_at_the_owning_cutoff() {
        struct CountWake(AtomicUsize);
        impl Wake for CountWake {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let s = Script::new();
        let wake = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&wake));
        let cx = &mut Context::from_waker(&waker);
        let mut work = pin!(s.run(B5TrialFinish::LeaseExpiry));
        s.queue(Sample::Edge(B5ShiftEdge::Down));
        assert!(work.as_mut().poll(cx).is_pending());
        let mut expected = vec![Receive, Pump, Send(B5ShiftEdge::Down)];
        for tick in 1..=5 {
            let now = s.fire_timer();
            assert_eq!(wake.0.load(Ordering::SeqCst), tick);
            if now == s.stop {
                assert_eq!(tick, 5);
                s.peer_close(); // this cannot be consumed after the owning cutoff
                let error = ready(work.as_mut().poll(cx)).unwrap_err();
                assert!(matches!(error.cause, Some(B5PostAckCause::OwningCutoff)));
                expected.extend([Abort, Close, Idle]);
            } else {
                assert!(work.as_mut().poll(cx).is_pending());
                expected.extend([Receive, Pump]);
            }
        }
        s.assert_effects(&expected);
    }

    #[test]
    fn work_ready_at_cutoff_cannot_settle_or_hide_an_observed_error() {
        for case in 0..4 {
            let s = Script::new();
            let cx = &mut Context::from_waker(Waker::noop());
            let mut work = pin!(s.run(B5TrialFinish::LeaseExpiry));
            s.queue(Sample::Edge(B5ShiftEdge::Down));
            assert!(work.as_mut().poll(cx).is_pending());
            if case < 3 {
                s.stop_in_control.set(true);
            } else {
                s.stop_in_pump.set(true);
            }
            if case == 0 {
                s.peer_close();
            }
            if case == 1 {
                s.control.set(Poll::Ready(B5TrialControl::Failed(
                    SessionFailure::EndOfControl,
                )));
            }
            if case == 3 {
                s.queue(Sample::Exception);
            }
            let error = ready(work.as_mut().poll(cx)).unwrap_err();
            assert!(match error.cause {
                Some(B5PostAckCause::PeerCloseAtCutoff) => case == 0,
                Some(B5PostAckCause::Control(SessionFailure::EndOfControl)) => case == 1,
                Some(B5PostAckCause::OwningCutoff) => case == 2,
                Some(B5PostAckCause::Local(B5InputOutcome::NativeFailure(_))) => case == 3,
                _ => false,
            });
            let mut expected = vec![Receive, Pump, Send(B5ShiftEdge::Down), Receive];
            if case == 3 {
                expected.push(Pump);
            }
            expected.extend([Abort, Close, Idle]);
            s.assert_effects(&expected);
        }
    }
}
