//! The negotiated image profile reserves client bidi index 1 for DI/1. DU/1
//! then uses index 2. Never read a prefix to dispatch a stream: an incomplete
//! image stream cannot consume a text slot or block the established control.
use super::*;
use quinn::{RecvStream, SendStream};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    Image = 0,
    Text = 1,
}

impl Route {
    pub(super) fn magic(self) -> &'static [u8; 3] {
        match self {
            Self::Image => b"DI\x01",
            Self::Text => b"DU\x01",
        }
    }
}

type Streams = (SendStream, RecvStream);

#[derive(Default)]
struct Incoming {
    next: usize,
    streams: [Option<Streams>; 2],
}

#[derive(Clone, Default)]
pub(crate) struct ClipboardBidi(Arc<Mutex<Incoming>>);

impl ClipboardBidi {
    pub(crate) fn take(
        &self,
        connection: &Connection,
        role: Role,
        route: Route,
        cx: &mut Context<'_>,
    ) -> Result<Option<Streams>, TextError> {
        let mut incoming = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let slot = route as usize;
        while incoming.next <= slot {
            let result = match role {
                Role::Client => pin!(connection.open_bi()).poll(cx),
                Role::Host => pin!(connection.accept_bi()).poll(cx),
            };
            let Poll::Ready(streams) = result else { break };
            let streams = streams.map_err(|_| TextError)?;
            let index = incoming.next;
            if streams.0.id().index() != index as u64 + 1 {
                return Err(TextError);
            }
            incoming.streams[index] = Some(streams);
            incoming.next += 1;
        }
        Ok(incoming.streams[slot].take())
    }
}
