use std::{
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
    session::SessionInfo,
    wire::{HEADER_LEN, Header, Kind},
};

use super::{
    FileEngine, FileError,
    codec::{RECORD_MAX, Record},
};
use crate::Role;

#[cfg(test)]
mod drag_tests;
#[cfg(test)]
mod tests;

const STARTUP: Duration = Duration::from_secs(15);
const TURN: Duration = Duration::from_secs(3);
const IDLE: Duration = Duration::from_millis(40);
const RESET: u32 = 0x112;
const HELLO_LEN: usize = 29;

#[derive(Clone, Copy)]
pub(crate) enum Purpose {
    Clipboard = 1,
    DragCopy = 2,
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

    pub(super) fn drag_info(&self) -> Option<SessionInfo> {
        matches!(self.purpose, Purpose::DragCopy).then_some(self.info)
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
        b[..4].copy_from_slice(&[b'U', b'F', self.purpose as u8, 0x08]);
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

    /// One stop-and-wait turn. A peer must process record N before releasing
    /// record N+1; a withheld receipt cannot grow our Quinn credit use. The
    /// largest turn (8 KiB chunk plus identifiers) is below either peer's
    /// per-stream window. No control/video owner ever awaits this operation.
    /// Any error is terminal for this optional lane; drop it and its engine.
    pub async fn exchange(
        &mut self,
        engine: &mut FileEngine,
        allowed: impl Fn() -> bool,
    ) -> Result<(), FileError> {
        if self.negotiated != Some(engine.directions()) {
            return Err(FileError::Unavailable);
        }
        self.check(&allowed)?;
        let mut pipe = self.stream.take().ok_or(FileError::Unavailable)?;
        let result = self.exchange_inner(&mut pipe, engine, &allowed).await;
        if result.is_ok() {
            self.stream = Some(pipe);
        }
        result
    }

    async fn exchange_inner(
        &mut self,
        pipe: &mut Pipe,
        engine: &mut FileEngine,
        allowed: &impl Fn() -> bool,
    ) -> Result<(), FileError> {
        let generation = self.info.generation;
        let sequence = self.turn;
        if self.role == Role::Client && self.idle {
            sleep(IDLE).await;
        }
        self.check(allowed)?;
        let (out_idle, in_idle) = if self.role == Role::Client {
            let out = engine.outbound();
            let out_idle = out.idle();
            self.check(allowed)?;
            timeout(TURN, write(pipe, generation, sequence, out))
                .await
                .map_err(|_| FileError::Timeout)??;
            let incoming = timeout(TURN, read(pipe, generation, sequence))
                .await
                .map_err(|_| FileError::Timeout)??;
            let in_idle = incoming.idle();
            self.check(allowed)?;
            engine.inbound(incoming)?;
            (out_idle, in_idle)
        } else {
            let incoming = timeout(TURN, read(pipe, generation, sequence))
                .await
                .map_err(|_| FileError::Timeout)??;
            let in_idle = incoming.idle();
            self.check(allowed)?;
            engine.inbound(incoming)?;
            let out = engine.outbound();
            let out_idle = out.idle();
            self.check(allowed)?;
            timeout(TURN, write(pipe, generation, sequence, out))
                .await
                .map_err(|_| FileError::Timeout)??;
            (out_idle, in_idle)
        };
        self.idle = out_idle && in_idle;
        self.turn = sequence.checked_add(1).ok_or(FileError::Protocol)?;
        Ok(())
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

async fn write(
    pipe: &mut Pipe,
    generation: u64,
    sequence: u64,
    record: Record,
) -> Result<(), FileError> {
    let encoded;
    let body: &[u8] = if record.idle() {
        &[0]
    } else {
        encoded = record.encode();
        &encoded
    };
    let header = Header::new(Kind::File, generation, sequence, body.len() as u32)
        .and_then(|h| h.encode())
        .map_err(|_| FileError::Protocol)?;
    pipe.0
        .write_all(&header)
        .await
        .map_err(|_| FileError::Unavailable)?;
    pipe.0
        .write_all(body)
        .await
        .map_err(|_| FileError::Unavailable)
}

async fn read(pipe: &mut Pipe, generation: u64, sequence: u64) -> Result<Record, FileError> {
    let mut header = [0; HEADER_LEN];
    pipe.1
        .read_exact(&mut header)
        .await
        .map_err(|_| FileError::Unavailable)?;
    let header = Header::decode(&header).map_err(|_| FileError::Protocol)?;
    if header.kind != Kind::File
        || header.generation != generation
        || header.sequence != sequence
        || header.payload_len as usize > RECORD_MAX
    {
        return Err(FileError::Protocol);
    }
    if header.payload_len == 1 {
        let mut idle = [0; 1];
        pipe.1
            .read_exact(&mut idle)
            .await
            .map_err(|_| FileError::Unavailable)?;
        return if idle == [0] {
            Ok(Record::Idle)
        } else {
            Err(FileError::Protocol)
        };
    }
    let mut body = vec![0; header.payload_len as usize];
    pipe.1
        .read_exact(&mut body)
        .await
        .map_err(|_| FileError::Unavailable)?;
    Record::decode(body)
}
