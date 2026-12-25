use super::*;
use crate::InteractiveExtensions;

#[cfg(test)]
mod tests;

/// Synchronous, exclusive owner of all native effects for one admission.
/// Suppress unmatched ups, record only actual effects, and check the original
/// lease cutoff at the effect boundary. No callback runs under the arbiter lock.
/// A false eligibility, application or cleanup result is terminal.
pub trait InteractiveInput {
    /// Temporarily fence input during media or desktop suspension.
    /// Keep this set through rollover until a fresh successor is ready.
    fn suspended(&self) -> bool {
        false
    }
    /// The original desktop lost input during this lease. Report the reason
    /// through cleanup, then reset it on fresh admission.
    fn desktop_paused(&self) -> bool {
        false
    }
    /// Current availability for an unleased acquire after cleanup. Unlike
    /// desktop_paused, this excludes evidence from a retired lease.
    fn desktop_unavailable(&self) -> bool {
        self.desktop_paused()
    }
    /// Monotone desktop loss count, independent of lease activity. A
    /// capture owner can witness a complete switch between input samples.
    fn desktop_interruptions(&self) -> Option<u64> {
        None
    }
    /// Inclusive upper bound on pre-switch video, in the session's AU clock.
    fn capture_fence_us(&self) -> u64 {
        0
    }
    /// Optional standard shape for a locally drawn viewer cursor.
    fn cursor(&self) -> Option<union_core::wire::CursorShape> {
        None
    }
    fn eligible(&mut self) -> bool;
    /// True means processed, not necessarily inserted. If suspension races
    /// delivery, discard the event and return true only after synchronously
    /// draining any partial effects and all prior held debt.
    fn apply(&mut self, event: InputEvent, cutoff: Instant) -> bool;
    /// Drain all held effects synchronously. Succeed also when nothing is held.
    fn release(&mut self) -> bool;
}

pub(super) fn config(local: &Identity, peer: &EnrolledPeer) -> SessionConfig {
    SessionConfig {
        capabilities: CAP_VIDEO | CAP_INPUT,
        ..view_only_config(local, peer)
    }
}

impl SessionListener {
    /// Explicit control opt-in for one pinned peer on a distinct private IPv4.
    pub fn bind_interactive(
        bind: SocketAddrV4,
        client_ip: Ipv4Addr,
        host: &Identity,
        client: &EnrolledPeer,
    ) -> Result<Self, SessionFailure> {
        Self::bind_interactive_with_extensions(
            bind,
            client_ip,
            host,
            client,
            InteractiveExtensions::default(),
        )
    }

    /// Offer only locally enabled extensions to the same pinned peer.
    pub fn bind_interactive_with_extensions(
        bind: SocketAddrV4,
        client_ip: Ipv4Addr,
        host: &Identity,
        client: &EnrolledPeer,
        extensions: InteractiveExtensions,
    ) -> Result<Self, SessionFailure> {
        validate_view_only_addresses(bind, client_ip)?;
        Self::bind_paired(config(host, client), ControlIdle::Interactive, || {
            PairedListener::bind_session_view(bind, client_ip, host, client, extensions.alpn())
        })
    }
}

impl ClientConnection {
    /// Explicit control opt-in; no retry as a view-only session.
    pub async fn connect_interactive(
        host_addr: SocketAddrV4,
        local_ip: Ipv4Addr,
        identity: &Identity,
        host: &EnrolledPeer,
    ) -> Result<Self, SessionFailure> {
        Self::connect_interactive_with_extensions(
            host_addr,
            local_ip,
            identity,
            host,
            InteractiveExtensions::default(),
        )
        .await
    }

    /// Offer only locally enabled extensions; fallback stays on the pinned interactive connection.
    pub async fn connect_interactive_with_extensions(
        host_addr: SocketAddrV4,
        local_ip: Ipv4Addr,
        identity: &Identity,
        host: &EnrolledPeer,
        extensions: InteractiveExtensions,
    ) -> Result<Self, SessionFailure> {
        validate_view_only_addresses(host_addr, local_ip)?;
        Self::connect_profile(
            host_addr,
            SocketAddrV4::new(local_ip, 0),
            identity,
            host,
            config(identity, host),
            ControlIdle::Interactive,
            extensions.alpn(),
        )
        .await
    }

    fn is_interactive(&self) -> bool {
        self.control
            .as_ref()
            .is_some_and(|c| c.read.idle.interactive())
    }

