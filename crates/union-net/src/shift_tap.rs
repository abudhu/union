//! Explicit one-shot, private-pair admission for a fixed Left Shift Down request.
//! No generic host connection escapes. This does not establish guest isolation.
use super::*;

const SHIFT: Key = Key {
    scan: 0x2a,
    extended: false,
};

/// The exact guest and Mac sockets, independently verified as isolated by the
/// operator before execution. Private address syntax is not topology evidence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ShiftTapPair {
    host: SocketAddrV4,
    mac: SocketAddrV4,
}

impl ShiftTapPair {
    pub fn new(host: SocketAddrV4, mac: SocketAddrV4) -> Result<Self, SessionFailure> {
        validate_view_only_addresses(host, *mac.ip())
            .map_err(|_| SessionFailure::InvalidShiftTapPair)?;
        if mac.port() == 0 {
            return Err(SessionFailure::InvalidShiftTapPair);
        }
        Ok(Self { host, mac })
    }

    pub async fn connect(
        self,
        identity: &Identity,
        host: &EnrolledPeer,
    ) -> Result<ClientConnection, SessionFailure> {
        ClientConnection::connect_bound(
            self.host,
            self.mac,
            identity,
            host,
            config(identity, host),
            ControlIdle::ShiftTap,
        )
        .await
    }
}

fn config(local: &Identity, peer: &EnrolledPeer) -> SessionConfig {
    SessionConfig {
        capabilities: CAP_INPUT,
        ..view_only_config(local, peer)
    }
}

/// An explicit isolated trial listener; one attempt, no replacement or data lanes.
pub struct ShiftTapListener {
    inner: SessionListener,
    attempted: bool,
    admitted: Option<SessionToken>,
}

impl ShiftTapListener {
    pub fn bind(
        pair: ShiftTapPair,
        host: &Identity,
        mac: &EnrolledPeer,
    ) -> Result<Self, SessionFailure> {
        Ok(Self {
            inner: SessionListener::bind_paired(config(host, mac), ControlIdle::ShiftTap, || {
                PairedListener::bind_session_tap(pair.host, pair.mac, host, mac)
            })?,
            attempted: false,
            admitted: None,
        })
    }

    pub async fn accept(&mut self) -> Result<ShiftTapHost<'_>, SessionFailure> {
        if std::mem::replace(&mut self.attempted, true) {
            return Err(SessionFailure::ShiftTapProtocol);
        }
        let host = self.inner.accept().await?;
        self.admitted = Some(host.owner.token());
        Ok(ShiftTapHost(host))
    }

    pub async fn shutdown(self) -> ShiftTapTeardown {
        let admission_retired = self
            .admitted
            .map(|token| is_retired(&self.inner.state(), token));
        let endpoint_idle = self.inner.shutdown().await;
        ShiftTapTeardown {
            admission_retired,
            endpoint_idle,
        }
    }
}

fn is_retired(state: &HostState, token: SessionToken) -> bool {
    state.authority.info(token).is_err() && !state.has_debt()
}

pub struct ShiftTapTeardown {
    /// None means no application admission completed; not proof of retirement.
    pub admission_retired: Option<bool>,
    pub endpoint_idle: Result<(), SessionFailure>,
}

/// Positive milestones on the exact admitted Shift tap control stream.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ShiftTapHostAcquire {
    #[default]
    NotObserved,
    RequestValidated,
    AckWriteComplete,
}

pub struct ShiftTapHost<'a>(HostConnection<'a>);

impl ShiftTapHost<'_> {
    /// A positive callback only permits a normal local close. It is not peer
    /// confirmation or evidence of native insertion, delivery or teardown.
    /// `eligible` samples the current native recipient. `stopped` and
    /// `ineligible` only read sticky owner state, without native dispatch.
    /// `tap` must call the borrowed fence after native preflight, immediately
    /// before the one synchronous batch. This is not a focus reservation.
    pub async fn run(
        self,
        owning_stop: std::time::Instant,
        stop: impl Future<Output = ()>,
        stopped: impl Fn() -> bool,
        ineligible: impl Fn() -> bool,
        eligible: impl FnMut(Instant) -> bool,
        tap: impl FnOnce(
            std::time::Instant,
            &dyn Fn() -> Result<(), SessionFailure>,
        ) -> Result<bool, SessionFailure>,
    ) -> Result<(), SessionFailure> {
        self.run_with_acquire_trace(
            (owning_stop, None),
            stop,
            stopped,
            ineligible,
            eligible,
            tap,
        )
        .await
    }

    /// The same paired driver with an optional per-attempt diagnostic sink.
    #[doc(hidden)]
    pub async fn run_with_acquire_trace(
        self,
        (owning_stop, acquire_trace): (std::time::Instant, Option<&mut ShiftTapHostAcquire>),
        stop: impl Future<Output = ()>,
        stopped: impl Fn() -> bool,
        ineligible: impl Fn() -> bool,
        eligible: impl FnMut(Instant) -> bool,
        tap: impl FnOnce(
            std::time::Instant,
            &dyn Fn() -> Result<(), SessionFailure>,
        ) -> Result<bool, SessionFailure>,
    ) -> Result<(), SessionFailure> {
        let mut host = self.0;
        let connection = &host.owner.link.0;
        let listener = host.owner.listener;
        let token = host.owner.token();
        let streams = host.control.as_mut().expect("exact fresh owner");
        let fence = Fence {
            stop: Instant::from_std(owning_stop),
            ineligible: &ineligible,
            observe: || {
                let same_source = listener
                    .paired
                    .matches_tap_source(connection.remote_address());
                // The source observation can take Quinn's lock too. Preserve
                // a close recorded during it before checking any local veto.
                if let Some(reason) = connection.close_reason() {
                    return Err(reason.into());
                }
                if stopped() {
                    return Err(SessionFailure::ShiftTapIncomplete);
                }
                if !same_source {
                    return Err(SessionFailure::ShiftTapProtocol);
                }
                Ok(())
            },
        };
        let result = tokio::select! {
            biased;
            error = connection.closed() => Err(error.into()),
            () = stop => (fence.observe)().and(Err(SessionFailure::ShiftTapIncomplete)),
            result = (Driver { runtime: &mut host.runtime, lock: || listener.state(), token, acquire_trace }).drive(
                &mut streams.receive, &mut streams.send, fence, eligible, |cutoff, final_check| tap(cutoff.into_std(), final_check),
            ) => result,
        };
        host.retire(result.as_ref().err());
        result
    }
}

