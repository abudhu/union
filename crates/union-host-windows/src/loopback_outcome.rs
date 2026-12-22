//! Portable outcome selection for the joined synthetic loopback workers.
use std::{
    fmt::{self, Display, Write},
    future::{Future, pending},
};
use tokio::sync::watch;

#[derive(Clone, Copy)]
pub(crate) enum WriterStage {
    Publish,
    Finish,
}
impl WriterStage {
    fn name(self) -> &'static str {
        match self {
            Self::Publish => "writer publish",
            Self::Finish => "writer FIN",
        }
    }

    pub(crate) fn canceled_by_receiver(self) -> &'static str {
        match self {
            Self::Publish => "writer publish canceled after receiver failure",
            Self::Finish => "writer FIN canceled after receiver failure",
        }
    }
}

pub(crate) enum TransferError<E> {
    Operation(E),
    Handoff(&'static str),
}

pub(crate) enum NativeFailure<E> {
    Producer(E),
    Writer(WriterStage, E),
}
impl<E> From<E> for TransferError<NativeFailure<E>> {
    fn from(error: E) -> Self {
        Self::Operation(NativeFailure::Producer(error))
    }
}

pub(crate) enum NetworkFailure {
    Operation(String),
    Receiver(String),
    Panicked,
}
impl From<String> for TransferError<NetworkFailure> {
    fn from(error: String) -> Self {
        Self::Operation(NetworkFailure::Operation(error))
    }
}
impl Display for NetworkFailure {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Operation(error) => write!(out, "network worker: {error}"),
            Self::Receiver(error) => write!(out, "receiver: {error}"),
            Self::Panicked => out.write_str("loopback worker panicked"),
        }
    }
}

/// Only an explicit failure notification from this receiver cancels a write.
/// Dropping the sender, or a generic transport close, proves no such cause.
pub(crate) async fn before_receiver_failure<T>(
    failed: &mut watch::Receiver<bool>,
    work: impl Future<Output = T>,
) -> Option<T> {
    let signaled = async {
        if failed.wait_for(|&failed| failed).await.is_err() {
            pending::<()>().await;
        }
    };
    tokio::select! {
        biased;
        () = signaled => None,
        result = work => Some(result),
    }
}

pub(crate) fn record_cleanup<E: Display>(
    errors: &mut Vec<String>,
    phase: &str,
    result: Result<(), E>,
) {
    if let Err(error) = result {
        errors.push(format!("{phase}: {error}"));
    }
}

#[derive(Debug)]
pub(crate) struct JoinedFailure<E> {
    pub(crate) original: Option<E>,
    pub(crate) detail: String,
}
impl<E: Display> JoinedFailure<E> {
    fn local(stage: &str, error: E) -> Self {
        Self {
            detail: format!("{stage}: {error}"),
            original: Some(error),
        }
    }

    fn other(error: impl Display) -> Self {
        Self {
            detail: error.to_string(),
            original: None,
        }
    }

    fn with_secondary(mut self, secondary: impl Display) -> Self {
        let _ = write!(self.detail, "; also {secondary} (causal order unverified)");
        self
    }
}

