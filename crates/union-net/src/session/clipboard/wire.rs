//! The optional DU/1 lane. All integers are big endian. A record is a fixed
//! header, at most one UTF-8 payload and a one-byte commit (0 abort, 1 commit).
//! Never finish sending a partially written copy after its episode is lost.
use std::{
    collections::VecDeque,
    pin::Pin,
    task::{Context, Poll, Waker},
};

use quinn::{RecvStream, SendStream};
use tokio::time::Instant;
use union_core::{
    clipboard::Directions,
    session::{INITIAL_GENERATION, LAST_VIEW_GENERATION},
    wire::{MAX_CLIPBOARD_TEXT_BYTES, SessionId},
};

use super::{IO_LIMIT, QUEUE_LIMIT, TextError, TextFrame};

const HEADER: usize = 56;
const HELLO: u8 = 1;
const PAUSED: u8 = 2;
const ACTIVE: u8 = 3;
const REQUEST: u8 = 4;
const OFFER: u8 = 5;
const REJECT: u8 = 6;
const ACCEPT: u8 = 7;
const BASELINE: u8 = 8;
const RESET: u32 = 0x111;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Scope {
    pub generation: u64,
    pub source: u64,
    pub target: u64,
}

pub(super) enum Message {
    Hello(u64),
    State(bool),
    Baseline,
    Frame(TextFrame),
    Aborted,
}

// None after cancellation: consume the remaining inbound bytes without
// retaining them, or pad any already announced outbound length with zeros.
struct Packet {
    header: [u8; HEADER],
    payload: Option<Vec<u8>>,
    used: usize,
    deadline: Option<Instant>,
}

impl Packet {
    fn empty() -> Self {
        Self {
            header: [0; HEADER],
            payload: None,
            used: 0,
            deadline: None,
        }
    }

    fn encode(session: SessionId, scope: Scope, message: Message) -> Result<Self, TextError> {
        let (tag, id, payload) = match message {
            Message::Hello(mask) => (HELLO, mask, Vec::new()),
            Message::State(active) => (if active { ACTIVE } else { PAUSED }, 0, Vec::new()),
            Message::Baseline => (BASELINE, 0, Vec::new()),
            Message::Frame(TextFrame::Request { id }) => (REQUEST, id, Vec::new()),
            Message::Frame(TextFrame::Offer { id, text }) => {
                if text.len() > MAX_CLIPBOARD_TEXT_BYTES as usize || text.contains('\0') {
                    return Err(TextError);
                }
                (OFFER, id, text.into_bytes())
            }
            Message::Frame(TextFrame::Ack { id, accepted }) => {
                (if accepted { ACCEPT } else { REJECT }, id, Vec::new())
            }
            Message::Aborted => unreachable!("only partial writes can be aborted"),
        };
        if matches!(tag, REQUEST | OFFER | REJECT | ACCEPT) && id == 0 {
            return Err(TextError);
        }
        let mut header = [0; HEADER];
        header[..4].copy_from_slice(&[b'D', b'U', 1, tag]);
        header[4..20].copy_from_slice(&session);
        header[20..28].copy_from_slice(&scope.generation.to_be_bytes());
        header[28..36].copy_from_slice(&scope.source.to_be_bytes());
        header[36..44].copy_from_slice(&scope.target.to_be_bytes());
        header[44..52].copy_from_slice(&id.to_be_bytes());
        header[52..].copy_from_slice(&(payload.len() as u32).to_be_bytes());
        Ok(Self {
            header,
            payload: Some(payload),
            used: 0,
            deadline: Some(Instant::now() + IO_LIMIT),
        })
    }

    fn scope(&self) -> Scope {
        Scope {
            generation: u64::from_be_bytes(self.header[20..28].try_into().unwrap()),
            source: u64::from_be_bytes(self.header[28..36].try_into().unwrap()),
            target: u64::from_be_bytes(self.header[36..44].try_into().unwrap()),
        }
    }

    fn id(&self) -> u64 {
        u64::from_be_bytes(self.header[44..52].try_into().unwrap())
    }

    fn length(&self) -> usize {
        u32::from_be_bytes(self.header[52..].try_into().unwrap()) as usize
    }

    fn admit(
        &mut self,
        session: SessionId,
        consent: Option<Directions>,
        inbound: Option<Scope>,
        baselined: bool,
    ) -> Result<(), TextError> {
        let scope = self.scope();
        let tag = self.header[3];
        let len = self.length();
        if &self.header[..3] != b"DU\x01"
            || self.header[4..20] != session
            || !(INITIAL_GENERATION..=LAST_VIEW_GENERATION).contains(&scope.generation)
            || len > MAX_CLIPBOARD_TEXT_BYTES as usize
            || (tag != OFFER && len != 0)
        {
            return Err(TextError);
        }
        let allowed = match (tag, consent) {
            (HELLO, None) => scope.source == 0 && scope.target == 0 && (1..=3).contains(&self.id()),
            (PAUSED | ACTIVE, Some(_)) => scope.source != 0 && self.id() == 0,
            (BASELINE, Some(_)) => scope.source != 0 && scope.target != 0 && self.id() == 0,
            (REQUEST | OFFER | REJECT | ACCEPT, Some(directions)) => {
                scope.source != 0
                    && scope.target != 0
                    && self.id() != 0
                    && match tag {
                        REQUEST | ACCEPT => directions.send,
                        OFFER => directions.receive,
                        _ => true, // negative receipt also ends a request
                    }
            }
            _ => false,
        };
        if !allowed {
            return Err(TextError);
        }
        // Baseline is itself episode-bound. A stale or premature application
        // record is consumed without allocating or exposing its payload.
        if tag < REQUEST || (Some(scope) == inbound && (tag == BASELINE || baselined)) {
            self.payload = Some(vec![0; len]);
        }
        Ok(())
    }