#[derive(Clone, Copy)]
struct Fence<F, V> {
    ineligible: V,
    stop: Instant,
    observe: F,
}

impl<F: Fn() -> Result<(), SessionFailure>, V: Fn() -> bool> Fence<F, V> {
    fn check(&self, lease: Option<Instant>) -> Result<(), SessionFailure> {
        (self.observe)()?;
        // Preserve recorded transport/stop causes before a local veto.
        if (self.ineligible)() {
            return Err(SessionFailure::HostInputIneligible);
        }
        if Instant::now() >= self.stop.min(lease.unwrap_or(self.stop)) {
            return Err(SessionFailure::Timeout);
        }
        Ok(())
    }
}

struct Driver<'r, F> {
    runtime: &'r mut HostRuntime,
    lock: F,
    token: SessionToken,
    acquire_trace: Option<&'r mut ShiftTapHostAcquire>,
}

impl<'s, F: Fn() -> MutexGuard<'s, HostState>> Driver<'_, F> {
    async fn drive(
        self,
        read: &mut impl TrialRead,
        write: &mut impl TrialWrite,
        fence: Fence<impl Fn() -> Result<(), SessionFailure>, impl Fn() -> bool>,
        mut eligible: impl FnMut(Instant) -> bool,
        tap: impl FnOnce(
            Instant,
            &dyn Fn() -> Result<(), SessionFailure>,
        ) -> Result<bool, SessionFailure>,
    ) -> Result<(), SessionFailure> {
        let mut trace = self.acquire_trace;
        let read_frame = async |read: &mut _, end| {
            let mut cursor = ControlRead::new(ControlIdle::ShiftTap);
            timeout_at(
                end,
                poll_fn(|cx| {
                    poll_host_frame(
                        &mut cursor,
                        cx,
                        |cx, bytes| read_trial(read, cx, bytes),
                        || fence.check(Some(end)),
                    )
                }),
            )
            .await
            .map_err(|_| SessionFailure::Timeout)?
        };
        let (header, message) = read_frame(read, fence.stop).await?;
        // Exact first request of a fresh application owner. Never sample the
        // native desktop for the wrong shape, scope or an old request.
        if header.generation != INITIAL_GENERATION
            || header.sequence != 0
            || !matches!(message, Control::Acquire { request_id: 1, .. })
        {
            return Err(SessionFailure::ShiftTapProtocol);
        }
        fence.check(None)?;
        (self.lock)().authority.check_acquire(
            self.token,
            &header,
            message,
            self.runtime.now_ms()?,
        )?;
        if let Some(trace) = trace.as_deref_mut() {
            *trace = ShiftTapHostAcquire::RequestValidated;
        }
        fence.check(None)?;
        let approved = eligible(fence.stop);
        fence.check(None)?;
        if !approved {
            return Err(SessionFailure::HostInputIneligible);
        }
        let ack = {
            let mut state = (self.lock)();
            fence.check(None)?;
            if state.has_debt() {
                return Err(SessionFailure::ShiftTapIncomplete);
            }
            let now = self.runtime.now_ms()?;
            let HostAction::Acquire(pending) =
                state.authority.receive(self.token, &header, message, now)?
            else {
                return Err(SessionFailure::ShiftTapProtocol);
            };
            let ack = state.authority.grant(pending, now)?;
            self.runtime.renew_at(now)?;
            ack
        };
        let Control::AcquireAck { lease_id, .. } = ack else {
            unreachable!("grant produces ACK");
        };
        self.runtime
            .status
            .send_modify(|status| status.lease_id = Some(lease_id));
        let lease = self.runtime.deadline.expect("one granted lease");
        let cutoff = fence.stop.min(lease);
        let mut guard = HostInputGuard::new(|| eligible(cutoff));
        // Reuse the guarded ACK reservation, per-write deadline, and commit
        // fence. A peer with already observable pre-ACK bytes is out of order.
        let mut early = [0];
        tokio::select! {
            biased;
            result = poll_fn(|cx| {
                fence.check(Some(cutoff))?;
                read.poll_trial_read(cx, &mut early).map(|result| match result? {
                    0 => Err(SessionFailure::EndOfControl),
                    _ => Err(SessionFailure::ShiftTapProtocol),
                })
            }) => return result,
            result = send_tap_ack(self.runtime, header.generation, ack, &mut guard, &fence, cutoff, |cx, bytes| write.poll_trial_write(cx, bytes)) => result?,
        }
        // The selected writer completed with its original final guard. This
        // is local acceptance, not peer receipt or permission to insert input.
        if let Some(trace) = trace {
            *trace = ShiftTapHostAcquire::AckWriteComplete;
        }
        let (header, message) = read_frame(read, cutoff).await?;
        if header.generation != INITIAL_GENERATION
            || header.sequence != 1
            || !matches!(
                message,
                Control::Key {
                    key: SHIFT,
                    pressed: true,
                    ..
                }
            )
        {
            return Err(SessionFailure::ShiftTapProtocol);
        }
        {
            let mut state = (self.lock)();
            fence.check(Some(cutoff))?;
            // Verify current exact admission, generation, lease and sequence.
            // Deliberately do not use the core's held-Down completion: this is
            // one local batch, with no release authority, retry, or debt drain.
            match state
                .authority
                .receive(self.token, &header, message, self.runtime.now_ms()?)?
            {
                HostAction::Input(permit)
                    if permit.event() == InputEvent::Down(HeldInput::Key(SHIFT)) => {}
                _ => return Err(SessionFailure::ShiftTapProtocol),
            }
        }
        // Sole owner; no command or successor can race this authority. Native
        // preflight can dispatch/latch a veto, so recheck close/time after it.
        fence.check(Some(cutoff))?;
        let approved = guard.sample();
        fence.check(Some(cutoff))?;
        approved?;
        // No callback can obtain settlement or extend either original bound.
        // Propagate a terminal captured at insertion admission without resampling.
        if !tap(cutoff, &|| fence.check(Some(lease)))? {
            return Err(SessionFailure::ShiftTapIncomplete);
        }
        fence.check(Some(cutoff))
    }
}