    /// Refresh only the application-level idle timer, never input authority.
    pub async fn desktop_pulse(&mut self) -> Result<(), SessionFailure> {
        if !self.is_interactive() || self.core.view_finished() {
            return Err(SessionError::CapabilityDenied.into());
        }
        self.check_live()?;
        self.send(Control::DesktopPulse {
            session: self.info().session,
        })
        .await
    }

    pub fn cursor(&self) -> Option<union_core::wire::CursorShape> {
        self.core.cursor()
    }

    pub fn is_fresh_interactive(&self) -> bool {
        self.is_interactive()
            && !self.core.has_requested_focus()
            && !self.core.view_finished()
            && self.info().generation == INITIAL_GENERATION
            && self.data.is_live()
    }

    /// Positive confirmation of the exact ordered Release only; not expiry,
    /// cancellation, a local write, or a release from a prior focus episode.
    pub fn last_interactive_release(&self) -> Option<(SessionInfo, u64)> {
        if self.is_interactive() {
            self.core.last_ordered_release()
        } else {
            None
        }
    }
}

impl HostConnection<'_> {
    /// Like `run_view`, but only for the separately authenticated control
    /// profile. The caller signals completion after final video FIN. Drain
    /// effects before a release acknowledgement, generation notice or terminal.
    pub fn run_interactive<'a>(
        self,
        finished: impl Future<Output = Option<ViewFinished>> + 'a,
        revoke: impl FnOnce() + 'a,
        sink: &'a mut impl InteractiveInput,
    ) -> impl Future<Output = Result<(), SessionFailure>> + 'a
    where
        Self: 'a,
    {
        self.drive_interactive(finished, revoke, sink, false)
    }

    /// Untimed foreground session. Only an authenticated normal peer close
    /// after synchronous input cleanup is a voluntary disconnect. This API
    /// neither emits nor implies a successful timed video receipt.
    pub fn run_desktop<'a>(
        self,
        cancelled: impl Future<Output = ()> + 'a,
        revoke: impl FnOnce() + 'a,
        sink: &'a mut impl InteractiveInput,
    ) -> impl Future<Output = Result<(), SessionFailure>> + 'a
    where
        Self: 'a,
    {
        self.drive_interactive(
            async move {
                cancelled.await;
                None
            },
            revoke,
            sink,
            true,
        )
    }

    fn drive_interactive<'a>(
        self,
        finished: impl Future<Output = Option<ViewFinished>> + 'a,
        revoke: impl FnOnce() + 'a,
        sink: &'a mut impl InteractiveInput,
        desktop: bool,
    ) -> impl Future<Output = Result<(), SessionFailure>> + 'a
    where
        Self: 'a,
    {
        let listener = self.owner.listener;
        let admitted = listener.control_idle.interactive()
            && self.info().capabilities == (CAP_VIDEO | CAP_INPUT);
        let owner = InteractiveOwner {
            listener,
            sink,
            revoke: Some(revoke),
            release_due: admitted,
        };
        // Even cancellation before the first poll must revoke the caller
        // before the borrowed admission is returned to the listener.
        let run = (owner, self);
        async move {
            let (owner, mut host) = run;
            if !admitted {
                drop(owner);
                return Err(SessionError::CapabilityDenied.into());
            }
            let result = host
                .drive_with_guard(true, finished, Some(HostInputGuard::new(owner)))
                .await;
            // The guard has dropped, including synchronous error-path cleanup.
            // The native producer or a control FIN can precede the exact
            // QUIC close. Wait only after the guard has revoked effects.
            let settled = !listener.state().interactive_failed;
            let result = if desktop {
                desktop_terminal(result, settled, host.owner.link.0.closed()).await
            } else if !settled {
                Err(SessionFailure::InputReleaseFailed)
            } else if result.as_ref().is_err_and(is_normal_end) {
                Err(SessionFailure::ViewIncomplete)
            } else {
                result
            };
            host.retire(result.as_ref().err());
            result
        }
    }
}

