//! Post-authentication application seam only: no Quinn handshake, sockets,
//! native work, authenticated receipt, or guest-containment claim.
use super::*;
use std::cell::{Cell, RefCell};

impl HostOpeningState for Mutex<HostState> {
    fn state(&self) -> MutexGuard<'_, HostState> {
        self.lock().unwrap()
    }
}

#[derive(Default)]
pub(super) struct RecordingLink {
    closed: Cell<bool>,
    pub(super) endings: Cell<usize>,
}
impl HostOpeningLink for &RecordingLink {
    fn close_reason(&self) -> Option<ConnectionError> {
        self.closed.get().then_some(ConnectionError::LocallyClosed)
    }
    fn close(&self, code: quinn::VarInt, reason: &[u8]) {
        assert_eq!(code.into_inner(), u64::from(NORMAL_CLOSE));
        assert_eq!(reason, b"session ended");
        self.endings.set(self.endings.get() + 1);
    }
}

fn state() -> Mutex<HostState> {
    Mutex::new(HostState::new(
        HostSession::new([1; 16], [2; 16], CAP_VIDEO).unwrap(),
    ))
}
fn opening() -> (Header, Control) {
    let open = Control::Open {
        version: union_core::PROTOCOL_VERSION,
        instance: [2; 16],
        capabilities: CAP_VIDEO | CAP_INPUT,
    };
    let mut body = [0; MAX_CONTROL_BODY];
    let len = encode_control(&open, &mut body).unwrap().len();
    (
        Header::new(
            Kind::Control,
            OPEN_GENERATION,
            HANDSHAKE_SEQUENCE,
            len as u32,
        )
        .unwrap(),
        open,
    )
}
pub(super) fn owner<'a>(
    state: &'a Mutex<HostState>,
    link: &'a RecordingLink,
) -> HostOwner<'a, Mutex<HostState>, &'a RecordingLink> {
    HostOwner {
        listener: state,
        link: Link(link),
        token: None,
    }
}
pub(super) fn fresh() -> Result<SessionId, SessionFailure> {
    Ok([3; 16])
}
fn retired(state: &Mutex<HostState>, token: SessionToken) {
    assert_eq!(
        state.lock().unwrap().authority.info(token),
        Err(SessionError::InvalidToken)
    );
    let (header, open) = opening();
    let admission = state.lock().unwrap().admit(&header, open, fresh).unwrap();
    assert_ne!(
        admission.token, token,
        "original token must not revive even with the same wire ID"
    );
    state.lock().unwrap().disconnect_owner(admission.token);
}

#[tokio::test]
async fn post_auth_opening_success_welcomes_once_and_owns_exact_scope() {
    let state = state();
    let link = RecordingLink::default();
    let mut owner = owner(&state, &link);
    let (header, open) = opening();
    let frames = RefCell::new(Vec::new());
    let info = owner
        .finish_opening(&header, open, fresh, async |frame: EncodedControl| {
            frames.borrow_mut().push(frame.as_slice().to_vec());
            Ok(())
        })
        .await
        .unwrap();
    let token = owner.token();
    assert_eq!(
        info,
        SessionInfo {
            session: [3; 16],
            generation: INITIAL_GENERATION,
            capabilities: CAP_VIDEO
        }
    );
    assert_eq!(state.lock().unwrap().authority.info(token).unwrap(), info);
    let frames = frames.borrow();
    assert_eq!(frames.len(), 1);
    let received = Header::decode(&frames[0][..HEADER_LEN]).unwrap();
    assert_eq!(
        (received.generation, received.sequence),
        (info.generation, HANDSHAKE_SEQUENCE)
    );
    assert_eq!(
        decode_control(&received, &frames[0][HEADER_LEN..]).unwrap(),
        Control::Welcome {
            version: union_core::PROTOCOL_VERSION,
            instance: [1; 16],
            session: info.session,
            capabilities: CAP_VIDEO,
        }
    );
    drop(owner);
    assert_eq!(link.endings.get(), 2);
    retired(&state, token);
}

