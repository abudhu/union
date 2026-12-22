//! Explicit supervised Windows ARM64 check. No capture, injector or data lanes.

use crate::{
    host_lifecycle::NotificationStop,
    host_window::{Cleanup, CleanupReceipt, End, Fault, Outcome, ReadyFailure},
};
use serde::Serialize;
use std::{io::Write, process::ExitCode};
use union_net::HostRunOutcome;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "portable tests omit native startup")
)]
pub(super) enum Reason {
    RuntimeFailed,
    IdentityFailed,
    BindFailed,
    AdmissionTimeout,
    AdmissionFailed,
    AdmissionMismatch,
    StartupNotification,
    StartupStop,
    ReadyOutputFailed,
    Closed,
    LockTimeout,
    WindowLost,
    CallbackFault,
    WindowFailed,
    AttachFailed,
    ControlEnded,
    DriverFailed,
    OtherStop,
    NativeCleanupFailed,
    EndpointShutdownFailed,
    ReleaseObligations,
    LockRetired,
}

#[derive(Clone, Copy, Serialize)]
pub(super) struct Record {
    reason: Reason,
    pub(super) lock_observed: bool,
    pub(super) local_stop: bool,
    pub(super) native_cleanup_clean: bool,
    pub(super) client_shutdown: bool,
    pub(super) listener_shutdown: bool,
    pub(super) releases_clear: bool,
}

impl Record {
    fn new(reason: Reason) -> Self {
        Self {
            reason,
            lock_observed: false,
            local_stop: false,
            native_cleanup_clean: false,
            client_shutdown: false,
            listener_shutdown: false,
            releases_clear: false,
        }
    }

    pub(super) fn from_owner<W, A>(
        outcome: &Outcome<W, A>,
        receipt: &CleanupReceipt<W, A>,
        observed: Option<NotificationStop>,
    ) -> Self {
        let lock_observed = observed == Some(NotificationStop::Lock);
        let local_stop = matches!(outcome.driver, Some(Ok(HostRunOutcome::LocalStop)));
        let reason = match outcome.fault {
            Some(Fault::StartupNotification) => Reason::StartupNotification,
            Some(Fault::Callback) => Reason::CallbackFault,
            Some(Fault::WindowLost) => Reason::WindowLost,
            None => match &outcome.end {
                End::Driver => match outcome.driver {
                    Some(Ok(HostRunOutcome::LocalStop)) if lock_observed => Reason::LockRetired,
                    Some(Ok(HostRunOutcome::LocalStop)) => Reason::OtherStop,
                    Some(Ok(HostRunOutcome::ControlEnded)) => Reason::ControlEnded,
                    _ => Reason::DriverFailed,
                },
                End::Fault => Reason::CallbackFault,
                End::Closed => Reason::Closed,
                End::Deadline => Reason::LockTimeout,
                End::NotReady(ReadyFailure::PriorStop) => Reason::StartupStop,
                End::NotReady(ReadyFailure::Output) => Reason::ReadyOutputFailed,
                End::NotReady(ReadyFailure::PeerClosed) => Reason::ControlEnded,
                End::Window(_) => Reason::WindowFailed,
                End::Attach(_) => Reason::AttachFailed,
            },
        };
        Self {
            lock_observed,
            local_stop,
            native_cleanup_clean: receipt.get().is_some_and(Cleanup::is_clean),
            ..Self::new(reason)
        }
    }

    pub(super) fn final_reason(self) -> Reason {
        // Never replace an earlier failure (e.g. timeout) with a cleanup
        // failure. Its cleanup flags still report their independent results.
        if self.reason != Reason::LockRetired {
            return self.reason;
        }
        if !self.lock_observed || !self.local_stop {
            return Reason::OtherStop;
        }
        if !self.native_cleanup_clean {
            return Reason::NativeCleanupFailed;
        }
        if !self.client_shutdown || !self.listener_shutdown {
            return Reason::EndpointShutdownFailed;
        }
        if !self.releases_clear {
            return Reason::ReleaseObligations;
        }
        Reason::LockRetired
    }
}

