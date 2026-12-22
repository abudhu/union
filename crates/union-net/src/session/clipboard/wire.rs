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
    clipboard_image::MAX_BYTES as MAX_IMAGE_BYTES,
    session::{INITIAL_GENERATION, LAST_VIEW_GENERATION},
    wire::{MAX_CLIPBOARD_TEXT_BYTES, SessionId},
};

use super::{IO_LIMIT, ImageFrame, QUEUE_LIMIT, Route, TextError, TextFrame};

const HEADER: usize = 56;
const HELLO: u8 = 1;
const PAUSED: u8 = 2;
const ACTIVE: u8 = 3;
const REQUEST: u8 = 4;
const OFFER: u8 = 5;
const REJECT: u8 = 6;
const ACCEPT: u8 = 7;
const BASELINE: u8 = 8;
const IMAGE_DATA: u8 = 9;
const WITHDRAW: u8 = 10;
const IMAGE_READ_BUDGET: usize = 64 * 1024;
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
    Image(ImageFrame),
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

    fn encode(
        session: SessionId,
        scope: Scope,
        message: Message,
        route: Route,
    ) -> Result<Self, TextError> {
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
            Message::Image(frame) => match frame {
                ImageFrame::Offer(id) => (OFFER, id, Vec::new()),
                ImageFrame::Request(id) => (REQUEST, id, Vec::new()),
                ImageFrame::Withdraw(id) => (WITHDRAW, id, Vec::new()),
                ImageFrame::Data { id, png } if !png.is_empty() && png.len() <= MAX_IMAGE_BYTES => {
                    (IMAGE_DATA, id, png)
                }
                ImageFrame::Data { .. } => return Err(TextError),
                ImageFrame::Ack { id, accepted } => {
                    (if accepted { ACCEPT } else { REJECT }, id, Vec::new())
                }
            },
            Message::Aborted => unreachable!("only partial writes can be aborted"),
        };
        if matches!(
            tag,
            REQUEST | OFFER | REJECT | ACCEPT | IMAGE_DATA | WITHDRAW
        ) && id == 0
        {
            return Err(TextError);
        }
        let mut header = [0; HEADER];
        header[..3].copy_from_slice(route.magic());
        header[3] = tag;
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
        route: Route,
        credit: &mut Option<u64>,
    ) -> Result<(), TextError> {
        let scope = self.scope();
        let tag = self.header[3];
        let len = self.length();
        let length_ok = match (route, tag) {
            (Route::Text, OFFER) => len <= MAX_CLIPBOARD_TEXT_BYTES as usize,
            (Route::Image, IMAGE_DATA) => (1..=MAX_IMAGE_BYTES).contains(&len),
            _ => len == 0,
        };
        if &self.header[..3] != route.magic()
            || self.header[4..20] != session
            || !(INITIAL_GENERATION..=LAST_VIEW_GENERATION).contains(&scope.generation)
            || !length_ok
        {
            return Err(TextError);
        }
        let allowed = match (tag, consent) {
            (HELLO, None) => scope.source == 0 && scope.target == 0 && (1..=3).contains(&self.id()),
            (PAUSED | ACTIVE, Some(_)) => scope.source != 0 && self.id() == 0,
            (BASELINE, Some(_)) => scope.source != 0 && scope.target != 0 && self.id() == 0,
            (_, Some(directions)) if scope.source != 0 && scope.target != 0 && self.id() != 0 => {
                match (route, tag) {
                    (_, REQUEST) | (Route::Text, ACCEPT) => directions.send,
                    (_, OFFER) | (Route::Image, IMAGE_DATA | WITHDRAW) => directions.receive,
                    (Route::Text, REJECT) => true, // negative receipt also ends a request
                    (Route::Image, ACCEPT | REJECT) => directions.send,
                    _ => false,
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
            if tag == IMAGE_DATA {
                // No allocation for a stale body, a duplicate body, or one
                // that is not covered by the receiver's current request.
                if *credit != Some(self.id()) {
                    return Ok(());
                }
                *credit = None;
            }
            self.payload = Some(vec![0; len]);
        }
        Ok(())
    }

    fn decode(self, commit: u8, route: Route) -> Result<(Scope, Message), TextError> {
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
            tag if route == Route::Image => Message::Image(match tag {
                OFFER => ImageFrame::Offer(id),
                REQUEST => ImageFrame::Request(id),
                WITHDRAW => ImageFrame::Withdraw(id),
                IMAGE_DATA => ImageFrame::Data { id, png: payload },
                ACCEPT | REJECT => ImageFrame::Ack {
                    id,
                    accepted: tag == ACCEPT,
                },
                _ => return Err(TextError),
            }),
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
    route: Route,
    credit: Option<u64>,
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
    pub fn new(
        streams: (SendStream, RecvStream),
        session: SessionId,
        route: Route,
    ) -> Result<Self, TextError> {
        let (send, receive) = streams;
        send.set_priority(if route == Route::Image { -1 } else { 0 })
            .map_err(|_| TextError)?;
        Ok(Self {
            send,
            receive,
            session,
            route,
            credit: None,
            out: VecDeque::new(),
            input: Packet::empty(),
        })
    }

    pub fn revoke(&mut self) {
        self.credit = None;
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

    pub fn cancel_image_send(&mut self) {
        self.out.retain_mut(|packet| {
            if packet.header[3] != IMAGE_DATA {
                return true;
            }
            packet.payload = None;
            packet.used != 0
        });
    }

    pub fn cancel_image_receive(&mut self) {
        self.credit = None;
        if self.input.used >= HEADER && self.input.header[3] == IMAGE_DATA {
            self.input.payload = None;
        }
    }

    pub fn expect_image(&mut self, id: u64) {
        self.cancel_image_receive();
        self.credit = Some(id);
    }

    pub fn queue(&mut self, scope: Scope, message: Message) -> Result<(), TextError> {
        if self.out.len() >= QUEUE_LIMIT {
            return Err(TextError);
        }
        self.out
            .push_back(Packet::encode(self.session, scope, message, self.route)?);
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
        let mut budget = if self.route == Route::Image {
            IMAGE_READ_BUDGET
        } else {
            usize::MAX
        };
        loop {
            if budget == 0 {
                return Ok(None);
            }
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
            let limit = buffer.len().min(budget);
            match self.receive.poll_read(&mut cx, &mut buffer[..limit]) {
                Poll::Pending => return Ok(None),
                Poll::Ready(Err(_) | Ok(0)) => return Err(TextError),
                Poll::Ready(Ok(n)) => {
                    packet.used += n;
                    budget -= n;
                }
            }
            packet
                .deadline
                .get_or_insert_with(|| Instant::now() + IO_LIMIT);
            if packet.used == HEADER {
                packet.admit(
                    self.session,
                    consent,
                    inbound,
                    baselined,
                    self.route,
                    &mut self.credit,
                )?;
            } else if packet.used > end {
                let packet = std::mem::replace(packet, Packet::empty());
                return packet.decode(commit[0], self.route).map(Some);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_credit_allows_one_current_body_not_wrong_version_oversize_or_stale() {
        let scope = Scope {
            generation: 1,
            source: 2,
            target: 1,
        };
        let directions = Directions {
            send: false,
            receive: true,
        };
        let mut credit = Some(7);
        let make = |id, size| {
            Packet::encode(
                [1; 16],
                scope,
                Message::Image(ImageFrame::Data {
                    id,
                    png: vec![1; size],
                }),
                Route::Image,
            )
        };
        let admit = |packet: &mut Packet, scope, credit: &mut Option<u64>| {
            packet.admit([1; 16], Some(directions), scope, true, Route::Image, credit)
        };
        assert!(make(7, 0).is_err());
        assert!(make(7, MAX_IMAGE_BYTES + 1).is_err());
        assert!(make(0, 1).is_err());
        for (id, current) in [(8, Some(scope)), (7, None)] {
            let mut p = make(id, 1).unwrap();
            p.payload = None;
            admit(&mut p, current, &mut credit).unwrap();
            assert!(p.payload.is_none() && credit == Some(7));
        }
        let mut p = make(7, 1).unwrap();
        p.payload = None;
        p.header[2] = 2;
        assert!(admit(&mut p, Some(scope), &mut credit).is_err());
        p.header[2] = 1;
        p.header[52..].copy_from_slice(&((MAX_IMAGE_BYTES + 1) as u32).to_be_bytes());
        assert!(admit(&mut p, Some(scope), &mut credit).is_err());
        p.header[52..].copy_from_slice(&1u32.to_be_bytes());
        admit(&mut p, Some(scope), &mut credit).unwrap();
        assert!(p.payload.is_some() && credit.is_none());
        assert!(matches!(
            p.decode(0, Route::Image).unwrap().1,
            Message::Aborted
        ));
        let mut duplicate = make(7, 1).unwrap();
        duplicate.payload = None;
        admit(&mut duplicate, Some(scope), &mut credit).unwrap();
        assert!(duplicate.payload.is_none());
    }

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
                Route::Text,
            )
        };
        assert!(make("a\0b".into()).is_err());
        assert!(make("x".repeat(MAX_CLIPBOARD_TEXT_BYTES as usize + 1)).is_err());
        for byte in [0, 0xff] {
            let mut packet = make("a".into()).unwrap();
            packet.payload = Some(vec![byte]);
            assert!(packet.decode(1, Route::Text).is_err());
        }
        assert!(make("a".into()).unwrap().decode(2, Route::Text).is_err());
    }
}