async fn rejected(state: &Mutex<HostState>, header: Header, open: Control, expected: Reject) {
    let link = RecordingLink::default();
    let mut owner = owner(state, &link);
    let result = owner
        .finish_opening(&header, open, fresh, async |_| {
            panic!("rejection must not offer Welcome or reach session initialization");
        })
        .await;
    assert!(matches!(result, Err(SessionFailure::Rejected(reason)) if reason == expected));
    assert!(owner.token.is_none());
    drop(owner);
    assert_eq!(link.endings.get(), 2);
}
#[tokio::test]
async fn post_auth_opening_wrong_instance_never_welcomes() {
    let state = state();
    let (header, _) = opening();
    rejected(
        &state,
        header,
        Control::Open {
            version: union_core::PROTOCOL_VERSION,
            instance: [9; 16],
            capabilities: CAP_VIDEO,
        },
        Reject::Instance,
    )
    .await;
}
#[tokio::test]
async fn post_auth_opening_wrong_version_never_welcomes() {
    let state = state();
    let (mut header, open) = opening();
    header.version = 0;
    rejected(&state, header, open, Reject::Version).await;
    let (header, _) = opening();
    rejected(
        &state,
        header,
        Control::Open {
            version: 0,
            instance: [2; 16],
            capabilities: CAP_VIDEO,
        },
        Reject::Version,
    )
    .await;
}
#[tokio::test]
async fn post_auth_opening_second_owner_preserves_original_authority() {
    let state = state();
    let link = RecordingLink::default();
    let mut original = owner(&state, &link);
    let (header, open) = opening();
    let info = original
        .finish_opening(&header, open, fresh, async |_| Ok(()))
        .await
        .unwrap();
    rejected(&state, header, open, Reject::Busy).await;
    assert_eq!(
        state
            .lock()
            .unwrap()
            .authority
            .info(original.token())
            .unwrap(),
        info
    );
}
#[tokio::test]
async fn post_auth_opening_release_debt_is_conserved_without_welcome() {
    let state = state();
    let debt = HeldInput::Key(Key {
        scan: 0x2a,
        extended: false,
    });
    state.lock().unwrap().cleanup.push(debt);
    let (header, open) = opening();
    rejected(&state, header, open, Reject::Busy).await;
    assert_eq!(state.lock().unwrap().cleanup, vec![debt]);
}
#[tokio::test]
async fn post_auth_opening_failed_welcome_retires_original_admission() {
    let state = state();
    let link = RecordingLink::default();
    let mut owner = owner(&state, &link);
    let (header, open) = opening();
    let result = owner
        .finish_opening(&header, open, fresh, async |_| {
            Err(SessionFailure::EndOfControl)
        })
        .await;
    assert!(matches!(result, Err(SessionFailure::EndOfControl)));
    let token = owner.token();
    drop(owner);
    retired(&state, token);
}
#[tokio::test]
async fn post_auth_opening_pending_welcome_cancellation_retires_original_admission() {
    let state = state();
    let link = RecordingLink::default();
    let (header, open) = opening();
    let mut owner = owner(&state, &link);
    let mut attempt = Box::pin(owner.finish_opening(&header, open, fresh, async |_| {
        // The real admission already exists at the first Welcome poll.
        {
            let mut state = state.lock().unwrap();
            assert!(matches!(
                state.admit(&header, open, fresh),
                Err(SessionFailure::Rejected(Reject::Busy))
            ));
        }
        pending::<Result<(), SessionFailure>>().await
    }));
    poll_fn(|cx| {
        assert!(attempt.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    drop(attempt);
    let token = owner.token();
    assert!(state.lock().unwrap().authority.info(token).is_ok());
    drop(owner);
    assert_eq!(link.endings.get(), 2);
    retired(&state, token);
}
#[tokio::test(start_paused = true)]
async fn post_auth_opening_welcome_deadline_retires_original_admission() {
    let state = state();
    let link = RecordingLink::default();
    let mut owner = owner(&state, &link);
    let (header, open) = opening();
    let polls = Cell::new(0);
    let result = timeout(
        IO_LIMIT,
        owner.finish_opening(&header, open, fresh, async |_| {
            polls.set(polls.get() + 1);
            pending::<Result<(), SessionFailure>>().await
        }),
    )
    .await;
    assert!(result.is_err());
    assert_eq!(polls.get(), 1);
    let token = owner.token();
    drop(owner);
    retired(&state, token);
}

#[tokio::test]
async fn post_auth_opening_observed_close_after_welcome_cannot_succeed() {
    let state = state();
    let link = RecordingLink::default();
    let mut owner = owner(&state, &link);
    let (header, open) = opening();
    let writes = Cell::new(0);
    let result = owner
        .finish_opening(&header, open, fresh, async |_| {
            writes.set(writes.get() + 1);
            link.closed.set(true);
            Ok(())
        })
        .await;
    assert!(matches!(
        result,
        Err(SessionFailure::Connection(ConnectionError::LocallyClosed))
    ));
    assert_eq!(writes.get(), 1);
    let token = owner.token();
    drop(owner);
    retired(&state, token);
}