    fn decode(self, commit: u8) -> Result<(Scope, Message), TextError> {
        let scope = self.scope();
        let id = self.id();
        if commit > 1 {
            return Err(TextError);
        }
        let Some(payload) = self.payload.filter(|_| commit == 1) else {
            return Ok((scope, Message::Aborted));
        };
        let message = match self.header[3] {
            HELLO => Message::Hello(id),
            PAUSED | ACTIVE => Message::State(self.header[3] == ACTIVE),
            BASELINE => Message::Baseline,
            REQUEST => Message::Frame(TextFrame::Request { id }),
            OFFER => {
                let text = String::from_utf8(payload).map_err(|_| TextError)?;
                if text.contains('\0') {
                    return Err(TextError);
                }
                Message::Frame(TextFrame::Offer { id, text })
            }
            REJECT | ACCEPT => Message::Frame(TextFrame::Ack {
                id,
                accepted: self.header[3] == ACCEPT,
            }),
            _ => return Err(TextError),
        };
        Ok((scope, message))
    }
}

pub(super) struct Wire {
    send: SendStream,
    receive: RecvStream,
    session: SessionId,
    out: VecDeque<Packet>,
    input: Packet,
}

impl Drop for Wire {
    fn drop(&mut self) {
        let _ = self.send.reset(RESET.into());
        let _ = self.receive.stop(RESET.into());
    }
}

impl Wire {
    pub fn new(streams: (SendStream, RecvStream), session: SessionId) -> Result<Self, TextError> {
        let (send, receive) = streams;
        send.set_priority(0).map_err(|_| TextError)?; // below video and control
        Ok(Self {
            send,
            receive,
            session,
            out: VecDeque::new(),
            input: Packet::empty(),
        })
    }

    pub fn revoke(&mut self) {
        if self.input.used >= HEADER && self.input.header[3] >= REQUEST {
            self.input.payload = None;
        }
        self.out.retain_mut(|packet| {
            if packet.header[3] == HELLO {
                return true;
            }
            packet.payload = None;
            packet.used != 0
        });
    }

    pub fn queue(&mut self, scope: Scope, message: Message) -> Result<(), TextError> {
        if self.out.len() >= QUEUE_LIMIT {
            return Err(TextError);
        }
        self.out
            .push_back(Packet::encode(self.session, scope, message)?);
        Ok(())
    }

    pub fn flush(&mut self) -> Result<bool, TextError> {
        let mut cx = Context::from_waker(Waker::noop());
        while let Some(packet) = self.out.front_mut() {
            if packet.deadline.is_some_and(|end| Instant::now() >= end) {
                return Err(TextError);
            }
            let end = HEADER + packet.length();
            let commit = [u8::from(packet.payload.is_some())];
            let bytes = if packet.used < HEADER {
                &packet.header[packet.used..]
            } else if packet.used < end {
                match &packet.payload {
                    Some(text) => &text[packet.used - HEADER..],
                    None => &[0; 1024][..(end - packet.used).min(1024)],
                }
            } else {
                &commit[..]
            };
            match Pin::new(&mut self.send).poll_write(&mut cx, bytes) {
                Poll::Pending => return Ok(false),
                Poll::Ready(Err(_) | Ok(0)) => return Err(TextError),
                Poll::Ready(Ok(n)) => packet.used += n,
            }
            if packet.used > end {
                self.out.pop_front();
            }
        }
        Ok(true)
    }

    pub fn read(
        &mut self,
        consent: Option<Directions>,
        inbound: Option<Scope>,
        baselined: bool,
    ) -> Result<Option<(Scope, Message)>, TextError> {
        let mut cx = Context::from_waker(Waker::noop());
        let packet = &mut self.input;
        let mut discard = [0; 1024];
        let mut commit = [0];
        loop {
            if packet.deadline.is_some_and(|end| Instant::now() >= end) {
                return Err(TextError);
            }
            let end = if packet.used < HEADER {
                HEADER
            } else {
                HEADER + packet.length()
            };
            let buffer = if packet.used < HEADER {
                &mut packet.header[packet.used..]
            } else if packet.used < end {
                match &mut packet.payload {
                    Some(text) => &mut text[packet.used - HEADER..],
                    None => &mut discard[..(end - packet.used).min(1024)],
                }
            } else {
                &mut commit[..]
            };
            match self.receive.poll_read(&mut cx, buffer) {
                Poll::Pending => return Ok(None),
                Poll::Ready(Err(_) | Ok(0)) => return Err(TextError),
                Poll::Ready(Ok(n)) => packet.used += n,
            }
            packet
                .deadline
                .get_or_insert_with(|| Instant::now() + IO_LIMIT);
            if packet.used == HEADER {
                packet.admit(self.session, consent, inbound, baselined)?;
            } else if packet.used > end {
                let packet = std::mem::replace(packet, Packet::empty());
                return packet.decode(commit[0]).map(Some);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_utf8_nul_and_unknown_commit_never_become_text() {
        let scope = Scope {
            generation: 1,
            source: 1,
            target: 1,
        };
        let make = |text: String| {
            Packet::encode(
                [1; 16],
                scope,
                Message::Frame(TextFrame::Offer { id: 1, text }),
            )
        };
        assert!(make("a\0b".into()).is_err());
        assert!(make("x".repeat(MAX_CLIPBOARD_TEXT_BYTES as usize + 1)).is_err());
        for byte in [0, 0xff] {
            let mut packet = make("a".into()).unwrap();
            packet.payload = Some(vec![byte]);
            assert!(packet.decode(1).is_err());
        }
        assert!(make("a".into()).unwrap().decode(2).is_err());
    }
}