async fn send_tap_ack(
    runtime: &mut HostRuntime,
    generation: u64,
    ack: Control,
    guard: &mut HostInputGuard<impl FnMut() -> bool>,
    fence: &Fence<impl Fn() -> Result<(), SessionFailure>, impl Fn() -> bool>,
    cutoff: Instant,
    write: impl FnMut(&mut Context<'_>, &[u8]) -> Poll<Result<usize, quinn::WriteError>>,
) -> Result<(), SessionFailure> {
    // The existing writer invokes the trial fence before reservation, at each
    // sub-write and at completion, even when a new desktop sample isn't due.
    let result = runtime
        .send_control(
            generation,
            ack,
            Some(guard),
            Some(|_| fence.check(Some(cutoff)).map(|()| None)),
            write,
            |_| Err(SessionFailure::ShiftTapIncomplete),
        )
        .await?;
    if result.is_some() {
        return Err(SessionFailure::ShiftTapIncomplete);
    }
    Ok(())
}

fn poll_host_frame(
    cursor: &mut ControlRead,
    cx: &mut Context<'_>,
    poll_read: impl FnMut(&mut Context<'_>, &mut [u8]) -> Poll<Result<usize, quinn::ReadError>>,
    observe: impl Fn() -> Result<(), SessionFailure>,
) -> Poll<Result<(Header, Control), SessionFailure>> {
    cursor.poll_observing_close(cx, poll_read, observe)
}

fn read_trial(
    read: &mut impl TrialRead,
    cx: &mut Context<'_>,
    bytes: &mut [u8],
) -> Poll<Result<usize, quinn::ReadError>> {
    read.poll_trial_read(cx, bytes)
}

pub(super) struct ClientTurn {
    peer: SocketAddrV4,
    phase: u8,
}

impl ClientTurn {
    pub(super) fn new(peer: SocketAddrV4) -> Self {
        Self { peer, phase: 0 }
    }
    pub(super) fn take_acquire(&mut self, peer: SocketAddr) -> Result<(), SessionFailure> {
        self.take(0, peer)
    }
    pub(super) fn take_down(
        &mut self,
        pressed: bool,
        peer: SocketAddr,
    ) -> Result<(), SessionFailure> {
        if !pressed {
            return Err(SessionFailure::ShiftTapProtocol);
        }
        self.take(1, peer)
    }
    fn take(&mut self, phase: u8, peer: SocketAddr) -> Result<(), SessionFailure> {
        if self.phase != phase || peer != SocketAddr::V4(self.peer) {
            return Err(SessionFailure::ShiftTapProtocol);
        }
        self.phase += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        collections::VecDeque,
        rc::Rc,
        task::Waker,
    };

    #[derive(Default)]
    struct Wire {
        bytes: RefCell<VecDeque<u8>>,
        wake: RefCell<Option<Waker>>,
        written: Cell<usize>,
    }

    impl TrialRead for &Wire {
        fn poll_trial_read(
            &mut self,
            cx: &mut Context<'_>,
            output: &mut [u8],
        ) -> Poll<Result<usize, quinn::ReadError>> {
            let mut queue = self.bytes.borrow_mut();
            if queue.is_empty() {
                self.wake.replace(Some(cx.waker().clone()));
                return Poll::Pending;
            }
            let count = queue.len().min(output.len()).min(3);
            for b in &mut output[..count] {
                *b = queue.pop_front().unwrap();
            }
            Poll::Ready(Ok(count))
        }
    }

    impl TrialWrite for &Wire {
        fn poll_trial_write(
            &mut self,
            _: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<Result<usize, quinn::WriteError>> {
            let count = bytes.len().min(7);
            self.push(&bytes[..count]);
            Poll::Ready(Ok(count))
        }
    }

    impl Wire {
        fn push(&self, bytes: &[u8]) {
            self.bytes.borrow_mut().extend(bytes);
            self.written.set(self.written.get() + bytes.len());
            if let Some(waker) = self.wake.take() {
                waker.wake();
            }
        }
    }

    struct LocalAuthority(Mutex<HostState>);
    impl HostOpeningState for LocalAuthority {
        fn state(&self) -> MutexGuard<'_, HostState> {
            self.0.lock().unwrap()
        }
    }

    struct LocalLink;
    impl HostOpeningLink for LocalLink {
        fn close_reason(&self) -> Option<ConnectionError> {
            None
        }
        fn close(&self, _: quinn::VarInt, _: &[u8]) {}
    }

    const HOST: InstanceId = [1; 16];
    const MAC: InstanceId = [2; 16];
    const SESSION: SessionId = [3; 16];

    fn fixture() -> (LocalAuthority, SessionToken, HostRuntime, ClientSession) {
        let open = ClientOpening::new(MAC, HOST, CAP_INPUT).unwrap();
        let mut state = HostState::new(HostSession::new(HOST, MAC, CAP_INPUT).unwrap());
        let frame = EncodedControl::new(OPEN_GENERATION, HANDSHAKE_SEQUENCE, open.open()).unwrap();
        let admission = state
            .admit(
                &Header::decode(&frame.as_slice()[..HEADER_LEN]).unwrap(),
                open.open(),
                || Ok(SESSION),
            )
            .unwrap();
        let info = state.authority.info(admission.token).unwrap();
        let frame =
            EncodedControl::new(INITIAL_GENERATION, HANDSHAKE_SEQUENCE, admission.welcome).unwrap();
        let client = open
            .accept(
                &Header::decode(&frame.as_slice()[..HEADER_LEN]).unwrap(),
                admission.welcome,
            )
            .unwrap();
        let status = watch::channel(HostStatus {
            info,
            lease_id: None,
            heartbeats: 0,
            last_ignored: None,
        })
        .0;
        (
            LocalAuthority(Mutex::new(state)),
            admission.token,
            HostRuntime {
                status,
                clock: Instant::now(),
                deadline: None,
                sequence: SendSequence::new(1),
            },
            client,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn paired_host_acquire_receipt_distinguishes_validation_and_ack_completion() {
        use ShiftTapHostAcquire::*;

        struct AckSink<'a> {
            case: &'a str,
            writes: usize,
            wire: &'a Wire,
            lease_end: Instant,
        }
        impl TrialWrite for AckSink<'_> {
            fn poll_trial_write(
                &mut self,
                _: &mut Context<'_>,
                bytes: &[u8],
            ) -> Poll<Result<usize, quinn::WriteError>> {
                self.writes += 1;
                match self.case {
                    "pending" => return Poll::Pending,
                    "partial" if self.writes == 1 => {
                        self.wire.push(&bytes[..1]);
                        return Poll::Ready(Ok(1));
                    }
                    "partial" => return Poll::Pending,
                    "error" => return Poll::Ready(Err(quinn::WriteError::ClosedStream)),
                    "late" => clock_step(self.lease_end - Instant::now()),
                    _ => (),
                }
                self.wire.push(bytes);
                Poll::Ready(Ok(bytes.len()))
            }
        }

        let mut missed = Vec::new();
        for (case, wanted) in [
            ("foreign", NotObserved),
            ("pending", RequestValidated),
            ("partial", RequestValidated),
            ("error", RequestValidated),
            ("late", RequestValidated),
            ("complete", AckWriteComplete),
        ] {
            let (state, token, mut runtime, _) = fixture();
            let source = Wire::default();
            let session = if case == "foreign" { [4; 16] } else { SESSION };
            let frame = EncodedControl::new(
                INITIAL_GENERATION,
                0,
                Control::Acquire {
                    request_id: 1,
                    session,
                },
            )
            .unwrap();
            source.push(frame.as_slice());
            let ack = Wire::default();
            let mut sink = AckSink {
                case,
                writes: 0,
                wire: &ack,
                lease_end: Instant::now() + Duration::from_millis(LEASE_TIMEOUT_MS),
            };
            let mut reader = &source;
            let mut progress = NotObserved;
            let start = Instant::now();
            let samples = Cell::new(0);
            {
                let driver = Driver {
                    runtime: &mut runtime,
                    lock: || state.state(),
                    token,
                    acquire_trace: Some(&mut progress),
                };
                let mut work = std::pin::pin!(driver.drive(
                    &mut reader,
                    &mut sink,
                    Fence {
                        stop: start + IO_LIMIT,
                        observe: || Ok(()),
                        ineligible: || false
                    },
                    |_| {
                        samples.set(samples.get() + 1);
                        true
                    },
                    |_, _| panic!("no tap frame")
                ));
                let first = work.as_mut().poll(&mut Context::from_waker(Waker::noop()));
                assert!(
                    match case {
                        "pending" | "partial" | "complete" => first.is_pending(),
                        "foreign" => matches!(
                            first,
                            Poll::Ready(Err(SessionFailure::Authority(SessionError::WrongSession)))
                        ),
                        "error" => matches!(
                            first,
                            Poll::Ready(Err(SessionFailure::Write(
                                quinn::WriteError::ClosedStream
                            )))
                        ),
                        "late" => matches!(first, Poll::Ready(Err(SessionFailure::Timeout))),
                        _ => unreachable!(),
                    },
                    "{case}: {first:?}"
                );
            }
            assert_eq!(samples.get(), if case == "foreign" { 0 } else { 2 });
            let expected_ack = EncodedControl::new(
                INITIAL_GENERATION,
                1,
                Control::AcquireAck {
                    session: SESSION,
                    request_id: 1,
                    lease_id: 1,
                },
            )
            .unwrap();
            assert_eq!(
                ack.written.get(),
                match case {
                    "partial" => 1,
                    "late" | "complete" => expected_ack.as_slice().len(),
                    _ => 0,
                }
            );
            assert_eq!(
                sink.writes,
                match case {
                    "partial" => 2,
                    "foreign" => 0,
                    _ => 1,
                }
            );
            if progress != wanted {
                missed.push((case, progress, wanted));
            }
        }
        assert!(
            missed.is_empty(),
            "missing Acquire/ACK milestones: {missed:?}"
        );
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Case {
        Quiet,
        LostAtTap,
        CloseAtTap,
        DuringFinalLoss,
        DuringFinalStop,
        DuringFinalClose,
        DuringFinalLease,
        DuringFinalOwner,
        Missing,
        Unarmed,
        Early,
        WrongGeneration,
        BadLease,
        ForeignToken,
        Up,
        WrongKey,
        Heartbeat,
        SecondAcquire,
        Release,
        Duplicate,
        Refused,
    }

    async fn exercise(case: Case) -> (Result<(), SessionFailure>, usize, usize, bool) {
        let (state, token, mut runtime, mut client) = fixture();
        let actual = if case == Case::ForeignToken {
            // Same wire session, different admission on the exact arbiter.
            let mut state = state.state();
            state.disconnect_owner(token);
            let opening = ClientOpening::new(MAC, HOST, CAP_INPUT).unwrap();
            let open = opening.open();
            let frame = EncodedControl::new(OPEN_GENERATION, HANDSHAKE_SEQUENCE, open).unwrap();
            let current = state
                .admit(
                    &Header::decode(&frame.as_slice()[..HEADER_LEN]).unwrap(),
                    open,
                    || Ok(SESSION),
                )
                .unwrap()
                .token;
            assert_ne!(token, current);
            current
        } else {
            token
        };
        let mut owner = HostOwner {
            listener: &state,
            link: Link(LocalLink),
            token: Some(actual),
        };
        let to_host = Wire::default();
        let to_client = Wire::default();
        let samples = Cell::new(0);
        let effect_calls = Cell::new(0);
        let lost = Cell::new(false);
        let stop = Instant::now()
            + Duration::from_secs(if case == Case::DuringFinalLease {
                20
            } else {
                2
            });
        let peer: SocketAddrV4 = "192.168.3.2:4001".parse().unwrap();
        let mut turn = ClientTurn::new(peer);
        let mut sequence = SendSequence::new(0);
        let mut controls = Some(ClientControl {
            send: &to_host,
            receive: &to_client,
            read: ControlRead::new(ControlIdle::ShiftTap),
        });
        let interrupted = Rc::new(Cell::new(false));
        let client_side = async {
            let frame = |message, generation, sequence| {
                let frame = EncodedControl::new(generation, sequence, message).unwrap();
                to_host.push(frame.as_slice());
            };
            let down = Control::Key {
                session: SESSION,
                lease_id: 1,
                key: SHIFT,
                pressed: true,
            };
            if case == Case::Unarmed {
                frame(down, INITIAL_GENERATION, 0);
                return;
            }
            if case == Case::Early {
                frame(
                    Control::Acquire {
                        session: SESSION,
                        request_id: 1,
                    },
                    INITIAL_GENERATION,
                    0,
                );
                frame(down, INITIAL_GENERATION, 1);
                return;
            }
            turn.take_acquire(peer.into()).unwrap();
            let acquire = ClientShiftControl {
                core: &mut client,
                streams: &mut controls,
                sequence: &mut sequence,
            }
            .acquire(
                ShiftCutoff::from_anchor(Instant::now(), Some(stop)),
                Instant::now,
                None,
                |control| {
                    interrupted.set(true);
                    control.take();
                },
                |_| panic!("generation change"),
            );
            let Ok(lease) = acquire.await else {
                return;
            };
            let id = lease.lease_id();
            let key = |lease_id, key, pressed| Control::Key {
                session: SESSION,
                lease_id,
                key,
                pressed,
            };
            let special = match case {
                Case::Missing => return,
                Case::WrongGeneration => {
                    frame(down, 2, 1);
                    return;
                }
                Case::BadLease => Some(key(id + 1, SHIFT, true)),
                Case::Up => Some(key(id, SHIFT, false)),
                Case::WrongKey => Some(key(
                    id,
                    Key {
                        scan: SHIFT.scan,
                        extended: true,
                    },
                    true,
                )),
                Case::Heartbeat => Some(Control::Heartbeat {
                    session: SESSION,
                    lease_id: id,
                }),
                Case::SecondAcquire => Some(Control::Acquire {
                    session: SESSION,
                    request_id: 2,
                }),
                Case::Release => Some(Control::Release {
                    session: SESSION,
                    lease_id: id,
                }),
                _ => None,
            };
            if let Some(message) = special {
                frame(message, INITIAL_GENERATION, 1);
                return;
            }
            turn.take_down(true, peer.into()).unwrap();
            ClientShiftControl {
                core: &mut client,
                streams: &mut controls,
                sequence: &mut sequence,
            }
            .write(
                &lease,
                true,
                || true,
                Instant::now,
                |control| {
                    interrupted.set(true);
                    control.take();
                },
            )
            .await
            .unwrap();
            if case == Case::Duplicate {
                frame(down, INITIAL_GENERATION, 2);
            }
        };
        let mut reader = &to_host;
        let mut writer = &to_client;
        let driver = Driver {
            runtime: &mut runtime,
            token,
            lock: || owner.listener.state(),
            acquire_trace: None,
        }
        .drive(
            &mut reader,
            &mut writer,
            Fence {
                stop,
                ineligible: || lost.get() && case == Case::DuringFinalLoss,
                observe: || match (lost.get(), case) {
                    (true, Case::CloseAtTap | Case::DuringFinalClose) => {
                        Err(ConnectionError::LocallyClosed.into())
                    }
                    (true, Case::DuringFinalStop) => Err(SessionFailure::ShiftTapIncomplete),
                    (true, Case::LostAtTap) => Err(SessionFailure::HostInputIneligible),
                    _ => Ok(()),
                },
            },
            |_| {
                samples.set(samples.get() + 1);
                if samples.get() == 3 && matches!(case, Case::LostAtTap | Case::CloseAtTap) {
                    lost.set(true);
                }
                true
            },
            |cutoff, final_check| {
                assert_eq!(samples.get(), 3);
                assert!(Instant::now() < cutoff);
                // No session lock is held across the network-free callback.
                assert!(state.0.try_lock().is_ok());
                if matches!(
                    case,
                    Case::DuringFinalLoss | Case::DuringFinalStop | Case::DuringFinalClose
                ) {
                    lost.set(true);
                }
                if matches!(case, Case::DuringFinalLease | Case::DuringFinalOwner) {
                    clock_step(cutoff - Instant::now());
                    assert_eq!(cutoff, Instant::now());
                }
                final_check()?;
                effect_calls.set(effect_calls.get() + 1);
                Ok(case != Case::Refused)
            },
        );
        let (result, _) = tokio::join!(driver, async {
            // The producer can remain pending if the host vetoes before ACK;
            // endpoint retirement is modeled by this bounded original cutoff.
            timeout_at(stop, client_side).await
        });
        assert!(!is_retired(&state.state(), actual));
        owner.release(); // real HostOwner retirement path, link effect doubled
        assert!(is_retired(&state.state(), actual));
        (
            result,
            effect_calls.get(),
            samples.get(),
            to_client.written.get() != 0,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn tap_real_framed_producer_and_consumer_never_admit_more_than_one() {
        for case in [Case::Quiet, Case::Duplicate, Case::Refused] {
            let (result, calls, samples, ack) = exercise(case).await;
            assert_eq!(
                result.is_ok(),
                case != Case::Refused,
                "{case:?}: {result:?}"
            );
            assert_eq!((calls, samples, ack), (1, 3, true), "{case:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn tap_rejects_unarmed_expired_foreign_reentrant_close_and_non_down_controls() {
        for case in [
            Case::LostAtTap,
            Case::CloseAtTap,
            Case::Missing,
            Case::Unarmed,
            Case::Early,
            Case::WrongGeneration,
            Case::BadLease,
            Case::ForeignToken,
            Case::Up,
            Case::WrongKey,
            Case::Heartbeat,
            Case::SecondAcquire,
            Case::Release,
        ] {
            let (result, calls, samples, ack) = exercise(case).await;
            assert!(result.is_err(), "{case:?}");
            assert_eq!(calls, 0, "{case:?}");
            if matches!(case, Case::Unarmed | Case::ForeignToken) {
                assert_eq!(samples, 0);
            }
            assert_eq!(
                ack,
                !matches!(case, Case::Unarmed | Case::Early | Case::ForeignToken),
                "{case:?}"
            );
            if case == Case::Missing {
                assert!(matches!(result, Err(SessionFailure::Timeout)));
            }
            if case == Case::CloseAtTap {
                assert!(matches!(
                    result,
                    Err(SessionFailure::Connection(ConnectionError::LocallyClosed))
                ));
            }
        }
    }

    fn clock_step(delta: Duration) {
        let mut advance = std::pin::pin!(tokio::time::advance(delta));
        assert!(
            advance
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn tap_repair_final_transport_fence_prevents_insertion() {
        let mut violations = Vec::new();
        for case in [
            Case::Quiet,
            Case::Refused,
            Case::DuringFinalLoss,
            Case::DuringFinalStop,
            Case::DuringFinalClose,
            Case::DuringFinalLease,
            Case::DuringFinalOwner,
        ] {
            let (result, inserts, samples, ack) = exercise(case).await;
            assert_eq!(samples, 3);
            assert!(ack);
            let typed = match case {
                Case::Quiet => result.is_ok(),
                Case::Refused | Case::DuringFinalStop => {
                    matches!(result, Err(SessionFailure::ShiftTapIncomplete))
                }
                Case::DuringFinalLoss => matches!(result, Err(SessionFailure::HostInputIneligible)),
                Case::DuringFinalClose => matches!(
                    result,
                    Err(SessionFailure::Connection(ConnectionError::LocallyClosed))
                ),
                Case::DuringFinalLease | Case::DuringFinalOwner => {
                    matches!(result, Err(SessionFailure::Timeout))
                }
                _ => unreachable!(),
            };
            if !typed || inserts != usize::from(matches!(case, Case::Quiet | Case::Refused)) {
                violations.push((case, result, inserts));
            }
        }
        assert!(
            violations.is_empty(),
            "late insertion or changed cause: {violations:?}"
        );
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum AckRace {
        Clear,
        Reserve,
        Sample,
        Prefix,
        Pending,
        Ready,
        Error,
        Stop,
        Close,
    }

    #[tokio::test(start_paused = true)]
    async fn tap_repair_ack_veto_runs_without_waiting_for_desktop_cadence() {
        let mut violations = Vec::new();
        for race in [
            AckRace::Clear,
            AckRace::Reserve,
            AckRace::Sample,
            AckRace::Prefix,
            AckRace::Pending,
            AckRace::Ready,
            AckRace::Error,
            AckRace::Stop,
            AckRace::Close,
        ] {
            let (state, token, mut runtime, mut client) = fixture();
            let acquire = client.enter_focus().unwrap();
            let msg = EncodedControl::new(INITIAL_GENERATION, 0, acquire).unwrap();
            let header = Header::decode(&msg.as_slice()[..HEADER_LEN]).unwrap();
            let mut state = state.state();
            let HostAction::Acquire(pending) =
                state.authority.receive(token, &header, acquire, 0).unwrap()
            else {
                panic!("real grant")
            };
            let ack = state.authority.grant(pending, 0).unwrap();
            let Control::AcquireAck { lease_id, .. } = ack else {
                unreachable!()
            };
            runtime.status.send_modify(|s| s.lease_id = Some(lease_id));
            runtime.renew_at(0).unwrap();
            let cutoff = runtime.deadline.unwrap();
            let start = Instant::now();
            let sticky = Cell::new(race == AckRace::Reserve);
            let samples = Cell::new(0);
            let writes = Cell::new(0);
            let mut guard = HostInputGuard::new(|| {
                samples.set(samples.get() + 1);
                if race == AckRace::Sample {
                    sticky.set(true);
                }
                true // expensive/native positive vote can race a sticky loss
            });
            let fence = Fence {
                stop: cutoff + IO_LIMIT,
                ineligible: || sticky.get(),
                observe: || match (sticky.get(), race) {
                    (true, AckRace::Close) => Err(ConnectionError::LocallyClosed.into()),
                    (true, AckRace::Stop) => Err(SessionFailure::ShiftTapIncomplete),
                    _ => Ok(()),
                },
            };
            let mut send = std::pin::pin!(send_tap_ack(
                &mut runtime,
                INITIAL_GENERATION,
                ack,
                &mut guard,
                &fence,
                cutoff,
                |_, bytes| {
                    writes.set(writes.get() + 1);
                    if writes.get() != 1 {
                        return Poll::Ready(Ok(bytes.len()));
                    }
                    if race != AckRace::Clear {
                        sticky.set(true);
                    }
                    match race {
                        AckRace::Prefix => Poll::Ready(Ok(1)),
                        AckRace::Pending | AckRace::Stop | AckRace::Close => Poll::Pending,
                        AckRace::Error => Poll::Ready(Err(quinn::WriteError::ClosedStream)),
                        _ => Poll::Ready(Ok(bytes.len())),
                    }
                }
            ));
            let mut cx = Context::from_waker(Waker::noop());
            let mut result = send.as_mut().poll(&mut cx);
            if result.is_pending() {
                result = send.as_mut().poll(&mut cx);
            }
            assert!(Instant::now() < start + HOST_INPUT_SAMPLE_INTERVAL);
            assert!(samples.get() <= 1, "unexpected expensive resample");
            let typed = match race {
                AckRace::Clear => matches!(result, Poll::Ready(Ok(()))),
                AckRace::Error => matches!(
                    result,
                    Poll::Ready(Err(SessionFailure::Write(quinn::WriteError::ClosedStream)))
                ),
                AckRace::Stop => {
                    matches!(result, Poll::Ready(Err(SessionFailure::ShiftTapIncomplete)))
                }
                AckRace::Close => matches!(
                    result,
                    Poll::Ready(Err(SessionFailure::Connection(
                        ConnectionError::LocallyClosed
                    )))
                ),
                _ => matches!(
                    result,
                    Poll::Ready(Err(SessionFailure::HostInputIneligible))
                ),
            };
            let expected = usize::from(!matches!(race, AckRace::Reserve | AckRace::Sample));
            if !typed || writes.get() != expected {
                violations.push((race, result, writes.get()));
            }
        }
        assert!(
            violations.is_empty(),
            "stale ACK boundary accepted: {violations:?}"
        );
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum ReadRace {
        OpenLate,
        CloseLate,
        Near,
        Eof,
        Error,
        Framing,
    }

    #[tokio::test(start_paused = true)]
    async fn tap_repair_host_cursor_fences_each_open_observation_at_tail_cutoff() {
        let mut violations = Vec::new();
        for in_one_poll in [false, true] {
            for race in [
                ReadRace::OpenLate,
                ReadRace::CloseLate,
                ReadRace::Near,
                ReadRace::Eof,
                ReadRace::Error,
                ReadRace::Framing,
            ] {
                let mut cursor = ControlRead::new(ControlIdle::ShiftTap);
                let head = Instant::now();
                let deadline = head + IO_LIMIT;
                let stop = deadline + IO_LIMIT;
                let lease = stop + IO_LIMIT;
                let control = Control::Acquire {
                    session: SESSION,
                    request_id: 1,
                };
                let wire = EncodedControl::new(INITIAL_GENERATION, 0, control).unwrap();
                let mut bytes = wire.as_slice().to_vec();
                if race == ReadRace::Framing {
                    bytes[2] ^= 0xff;
                } // in-process parser error only
                let mut remaining = bytes.as_slice();
                let mut cx = Context::from_waker(Waker::noop());
                let chunk = |bytes: &mut &[u8], output: &mut [u8]| {
                    let n = output.len().min(bytes.len());
                    output[..n].copy_from_slice(&bytes[..n]);
                    *bytes = &bytes[n..];
                    Poll::Ready(Ok(n))
                };
                let reads = Cell::new(0);
                let close = Cell::new(false);
                if !in_one_poll {
                    let mut first = true;
                    assert!(
                        poll_host_frame(
                            &mut cursor,
                            &mut cx,
                            |_, out| {
                                if std::mem::take(&mut first) {
                                    chunk(&mut remaining, out)
                                } else {
                                    Poll::Pending
                                }
                            },
                            || Ok(())
                        )
                        .is_pending()
                    );
                    assert_eq!(cursor.used, 1);
                }
                let first_read_in_this_poll = Cell::new(in_one_poll);
                // On an in-flight poll the very first open observation may be
                // at entry or at the subread; use an observation after entry
                // only when the boundary first obtains actual cursor progress.
                let observe_once = Cell::new(false);
                let observe_entry = Cell::new(true);
                let result = poll_host_frame(
                    &mut cursor,
                    &mut cx,
                    |_, out| {
                        if first_read_in_this_poll.replace(false) {
                            return chunk(&mut remaining, out);
                        }
                        reads.set(reads.get() + 1);
                        if matches!(race, ReadRace::Eof | ReadRace::Error)
                            || race == ReadRace::Framing && remaining.len() == bytes.len() - 1
                        {
                            close.set(true);
                        }
                        match race {
                            ReadRace::Eof => Poll::Ready(Ok(0)),
                            ReadRace::Error | ReadRace::OpenLate | ReadRace::CloseLate => {
                                Poll::Ready(Err(quinn::ReadError::ClosedStream))
                            }
                            _ => chunk(&mut remaining, out),
                        }
                    },
                    || {
                        if !observe_entry.replace(false)
                            && !first_read_in_this_poll.get()
                            && !observe_once.replace(true)
                            && matches!(
                                race,
                                ReadRace::OpenLate | ReadRace::CloseLate | ReadRace::Near
                            )
                        {
                            let near = Duration::from_nanos(u64::from(race == ReadRace::Near));
                            clock_step(deadline - near - Instant::now());
                            if race == ReadRace::CloseLate {
                                close.set(true);
                            }
                        }
                        if close.get() {
                            return Err(ConnectionError::LocallyClosed.into());
                        }
                        assert!(Instant::now() < stop.min(lease));
                        Ok(())
                    },
                );
                let typed = match race {
                    ReadRace::OpenLate => {
                        matches!(result, Poll::Ready(Err(SessionFailure::Timeout)))
                    }
                    ReadRace::CloseLate => matches!(
                        result,
                        Poll::Ready(Err(SessionFailure::Connection(
                            ConnectionError::LocallyClosed
                        )))
                    ),
                    ReadRace::Near => matches!(result, Poll::Ready(Ok((_, got))) if got == control),
                    ReadRace::Eof => {
                        matches!(result, Poll::Ready(Err(SessionFailure::EndOfControl)))
                    }
                    ReadRace::Error => matches!(
                        result,
                        Poll::Ready(Err(SessionFailure::Read(quinn::ReadError::ClosedStream)))
                    ),
                    ReadRace::Framing => {
                        matches!(result, Poll::Ready(Err(SessionFailure::Wire(_))))
                    }
                };
                if !typed
                    || (reads.get() == 0)
                        != matches!(race, ReadRace::OpenLate | ReadRace::CloseLate)
                {
                    violations.push((in_one_poll, race, result, reads.get()));
                }
            }
        }
        assert!(
            violations.is_empty(),
            "late host cursor read or wrong terminal: {violations:?}"
        );
    }

    #[test]
    fn tap_literal_source_socket_and_client_phase_are_exact() {
        let address = |s: &str| s.parse::<SocketAddrV4>().unwrap();
        let host = address("192.168.3.2:4001");
        let client = address("192.168.3.3:4002");
        assert!(ShiftTapPair::new(host, client).is_ok());
        for wrong in [
            "192.168.3.2:4002",
            "192.168.3.3:0",
            "127.0.0.1:4002",
            "0.0.0.0:4002",
            "172.32.0.1:4002",
        ] {
            assert!(ShiftTapPair::new(host, address(wrong)).is_err(), "{wrong}");
        }
        let mut route = ClientTurn::new(host);
        let other_port = address("192.168.3.2:4002");
        assert!(route.take_down(true, host.into()).is_err());
        assert!(route.take_acquire(other_port.into()).is_err());
        route.take_acquire(host.into()).unwrap();
        assert!(route.take_acquire(host.into()).is_err());
        assert!(route.take_down(false, host.into()).is_err());
        assert!(route.take_down(true, other_port.into()).is_err());
        route.take_down(true, host.into()).unwrap();
        assert!(route.take_down(true, host.into()).is_err());
    }
}