pub(crate) fn joined<T, E: Display>(
    native: Result<(), TransferError<NativeFailure<E>>>,
    network: std::thread::Result<Result<T, TransferError<NetworkFailure>>>,
    network_cleanup: Vec<String>,
    cleanup: &mut Vec<String>,
) -> Result<T, JoinedFailure<E>> {
    let network = network.unwrap_or(Err(TransferError::Operation(NetworkFailure::Panicked)));
    let first_network_cleanup = cleanup.len();
    cleanup.extend(network_cleanup);
    // A canceled handoff is not an independent transfer failure. Preserve
    // both actual operation errors without inferring which one happened first.
    match (native, network, cleanup.get(first_network_cleanup)) {
        (Err(TransferError::Operation(native)), network, _) => {
            let (primary, writer) = match native {
                NativeFailure::Producer(error) => {
                    (JoinedFailure::local("native producer", error), false)
                }
                NativeFailure::Writer(stage, error) => {
                    (JoinedFailure::local(stage.name(), error), true)
                }
            };
            Err(match network {
                Err(TransferError::Operation(error @ NetworkFailure::Receiver(_))) if writer => {
                    JoinedFailure::other(error).with_secondary(primary.detail)
                }
                Err(TransferError::Operation(error)) => primary.with_secondary(error),
                _ => primary,
            })
        }
        (_, Err(TransferError::Operation(error)), _) => Err(JoinedFailure::other(error)),
        (_, _, Some(error)) => Err(JoinedFailure::other(error)),
        (Err(TransferError::Handoff(phase)), _, _) | (_, Err(TransferError::Handoff(phase)), _) => {
            Err(JoinedFailure::other(phase))
        }
        (Ok(()), Ok(received), None) => Ok(received),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    struct NativeError(i32, &'static str);
    impl Display for NativeError {
        fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(out, "{} (code {})", self.1, self.0)
        }
    }
    type Local = Result<(), TransferError<NativeFailure<NativeError>>>;
    type Remote = std::thread::Result<Result<u8, TransferError<NetworkFailure>>>;
    fn receiver(error: &str) -> Remote {
        Ok(Err(TransferError::Operation(NetworkFailure::Receiver(
            error.into(),
        ))))
    }
    fn handoff(phase: &'static str) -> Local {
        Err(TransferError::Handoff(phase))
    }
    fn writer(stage: WriterStage, detail: &'static str) -> Local {
        Err(TransferError::Operation(NativeFailure::Writer(
            stage,
            NativeError(5, detail),
        )))
    }
    fn report(native: Local, network: Remote) -> JoinedFailure<NativeError> {
        joined(native, network, vec![], &mut Vec::new()).unwrap_err()
    }

    #[test]
    fn loopback_outcome_receiver_failure_and_writer_close_are_both_retained() {
        for (stage, tag) in [
            (WriterStage::Publish, "writer publish"),
            (WriterStage::Finish, "writer FIN"),
        ] {
            let failure = report(writer(stage, "closed"), receiver("receive failed"));
            assert!(
                failure.detail.starts_with("receiver: receive failed"),
                "{}",
                failure.detail
            );
            assert!(
                failure.detail.contains(&format!("{tag}: closed (code 5)")),
                "{}",
                failure.detail
            );
            assert!(failure.detail.contains("causal order unverified"));
        }
    }

    #[tokio::test]
    async fn loopback_outcome_receiver_notification_stops_polling_the_owned_write() {
        use std::{
            cell::Cell,
            future::poll_fn,
            task::{Context, Poll, Waker},
        };
        let (notify, mut failed) = watch::channel(false);
        let polls = Cell::new(0);
        let work = poll_fn(|_| {
            polls.set(polls.get() + 1);
            if polls.get() == 1 {
                Poll::Pending
            } else {
                Poll::Ready(42)
            }
        });
        let mut guarded = std::pin::pin!(before_receiver_failure(&mut failed, work));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(guarded.as_mut().poll(&mut cx).is_pending());
        assert_eq!(polls.get(), 1);
        notify.send_replace(true);
        assert_eq!(guarded.as_mut().poll(&mut cx), Poll::Ready(None));
        assert_eq!(
            polls.get(),
            1,
            "consequential cancellation must not poll the writer again"
        );

        let (notify, mut closed) = watch::channel(false);
        drop(notify);
        assert_eq!(
            before_receiver_failure(&mut closed, async { 7 }).await,
            Some(7)
        );
    }

    #[test]
    fn loopback_outcome_explicit_receiver_cancellation_does_not_invent_writer_failure() {
        let failure = report(
            handoff(WriterStage::Publish.canceled_by_receiver()),
            receiver("receiver error"),
        );
        assert_eq!(failure.detail, "receiver: receiver error");
        assert!(failure.original.is_none());
    }

    #[test]
    fn loopback_outcome_independent_native_and_receiver_errors_preserve_primary_code() {
        let failure = report(
            Err(NativeError(17, "encoder failed").into()),
            receiver("read deadline"),
        );
        assert_eq!(failure.original, Some(NativeError(17, "encoder failed")));
        assert!(
            failure
                .detail
                .starts_with("native producer: encoder failed")
        );
        assert!(failure.detail.contains("receiver: read deadline"));
        assert!(failure.detail.contains("causal order unverified"));
    }

    #[test]
    fn loopback_outcome_native_failure_precedes_peer_handoff_and_keeps_cleanup() {
        let mut cleanup = Vec::new();
        record_cleanup(&mut cleanup, "native close", Err("unverified"));
        let mut network_cleanup = Vec::new();
        for (stage, error) in [
            ("client shutdown", "client failure"),
            ("host control", "control failure"),
            ("listener shutdown", "listener failure"),
        ] {
            record_cleanup(&mut network_cleanup, stage, Err(error));
        }
        let failure = joined(
            Err(NativeError(7, "encode failure").into()),
            Ok::<_, Box<dyn std::any::Any + Send>>(Err::<u8, _>(TransferError::Handoff(
                "first output channel closed",
            ))),
            network_cleanup,
            &mut cleanup,
        )
        .unwrap_err();
        assert_eq!(failure.original, Some(NativeError(7, "encode failure")));
        assert!(!failure.detail.contains("first output channel closed"));
        assert_eq!(
            cleanup,
            [
                "native close: unverified",
                "client shutdown: client failure",
                "host control: control failure",
                "listener shutdown: listener failure"
            ]
        );
    }

    #[test]
    fn loopback_outcome_panic_is_not_a_cleanup_error_and_does_not_mask_native() {
        let mut cleanup = Vec::new();
        let failure = joined::<u8, _>(
            Err(NativeError(8, "drain failed").into()),
            Err(Box::new("fixture panic")),
            vec!["client shutdown: failed".to_owned()],
            &mut cleanup,
        )
        .unwrap_err();
        assert_eq!(failure.original, Some(NativeError(8, "drain failed")));
        assert!(failure.detail.contains("loopback worker panicked"));
        assert_eq!(cleanup, ["client shutdown: failed"]);
        assert_eq!(
            report(
                handoff("readiness channel closed"),
                Err(Box::new("fixture panic"))
            )
            .detail,
            "loopback worker panicked"
        );
    }

    #[test]
    fn loopback_outcome_readiness_keeps_the_joined_startup_failure() {
        for startup in [
            "runtime build failed",
            "bind failed",
            "handshake failed",
            "video lane open failed",
        ] {
            let failure = report(
                handoff("readiness channel closed"),
                Ok(Err(startup.to_owned().into())),
            );
            assert_eq!(failure.detail, format!("network worker: {startup}"));
        }
    }

    #[test]
    fn loopback_outcome_requires_clean_shutdown_and_both_workers() {
        let mut cleanup = Vec::new();
        let failure = joined::<_, NativeError>(
            Ok(()),
            Ok(Ok(3)),
            vec!["client shutdown: failed".to_owned()],
            &mut cleanup,
        )
        .unwrap_err();
        assert_eq!(failure.detail, "client shutdown: failed");
        assert_eq!(cleanup, ["client shutdown: failed"]);
        assert_eq!(
            joined::<_, NativeError>(Ok(()), Ok(Ok(3)), vec![], &mut Vec::new()).unwrap(),
            3
        );
        assert_eq!(
            report(
                Ok(()),
                Ok(Err(TransferError::Handoff("finished channel closed")))
            )
            .detail,
            "finished channel closed"
        );
        let receiver_failure = joined::<_, NativeError>(
            Ok(()),
            receiver("early EOF"),
            vec!["listener shutdown: failed".to_owned()],
            &mut cleanup,
        )
        .unwrap_err();
        assert_eq!(receiver_failure.detail, "receiver: early EOF");
        assert_eq!(
            cleanup,
            ["client shutdown: failed", "listener shutdown: failed"]
        );
    }
}