async fn desktop_terminal(
    result: Result<(), SessionFailure>,
    settled: bool,
    close: impl Future<Output = ConnectionError>,
) -> Result<(), SessionFailure> {
    if !settled {
        return Err(SessionFailure::InputReleaseFailed);
    }
    let wait = match result {
        Err(SessionFailure::EndOfControl) => Some(IO_LIMIT),
        // The native media lane may stop before QUIC exhausts its idle period.
        Err(SessionFailure::ViewIncomplete) => Some(VIEW_HANDSHAKE_LIMIT + IO_LIMIT),
        _ => None,
    };
    let result = if let Some(wait) = wait {
        deadline_first(Instant::now() + wait, close)
            .await
            .map_or(result, |error| Err(error.into()))
    } else {
        result
    };
    if result
        .as_ref()
        .is_err_and(SessionFailure::is_peer_normal_close)
    {
        Ok(())
    } else if result.as_ref().is_err_and(is_normal_end) {
        Err(SessionFailure::ViewIncomplete)
    } else {
        result
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Suspension {
    Media,
    Desktop,
}

pub(super) fn suspend(sink: &mut dyn InteractiveInput) -> Result<Suspension, SessionFailure> {
    // Drain can clear the original observation or discover a desktop loss
    // while settling native debt. Never report a release on failed cleanup.
    let desktop = sink.desktop_paused();
    drain(sink)?;
    Ok(if desktop || sink.desktop_paused() {
        Suspension::Desktop
    } else {
        Suspension::Media
    })
}

// Keep the portable drivers Send without requiring a native owner to be Send.
// Only the interactive driver can supply effects. The trait object is borrowed
// just for a synchronous turn and never stored across an await.
pub(super) trait GuardSource {
    fn sample(&mut self) -> Result<Option<Suspension>, SessionFailure>;
    fn effects(&mut self) -> Option<&mut dyn InteractiveInput> {
        None
    }
}

impl<F: FnMut() -> bool> GuardSource for F {
    fn sample(&mut self) -> Result<Option<Suspension>, SessionFailure> {
        self()
            .then_some(None)
            .ok_or(SessionFailure::HostInputIneligible)
    }
}

struct InteractiveOwner<'a, S: InteractiveInput, R: FnOnce()> {
    listener: &'a SessionListener,
    sink: &'a mut S,
    revoke: Option<R>,
    release_due: bool,
}

impl<S: InteractiveInput, R: FnOnce()> GuardSource for InteractiveOwner<'_, S, R> {
    fn sample(&mut self) -> Result<Option<Suspension>, SessionFailure> {
        if self.sink.suspended() {
            // A completed drain may retain the old desktop epoch for its
            // receipt. It must not hide a new media refusal. The guard also
            // checks the interruption count after this sample.
            if !self.release_due {
                return Ok(Some(if self.sink.desktop_unavailable() {
                    Suspension::Desktop
                } else {
                    Suspension::Media
                }));
            }
            return suspend(self).map(Some);
        }
        self.release_due = true;
        if !self.sink.eligible() {
            return Err(SessionFailure::HostInputIneligible);
        }
        if self.sink.suspended() {
            return suspend(self).map(Some);
        }
        Ok(None)
    }

    fn effects(&mut self) -> Option<&mut dyn InteractiveInput> {
        Some(self)
    }
}

impl<S: InteractiveInput, R: FnOnce()> InteractiveInput for InteractiveOwner<'_, S, R> {
    fn suspended(&self) -> bool {
        self.sink.suspended()
    }

    fn desktop_paused(&self) -> bool {
        self.sink.desktop_paused()
    }

    fn desktop_interruptions(&self) -> Option<u64> {
        self.sink.desktop_interruptions()
    }

    fn capture_fence_us(&self) -> u64 {
        self.sink.capture_fence_us()
    }

    fn cursor(&self) -> Option<union_core::wire::CursorShape> {
        self.sink.cursor()
    }

    fn eligible(&mut self) -> bool {
        self.sink.eligible()
    }

    fn apply(&mut self, event: InputEvent, cutoff: Instant) -> bool {
        self.sink.apply(event, cutoff)
    }

    fn release(&mut self) -> bool {
        if !std::mem::take(&mut self.release_due) {
            return true;
        }
        // Fence a subsequent admission on refusal or unwind, without holding
        // the lock through cleanup. Never replay an uncertain release on Drop.
        self.listener.state().interactive_failed = true;
        let clean = self.sink.release();
        if clean {
            self.listener.state().interactive_failed = false;
        }
        clean
    }
}

impl<S: InteractiveInput, R: FnOnce()> Drop for InteractiveOwner<'_, S, R> {
    fn drop(&mut self) {
        self.release();
        if let Some(revoke) = self.revoke.take() {
            revoke();
        }
    }
}

pub(super) fn drain(sink: &mut dyn InteractiveInput) -> Result<(), SessionFailure> {
    sink.release()
        .then_some(())
        .ok_or(SessionFailure::InputReleaseFailed)
}

pub(super) fn release(
    guard: Option<&mut HostInputGuard<impl GuardSource>>,
) -> Result<(), SessionFailure> {
    if let Some(sink) = guard.and_then(|guard| guard.eligible.effects()) {
        drain(sink)?;
    }
    Ok(())
}
