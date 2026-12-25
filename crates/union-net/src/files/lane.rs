use std::{
    num::NonZeroU64,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use quinn::{Connection, RecvStream, SendStream};
use tokio::time::{sleep, timeout};
use union_core::{
    clipboard::Directions,
    drag::{Binding, Event, Gesture, Origin, Outcome, Position, Signal},
    session::SessionInfo,
    wire::{HEADER_LEN, Header, Kind},
};

use super::{
    FileEngine, FileError,
    codec::{RECORD_MAX, Record},
    drag::DragTransfer,
};
use crate::Role;

#[cfg(test)]
mod drag_tests;
#[cfg(test)]
mod tests;

const STARTUP: Duration = Duration::from_secs(15);
pub(super) const TURN: Duration = Duration::from_secs(3);
const IDLE: Duration = Duration::from_millis(40);
const RESET: u32 = 0x112;
const HELLO_LEN: usize = 29;
// Event + origin + offer + source serial + eight event-specific bytes.
const SIGNAL_LEN: usize = 26;

#[derive(Clone, Copy)]
pub(crate) enum Purpose {
    Clipboard,
    DragCopy,
}

struct Turn {
    file: Record,
    signal: Option<Signal>,
}

impl Turn {
    fn idle(&self) -> bool {
        self.file.idle() && self.signal.is_none()
    }
}

enum Exchange<'a> {
    Clipboard(&'a mut FileEngine),
    Drag(&'a mut DragTransfer),
}

impl Exchange<'_> {
    fn directions(&self) -> Directions {
        match self {
            Self::Clipboard(engine) => engine.directions(),
            Self::Drag(transfer) => transfer.directions(),
        }
    }

    fn outbound(&mut self, sequence: u64) -> Turn {
        let (file, signal) = match self {
            Self::Clipboard(engine) => (engine.outbound(), None),
            Self::Drag(transfer) => transfer.outbound(sequence),
        };
        Turn { file, signal }
    }

    fn inbound(&mut self, turn: Turn, sequence: u64) -> Result<(), FileError> {
        match self {
            Self::Clipboard(engine) => engine.inbound(turn.file),
            Self::Drag(transfer) => transfer.inbound(turn.file, turn.signal, sequence),
        }
    }
}

/// Exactly one host-initiated bidi, granted by an opted-in client only.
/// The DU/1 acceptor only receives client-initiated streams; neither this
/// lane nor its worker competes with the video owner's uni acceptor.
pub struct FileLane {
    link: Connection,
    valid: Arc<AtomicBool>,
    role: Role,
    info: SessionInfo,
    permissions: Directions,
    purpose: Purpose,
    negotiated: Option<Directions>,
    stream: Option<Pipe>,
    turn: u64,
    idle: bool,
}

pub struct FilePermit(Connection, Arc<AtomicBool>);

impl FilePermit {
    /// Permanently revoke this admission's file effects.
    pub fn revoke(&self) {
        self.1.store(false, Ordering::Release);
    }

    pub fn is_live(&self) -> bool {
        self.1.load(Ordering::Acquire) && self.0.close_reason().is_none()
    }
}

struct Pipe(SendStream, RecvStream);
impl Drop for Pipe {
    fn drop(&mut self) {
        let _ = self.0.reset(RESET.into());
        let _ = self.1.stop(RESET.into());
    }
}

impl FileLane {
    pub(crate) fn claim(
        link: Connection,
        valid: Arc<AtomicBool>,
        role: Role,
        info: SessionInfo,
        permissions: Directions,
        purpose: Purpose,
    ) -> Self {
        if role == Role::Client {
            link.set_max_concurrent_bi_streams(1u32.into());
        }
        Self {
            link,
            valid,
            role,
            info,
            permissions,
            purpose,
            negotiated: None,
            stream: None,
            turn: 0,
            idle: false,
        }
    }

    pub fn is_live(&self) -> bool {
        self.valid.load(Ordering::Acquire) && self.link.close_reason().is_none()
    }

    pub fn permit(&self) -> FilePermit {
        FilePermit(self.link.clone(), self.valid.clone())
    }

    pub(super) fn drag_info(&self) -> Option<(SessionInfo, Origin)> {
        matches!(self.purpose, Purpose::DragCopy).then_some((
            self.info,
            match self.role {
                Role::Host => Origin::Host,
                Role::Client => Origin::Client,
            },
        ))
    }

    pub(super) fn drag_live(&self) -> bool {
        self.is_live() && self.stream.is_some()
    }

    pub(super) fn retire(&mut self) {
        self.valid.store(false, Ordering::Release);
        self.stream = None;
    }

    /// Establish version, exact session/generation and bilateral directions.
    /// No manifest or clipboard operation is allowed before this completes.
    pub async fn negotiate(&mut self) -> Result<Directions, FileError> {
        if !self.is_live() || self.stream.is_some() {
            return Err(FileError::Unavailable);
        }
        let role = self.role;
        let hello = self.hello();
        let (pipe, peer) = timeout(STARTUP, async {
            let (send, receive) = match role {
                Role::Host => self.link.open_bi().await,
                Role::Client => self.link.accept_bi().await,
            }
            .map_err(|_| FileError::Unavailable)?;
            let mut pipe = Pipe(send, receive);
            pipe.0
                .set_priority(-1)
                .map_err(|_| FileError::Unavailable)?;
            let mut peer = [0; HELLO_LEN];
            if role == Role::Host {
                pipe.0
                    .write_all(&hello)
                    .await
                    .map_err(|_| FileError::Unavailable)?;
                pipe.1
                    .read_exact(&mut peer)
                    .await
                    .map_err(|_| FileError::Unavailable)?;
            } else {
                pipe.1
                    .read_exact(&mut peer)
                    .await
                    .map_err(|_| FileError::Unavailable)?;
                self.peer_directions(&peer)?;
                pipe.0
                    .write_all(&hello)
                    .await
                    .map_err(|_| FileError::Unavailable)?;
            }
            Ok::<_, FileError>((pipe, peer))
        })
        .await
        .map_err(|_| FileError::Timeout)??;
        let directions = self.peer_directions(&peer)?;
        if !self.is_live() || !directions.enabled() {
            return Err(FileError::Unavailable);
        }
        self.stream = Some(pipe);
        self.negotiated = Some(directions);
        Ok(directions)
    }

    fn hello(&self) -> [u8; HELLO_LEN] {
        let mut b = [0; HELLO_LEN];
        b[..4].copy_from_slice(match self.purpose {
            Purpose::Clipboard => b"UF\x01\x08",
            // Legacy drag lanes have no authority framing; don't downgrade.
            Purpose::DragCopy => b"UD\x01\x08",
        });
        b[4..20].copy_from_slice(&self.info.session);
        b[20..28].copy_from_slice(&self.info.generation.to_be_bytes());
        b[28] = u8::from(self.permissions.send) | (u8::from(self.permissions.receive) << 1);
        b
    }

    fn peer_directions(&self, b: &[u8; HELLO_LEN]) -> Result<Directions, FileError> {
        if b[..28] != self.hello()[..28] || !(1..=3).contains(&b[28]) {
            return Err(FileError::Protocol);
        }
        Ok(Directions {
            send: self.permissions.send && b[28] & 2 != 0,
            receive: self.permissions.receive && b[28] & 1 != 0,
        })
    }

    pub async fn exchange(
        &mut self,
        engine: &mut FileEngine,
        allowed: impl Fn() -> bool,
    ) -> Result<(), FileError> {
        if !matches!(self.purpose, Purpose::Clipboard) {
            return Err(FileError::Unavailable);
        }
        self.exchange_turn(Exchange::Clipboard(engine), &allowed)
            .await
    }

    pub(super) async fn exchange_drag(
        &mut self,
        transfer: &mut DragTransfer,
        allowed: impl Fn() -> bool,
    ) -> Result<(), FileError> {
        debug_assert!(matches!(self.purpose, Purpose::DragCopy));
        self.exchange_turn(Exchange::Drag(transfer), &allowed).await
    }

    /// One stop-and-wait turn, optionally carrying a single bounded drag
    /// signal. No control/video owner awaits this operation.
    async fn exchange_turn(
        &mut self,
        mut exchange: Exchange<'_>,
        allowed: &impl Fn() -> bool,
    ) -> Result<(), FileError> {
        if self.negotiated != Some(exchange.directions()) {
            return Err(FileError::Unavailable);
        }
        self.check(allowed)?;
        let mut pipe = self.stream.take().ok_or(FileError::Unavailable)?;
        if self.role == Role::Client && self.idle {
            sleep(IDLE).await;
        }
        self.check(allowed)?;
        let (out_idle, in_idle) = if self.role == Role::Client {
            let sent = self.send_turn(&mut pipe, &mut exchange, allowed).await?;
            let received = self.receive_turn(&mut pipe, &mut exchange, allowed).await?;
            (sent, received)
        } else {
            let received = self.receive_turn(&mut pipe, &mut exchange, allowed).await?;
            let sent = self.send_turn(&mut pipe, &mut exchange, allowed).await?;
            (sent, received)
        };
        if matches!(self.purpose, Purpose::DragCopy) {
            self.check(allowed)?;
        }
        self.idle = out_idle && in_idle;
        self.turn = self.turn.checked_add(1).ok_or(FileError::Protocol)?;
        self.stream = Some(pipe);
        Ok(())
    }

    async fn send_turn(
        &self,
        pipe: &mut Pipe,
        exchange: &mut Exchange<'_>,
        allowed: &impl Fn() -> bool,
    ) -> Result<bool, FileError> {
        let out = exchange.outbound(self.turn);
        let idle = out.idle();
        self.check(allowed)?;
        timeout(
            TURN,
            write_turn(pipe, self.info.generation, self.turn, self.purpose, out),
        )
        .await
        .map_err(|_| FileError::Timeout)??;
        Ok(idle)
    }

    async fn receive_turn(
        &self,
        pipe: &mut Pipe,
        exchange: &mut Exchange<'_>,
        allowed: &impl Fn() -> bool,
    ) -> Result<bool, FileError> {
        let incoming = timeout(TURN, read_turn(pipe, self.info, self.turn, self.purpose))
            .await
            .map_err(|_| FileError::Timeout)??;
        let idle = incoming.idle();
        self.check(allowed)?;
        exchange.inbound(incoming, self.turn)?;
        Ok(idle)
    }

    fn check(&self, allowed: &impl Fn() -> bool) -> Result<(), FileError> {
        if self.is_live() && allowed() {
            Ok(())
        } else {
            Err(FileError::Unavailable)
        }
    }
}

impl Drop for FileLane {
    fn drop(&mut self) {
        self.valid.store(false, Ordering::Release);
        if self.role == Role::Client {
            self.link.set_max_concurrent_bi_streams(0u32.into());
        }
    }
}

async fn write_turn(
    pipe: &mut Pipe,
    generation: u64,
    sequence: u64,
    purpose: Purpose,
    turn: Turn,
) -> Result<(), FileError> {
    let encoded;
    let body: &[u8] = if turn.file.idle() {
        &[0]
    } else {
        encoded = turn.file.encode();
        &encoded
    };
    let mut prefix = [0; HEADER_LEN + SIGNAL_LEN];
    let signal_len = match (purpose, turn.signal) {
        (Purpose::DragCopy, Some(signal)) => {
            prefix[HEADER_LEN..].copy_from_slice(&encode_signal(signal));
            SIGNAL_LEN
        }
        (Purpose::DragCopy, None) => 1,
        (Purpose::Clipboard, _) => 0,
    };
    let header = Header::new(
        Kind::File,
        generation,
        sequence,
        (signal_len + body.len()) as u32,
    )
    .and_then(|h| h.encode())
    .map_err(|_| FileError::Protocol)?;
    prefix[..HEADER_LEN].copy_from_slice(&header);
    pipe.0
        .write_all(&prefix[..HEADER_LEN + signal_len])
        .await
        .map_err(|_| FileError::Unavailable)?;
    pipe.0
        .write_all(body)
        .await
        .map_err(|_| FileError::Unavailable)
}

async fn read_turn(
    pipe: &mut Pipe,
    info: SessionInfo,
    sequence: u64,
    purpose: Purpose,
) -> Result<Turn, FileError> {
    let mut header = [0; HEADER_LEN];
    pipe.1
        .read_exact(&mut header)
        .await
        .map_err(|_| FileError::Unavailable)?;
    let header = Header::decode(&header).map_err(|_| FileError::Protocol)?;
    let mut len = header.payload_len as usize;
    let drag = matches!(purpose, Purpose::DragCopy);
    let max = RECORD_MAX + if drag { SIGNAL_LEN } else { 0 };
    if header.kind != Kind::File
        || header.generation != info.generation
        || header.sequence != sequence
        || len < if drag { 2 } else { 1 }
        || len > max
    {
        return Err(FileError::Protocol);
    }
    let signal = if drag {
        let mut buf = [0; SIGNAL_LEN];
        pipe.1
            .read_exact(&mut buf[..1])
            .await
            .map_err(|_| FileError::Unavailable)?;
        if buf[0] == 0 {
            len -= 1;
            None
        } else {
            if len <= SIGNAL_LEN {
                return Err(FileError::Protocol);
            }
            pipe.1
                .read_exact(&mut buf[1..])
                .await
                .map_err(|_| FileError::Unavailable)?;
            len -= SIGNAL_LEN;
            Some(decode_signal(buf, info).ok_or(FileError::Protocol)?)
        }
    } else {
        None
    };
    let file = match len {
        1 => {
            let mut idle = [0; 1];
            pipe.1
                .read_exact(&mut idle)
                .await
                .map_err(|_| FileError::Unavailable)?;
            if idle != [0] {
                return Err(FileError::Protocol);
            }
            Record::Idle
        }
        2..=RECORD_MAX => {
            let mut body = vec![0; len];
            pipe.1
                .read_exact(&mut body)
                .await
                .map_err(|_| FileError::Unavailable)?;
            Record::decode(body)?
        }
        _ => return Err(FileError::Protocol),
    };
    Ok(Turn { file, signal })
}

fn encode_signal(signal: Signal) -> [u8; SIGNAL_LEN] {
    let mut b = [0; SIGNAL_LEN];
    b[0] = match signal.event {
        Event::Bind => 1,
        Event::Position(position) => {
            b[18..20].copy_from_slice(&position.x.to_be_bytes());
            b[20..22].copy_from_slice(&position.y.to_be_bytes());
            2
        }
        Event::Ready(after) => {
            b[18..26].copy_from_slice(&after.unwrap_or(u64::MAX).to_be_bytes());
            3
        }
        Event::Release => 4,
        Event::Cancel => 5,
        Event::Complete(Outcome::Copied) => 6,
        Event::Complete(Outcome::Failed) => 7,
    };
    b[1] = match signal.binding.origin {
        Origin::Host => 1,
        Origin::Client => 2,
    };
    b[2..10].copy_from_slice(&signal.binding.offer.get().to_be_bytes());
    b[10..18].copy_from_slice(&signal.binding.source.serial.get().to_be_bytes());
    b
}

fn decode_signal(b: [u8; SIGNAL_LEN], info: SessionInfo) -> Option<Signal> {
    let event = match (b[0], b[18..] == [0; 8]) {
        (1, true) => Event::Bind,
        (2, _) if b[22..] == [0; 4] => Event::Position(Position {
            x: u16::from_be_bytes(b[18..20].try_into().unwrap()),
            y: u16::from_be_bytes(b[20..22].try_into().unwrap()),
        }),
        (3, _) => {
            let after = u64::from_be_bytes(b[18..26].try_into().unwrap());
            Event::Ready((after != u64::MAX).then_some(after))
        }
        (4, true) => Event::Release,
        (5, true) => Event::Cancel,
        (6, true) => Event::Complete(Outcome::Copied),
        (7, true) => Event::Complete(Outcome::Failed),
        _ => return None,
    };
    let origin = match b[1] {
        1 => Origin::Host,
        2 => Origin::Client,
        _ => return None,
    };
    // Session and generation are already pinned by the hello and turn header.
    let binding = Binding {
        source: Gesture {
            session: info.session,
            generation: info.generation,
            serial: NonZeroU64::new(u64::from_be_bytes(b[10..18].try_into().unwrap()))?,
        },
        offer: NonZeroU64::new(u64::from_be_bytes(b[2..10].try_into().unwrap()))?,
        origin,
    };
    Some(Signal { binding, event })
}

#[cfg(test)]
async fn read(pipe: &mut Pipe, generation: u64, sequence: u64) -> Result<Record, FileError> {
    let info = SessionInfo {
        session: [0; 16],
        generation,
        capabilities: 0,
    };
    Ok(read_turn(pipe, info, sequence, Purpose::Clipboard)
        .await?
        .file)
}
