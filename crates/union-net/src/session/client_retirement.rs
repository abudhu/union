//! Client control ownership and cancellation. Endpoint drainage is separate
//! from synchronous revocation of application I/O.

use super::{
    ClientConnection, ClientControl, ClientUpdate, DataStreams, FAILED_CLOSE, IO_LIMIT, Link,
    SessionFailure, close_link,
};
use std::future::poll_fn;
use tokio::time::timeout;

impl ClientConnection {
    /// Canceling an idle async read leaves the connection usable. Once any
    /// byte of the frame has been read, dropping this future retires the
    /// connection. It resumes the same cursor as [`Self::poll_receive`].
    pub async fn receive(&mut self) -> Result<ClientUpdate, SessionFailure> {
        let reset_idle = self
            .control
            .as_ref()
            .is_some_and(|c| c.read.deadline.is_none());
        let read = LegacyReceive {
            owner: self,
            reset_idle,
        };
        poll_fn(|cx| read.owner.poll_receive(cx)).await
    }

    pub async fn shutdown(mut self) -> Result<(), SessionFailure> {
        self.retire(None);
        self.wait_for_idle().await
    }

    /// A foreground viewer was explicitly closed. Retire all local
    /// authority before touching AppKit or waiting for endpoint idleness.
    pub fn disconnect_view(mut self) -> impl Future<Output = Result<(), SessionFailure>> {
        self.retire(None);
        self.wait_for_idle()
    }

    /// Retire an incomplete view synchronously, then return the bounded
    /// endpoint-idle wait. Local retirement does not establish peer receipt.
    pub fn abort_view(mut self) -> impl Future<Output = Result<(), SessionFailure>> {
        self.retire(Some(&SessionFailure::ViewIncomplete));
        self.wait_for_idle()
    }

    /// Initiate failure retirement now and return the bounded endpoint-idle
    /// wait. An already retired client is only drained; a prior transport
    /// close cannot be replaced. Idle does not prove the peer saw the close.
    pub fn abort(mut self) -> impl Future<Output = Result<(), SessionFailure>> {
        retire_control(&self.link, &self.data, &mut self.control, |link| {
            link.close_failure(FAILED_CLOSE);
        });
        self.wait_for_idle()
    }

    async fn wait_for_idle(self) -> Result<(), SessionFailure> {
        timeout(IO_LIMIT, self.endpoint.wait_idle())
            .await
            .map_err(|_| SessionFailure::Timeout)
    }

    pub(super) fn retire(&mut self, failure: Option<&SessionFailure>) {
        retire_control(&self.link, &self.data, &mut self.control, |link| {
            close_link(link, failure);
        });
    }
}

impl Drop for ClientConnection {
    fn drop(&mut self) {
        self.retire(None);
    }
}

// Pending writes may only borrow the control slot, not the whole client.
// Both kinds of owner must revoke lanes before closing QUIC, then dispose
// of the control streams. An empty slot has already crossed this boundary.
fn retire_control(
    link: &Link,
    data: &DataStreams,
    streams: &mut Option<ClientControl>,
    close: impl FnOnce(&Link),
) {
    if streams.is_some() {
        data.retire(|| {});
        close(link);
        drop(streams.take());
    }
}

pub(super) fn interrupt_client_control(
    link: &Link,
    data: &DataStreams,
    streams: &mut Option<ClientControl>,
) {
    retire_control(link, data, streams, |link| {
        link.0
            .close(FAILED_CLOSE.into(), b"control frame interrupted");
    });
}

pub(super) struct ClientOperation<'a, T, F: FnOnce(&mut Option<T>)> {
    streams: &'a mut Option<T>,
    interrupt: Option<F>,
    complete: bool,
}

impl<'a, T, F: FnOnce(&mut Option<T>)> ClientOperation<'a, T, F> {
    pub(super) fn new(streams: &'a mut Option<T>, interrupt: F) -> Self {
        Self {
            streams,
            interrupt: Some(interrupt),
            complete: false,
        }
    }

    pub(super) fn control(&mut self) -> &mut T {
        self.streams
            .as_mut()
            .expect("live client owns control streams")
    }

    pub(super) fn complete(mut self) {
        self.complete = true;
    }
}

impl<T, F: FnOnce(&mut Option<T>)> Drop for ClientOperation<'_, T, F> {
    fn drop(&mut self) {
        if !self.complete {
            (self.interrupt.take().expect("one retirement owner"))(self.streams);
        }
    }
}

pub(super) fn client_operation<'a>(
    link: &'a Link,
    data: &'a DataStreams,
    streams: &'a mut Option<ClientControl>,
) -> ClientOperation<'a, ClientControl, impl FnOnce(&mut Option<ClientControl>) + 'a> {
    ClientOperation::new(streams, move |streams| {
        interrupt_client_control(link, data, streams)
    })
}

struct LegacyReceive<'a> {
    owner: &'a mut ClientConnection,
    reset_idle: bool,
}

impl Drop for LegacyReceive<'_> {
    fn drop(&mut self) {
        let Some(control) = self.owner.control.as_mut() else {
            return;
        };
        if control.read.used != 0 {
            interrupt_client_control(&self.owner.link, &self.owner.data, &mut self.owner.control);
        } else if self.reset_idle {
            // Cancel only an idle wait this future started, not the owning
            // scheduler's earlier wait. A completed frame already reset it.
            control.read.deadline = None;
        }
    }
}