fn write_final(writer: &mut impl Write, mut record: Record) -> ExitCode {
    record.reason = record.final_reason();
    let written = serde_json::to_writer(&mut *writer, &record)
        .map_err(std::io::Error::from)
        .and_then(|()| writer.write_all(b"\n"))
        .and_then(|()| writer.flush());
    // The supervisor must still read and validate both records in the fresh
    // local file. A successful host write does not prove external collection.
    if written.is_ok() && record.reason == Reason::LockRetired {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

// The two opt-ins share only the disposable, exactly pinned localhost admission.
#[cfg(all(windows, target_arch = "aarch64"))]
pub(super) mod loopback {
    use std::time::Duration;
    use tokio::time::{Instant, timeout_at};
    use union_core::wire::CAP_INPUT;
    use union_net::{
        ClientConnection, EnrolledPeer, HostConnection, Identity, IdentityError, PeerCertificate,
        Role, SessionConfig, SessionFailure, SessionListener,
    };

    const HOST: [u8; 16] = [1; 16];
    const CLIENT: [u8; 16] = [2; 16];
    const ADMISSION_BUDGET: Duration = Duration::from_secs(5);

    pub(crate) enum AdmissionFailure {
        Identity,
        Bind,
        Timeout,
        Failed,
        Mismatch,
    }

    pub(crate) struct ClientSetup {
        identity: Identity,
        host_pin: EnrolledPeer,
    }

    fn enroll(identity: &Identity) -> Result<EnrolledPeer, IdentityError> {
        let public = identity.public_peer();
        PeerCertificate::import(public.role(), &public.export())?.confirm(public.fingerprint())
    }

    pub(crate) fn bind() -> Result<(SessionListener, ClientSetup), AdmissionFailure> {
        let identities = || {
            let host = Identity::generate(Role::Host)?;
            let client = Identity::generate(Role::Client)?;
            Ok::<_, IdentityError>((enroll(&host)?, enroll(&client)?, host, client))
        };
        let (host_pin, client_pin, host, identity) =
            identities().map_err(|_| AdmissionFailure::Identity)?;
        let listener = SessionListener::bind_loopback(
            &host,
            &client_pin,
            SessionConfig {
                local: HOST,
                expected_peer: CLIENT,
                capabilities: CAP_INPUT,
            },
        )
        .map_err(|_| AdmissionFailure::Bind)?;
        Ok((listener, ClientSetup { identity, host_pin }))
    }

    impl ClientSetup {
        pub(crate) async fn admit(
            self,
            listener: &SessionListener,
        ) -> (
            Result<HostConnection<'_>, AdmissionFailure>,
            Option<ClientConnection>,
        ) {
            let Ok(addr) = listener.local_addr() else {
                return (Err(AdmissionFailure::Bind), None);
            };
            let deadline = Instant::now() + ADMISSION_BUDGET;
            // Retain an admitted client for explicit shutdown even if the host failed.
            let (host, connected) = tokio::join!(
                timeout_at(deadline, listener.accept()),
                timeout_at(
                    deadline,
                    ClientConnection::connect(
                        addr,
                        &self.identity,
                        &self.host_pin,
                        SessionConfig {
                            local: CLIENT,
                            expected_peer: HOST,
                            capabilities: CAP_INPUT,
                        },
                    ),
                ),
            );
            let timed_out = Instant::now() >= deadline
                || matches!(host, Err(_) | Ok(Err(SessionFailure::Timeout)))
                || matches!(connected, Err(_) | Ok(Err(SessionFailure::Timeout)));
            let peer = connected.ok().and_then(Result::ok);
            let admitted = if timed_out {
                Err(AdmissionFailure::Timeout)
            } else if let (Ok(Ok(host)), Some(client)) = (host, peer.as_ref()) {
                let info = host.info();
                if info.capabilities != CAP_INPUT || client.live_info() != Some(info) {
                    Err(AdmissionFailure::Mismatch)
                } else {
                    Ok(host)
                }
            } else {
                Err(AdmissionFailure::Failed)
            };
            (admitted, peer)
        }
    }
}

#[cfg(all(windows, target_arch = "aarch64"))]
mod native {
    use super::{loopback::AdmissionFailure, *};
    use crate::{host_lifecycle::ObservedStop, host_window};
    use std::{io, time::Duration};
    use tokio::{runtime::Builder, time::Instant};

    impl From<AdmissionFailure> for Reason {
        fn from(failure: AdmissionFailure) -> Self {
            match failure {
                AdmissionFailure::Identity => Self::IdentityFailed,
                AdmissionFailure::Bind => Self::BindFailed,
                AdmissionFailure::Timeout => Self::AdmissionTimeout,
                AdmissionFailure::Failed => Self::AdmissionFailed,
                AdmissionFailure::Mismatch => Self::AdmissionMismatch,
            }
        }
    }

    // Does not alter Standard's 15-second control idle policy. This is a
    // cooperative deadline, not a watchdog for native calls or stdout.
    const LOCK_BUDGET: Duration = Duration::from_secs(11);

    pub(super) fn run() -> ExitCode {
        let mut writer = io::stdout().lock();
        let record = match Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
        {
            Ok(runtime) => runtime.block_on(check(&mut writer)),
            Err(_) => Record::new(Reason::RuntimeFailed),
        };
        write_final(&mut writer, record)
    }

    async fn check(writer: &mut impl Write) -> Record {
        let (mut listener, setup) = match loopback::bind() {
            Ok(bound) => bound,
            Err(failure) => return Record::new(failure.into()),
        };
        let (mut record, peer) = {
            let (admitted, peer) = setup.admit(&listener).await;
            let record = match admitted {
                Err(failure) => Record::new(failure.into()),
                Ok(host) => {
                    let client = peer.as_ref().expect("admission matched both endpoints");
                    let info = host.info();
                    let observed = ObservedStop::default();
                    let (receipt, drive) = host_window::native::run(
                        host,
                        Instant::now() + LOCK_BUDGET,
                        observed.clone(),
                        || {
                            if client.live_info() != Some(info) {
                                return Err(ReadyFailure::PeerClosed);
                            }
                            writer
                                .write_all(b"READY\n")
                                .and_then(|()| writer.flush())
                                .map_err(|_| ReadyFailure::Output)
                        },
                    );
                    Record::from_owner(&drive.await, &receipt, observed.get())
                }
            };
            (record, peer)
        };
        // Nothing in this mode executes a permit. Fail closed if there is
        // unexpected release custody: never acknowledge an unperformed release.
        record.releases_clear = listener.release_cleanup(|_| Err(())).is_ok();
        // Both existing shutdown operations close and wait with their own
        // bounded endpoint-idle budget, distinct from admission and lock wait.
        // Do not close the client before host disposition or infer peer ack.
        (record.client_shutdown, record.listener_shutdown) = tokio::join!(
            async {
                match peer {
                    Some(client) => client.shutdown().await.is_ok(),
                    None => false,
                }
            },
            async { listener.shutdown().await.is_ok() },
        );
        record
    }
}

#[cfg(all(windows, target_arch = "aarch64"))]
pub(super) fn run() -> ExitCode {
    native::run()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lock_does_not_pass_without_every_cleanup_and_output() {
        let mut record = Record::new(Reason::LockRetired);
        record.lock_observed = true;
        record.local_stop = true;
        assert_eq!(record.final_reason(), Reason::NativeCleanupFailed);
        record.native_cleanup_clean = true;
        assert_eq!(record.final_reason(), Reason::EndpointShutdownFailed);
        record.client_shutdown = true;
        record.listener_shutdown = true;
        assert_eq!(record.final_reason(), Reason::ReleaseObligations);
        record.releases_clear = true;
        let mut output = Vec::new();
        assert_eq!(
            write_final(&mut output, record),
            std::process::ExitCode::SUCCESS
        );
        assert_eq!(output.iter().filter(|&&b| b == b'\n').count(), 1);
        let json: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(json["reason"], "lock_retired");
        assert_eq!(json["lock_observed"], true);

        struct FlushFails;
        impl std::io::Write for FlushFails {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::other("not delivered"))
            }
        }
        assert_eq!(
            write_final(&mut FlushFails, record),
            std::process::ExitCode::FAILURE
        );
    }
}
