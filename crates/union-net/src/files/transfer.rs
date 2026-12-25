use std::{
    io::{Read, Write},
    path::PathBuf,
    time::Duration,
};

use sha2::{Digest, Sha256};
use tokio::time::Instant;
use union_core::clipboard::Directions;

use super::{
    Entry, FileError, Kind, Limits, Manifest,
    codec::{self, Hash, Record},
};

#[cfg(test)]
pub(in crate::files) mod tests;

const REVIEW: Duration = Duration::from_secs(90);
const COPY_STALL: Duration = Duration::from_secs(30);
// A 1 GiB offer needs 131,072 full chunks: ~33 minutes at 15 ms per
// turn, or ~3.6 hours at 100 ms. Still bound slow-drip resource retention.
const COPY_LIFETIME: Duration = Duration::from_hours(4);

struct Deadline {
    until: Instant,
    hard: Instant,
}

impl Deadline {
    fn review(now: Instant) -> Self {
        let until = now + REVIEW;
        Self { until, hard: until }
    }

    fn approved(now: Instant) -> Self {
        Self {
            until: now + COPY_STALL,
            hard: now + COPY_LIFETIME,
        }
    }

    fn expired(&self, now: Instant) -> bool {
        now >= self.until
    }

    fn progressed(&mut self, now: Instant) {
        // Both directions expire before dispatch; late progress cannot revive
        // an expired offer. The hard limit never moves.
        debug_assert!(!self.expired(now));
        self.until = (now + COPY_STALL).min(self.hard);
    }
}

/// A local selection (clipboard or drag). No peer-supplied paths reach this
/// interface. Implementations open only entries from the validated manifest.
pub trait Source: Send {
    fn manifest(&self) -> &Manifest;
    fn open(&self, file: u32) -> std::io::Result<Box<dyn ReadSource>>;
    fn verify(&self) -> std::io::Result<()>;
}

pub trait ReadSource: Read + Send {
    /// Recheck the opened source after reading exactly the declared length.
    fn verify(&self) -> std::io::Result<()>;
}

/// A private, exclusive stage. Drop must remove it unless `commit` succeeded.
/// The filesystem must reject aliases even if their wire spellings differ.
pub trait Destination: Send {
    fn create_directory(&mut self, entry: &Entry) -> std::io::Result<()>;
    fn create_file(&mut self, entry: &Entry) -> std::io::Result<Box<dyn WriteDestination>>;
    /// Retain and return only verified local roots (never partial paths).
    fn commit(self: Box<Self>) -> std::io::Result<Vec<PathBuf>>;
}

pub trait WriteDestination: Write + Send {
    fn durable_close(self: Box<Self>) -> std::io::Result<()>;
}

impl WriteDestination for std::fs::File {
    fn durable_close(self: Box<Self>) -> std::io::Result<()> {
        self.sync_all()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Idle,
    Manifest,
    AwaitingApproval,
    Copying,
    Verified,
    Cancelled,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Snapshot {
    pub phase: Phase,
    pub bytes: u64,
    pub total: u64,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            phase: Phase::Idle,
            bytes: 0,
            total: 0,
        }
    }
}

pub struct Offer<'a> {
    pub id: u64,
    pub manifest: &'a Manifest,
}

enum Input {
    Pages {
        count: u32,
        bytes: u64,
        entries: Vec<Entry>,
        hash: Sha256,
    },
    Offered(Manifest),
    Copying(Download),
}

struct Incoming {
    id: u64,
    deadline: Deadline,
    state: Input,
}

struct Download {
    manifest: Manifest,
    stage: Option<Box<dyn Destination>>,
    next: usize,
    file: Option<Writing>,
}

struct Writing {
    dest: Box<dyn WriteDestination>,
    bytes: u64,
    hash: Sha256,
}

impl Download {
    fn directories(&mut self) -> Result<(), FileError> {
        while let Some(e) = self
            .manifest
            .entries()
            .get(self.next)
            .filter(|e| e.kind == Kind::Directory)
        {
            self.stage.as_mut().unwrap().create_directory(e)?;
            self.next += 1;
        }
        Ok(())
    }

    fn check_file(&self, id: u32) -> Result<&Entry, FileError> {
        self.manifest
            .entries()
            .get(self.next)
            .filter(|e| e.id == id && e.kind == Kind::File)
            .ok_or(FileError::Protocol)
    }

    fn ensure_file(&mut self) -> Result<&mut Writing, FileError> {
        if self.file.is_none() {
            let e = &self.manifest.entries()[self.next];
            let file = self.stage.as_mut().unwrap().create_file(e)?;
            self.file = Some(Writing {
                dest: file,
                bytes: 0,
                hash: Sha256::new(),
            });
        }
        Ok(self.file.as_mut().unwrap())
    }

    fn chunk(&mut self, id: u32, data: &[u8]) -> Result<(), FileError> {
        let limit = self.check_file(id)?.bytes;
        let bytes = self.file.as_ref().map_or(0, |f| f.bytes);
        if data.len() as u64 > limit - bytes {
            return Err(FileError::Integrity);
        }
        let file = self.ensure_file()?;
        file.dest.write_all(data)?;
        file.hash.update(data);
        file.bytes += data.len() as u64;
        Ok(())
    }

    fn file_end(&mut self, id: u32, hash: Hash) -> Result<(), FileError> {
        let limit = self.check_file(id)?.bytes;
        let bytes = self.file.as_ref().map_or(0, |f| f.bytes);
        if bytes != limit {
            return Err(FileError::Integrity);
        }
        self.ensure_file()?;
        let file = self.file.take().unwrap();
        if Hash::from(file.hash.finalize()) != hash {
            return Err(FileError::Integrity);
        }
        file.dest.durable_close()?;
        self.next += 1;
        self.directories()
    }
}

// Drop the open file before the stage cleans up (important on Windows).
impl Drop for Download {
    fn drop(&mut self) {
        self.file = None;
    }
}

struct Upload {
    id: u64,
    deadline: Deadline,
    source: Box<dyn Source>,
    state: Output,
    awaiting_progress_receipt: bool,
}

enum Output {
    Begin,
    Pages { next: usize, hash: Sha256 },
    Offered,
    Copying { next: usize, file: Option<Reading> },
    Confirming,
}

struct Reading {
    source: Box<dyn ReadSource>,
    bytes: u64,
    hash: Sha256,
}

impl Upload {
    fn step(&mut self, now: Instant, progress: &mut Snapshot) -> Result<Record, FileError> {
        let id = self.id;
        let entries = self.source.manifest().entries();
        Ok(match &mut self.state {
            Output::Begin => {
                let count = entries.len() as u32;
                let bytes = self.source.manifest().bytes();
                self.state = Output::Pages {
                    next: 0,
                    hash: codec::manifest_hash(id, count, bytes),
                };
                Record::Begin {
                    offer: id,
                    count,
                    bytes,
                }
            }
            Output::Pages { next, hash } if *next < entries.len() => {
                let (count, page) = codec::page(&entries[*next..]);
                *next += count;
                hash.update(&page);
                Record::Entries { offer: id, page }
            }
            Output::Pages { hash, .. } => {
                let hash = std::mem::take(hash).finalize().into();
                self.state = Output::Offered;
                progress.phase = Phase::AwaitingApproval;
                self.deadline = Deadline::review(now);
                Record::End { offer: id, hash }
            }
            Output::Offered | Output::Confirming => Record::Idle,
            Output::Copying { next, file } => {
                let Some(index) = entries[*next..].iter().position(|e| e.kind == Kind::File) else {
                    self.source.verify()?;
                    self.state = Output::Confirming;
                    return Ok(Record::Finish(id));
                };
                *next += index;
                let e = &entries[*next];
                if file.is_none() {
                    *file = Some(Reading {
                        source: self.source.open(e.id)?,
                        bytes: 0,
                        hash: Sha256::new(),
                    });
                }
                let data = file.as_mut().unwrap();
                if data.bytes == e.bytes {
                    if data.source.read(&mut [0; 1])? != 0 {
                        return Err(FileError::Integrity);
                    }
                    data.source.verify()?;
                    let hash = file.take().unwrap().hash.finalize().into();
                    *next += 1;
                    Record::FileEnd {
                        offer: id,
                        file: e.id,
                        hash,
                    }
                } else {
                    let mut chunk =
                        vec![0; (e.bytes - data.bytes).min(Limits::CHUNK as u64) as usize];
                    data.source.read_exact(&mut chunk)?;
                    data.bytes += chunk.len() as u64;
                    progress.bytes += chunk.len() as u64;
                    data.hash.update(&chunk);
                    Record::Chunk {
                        offer: id,
                        file: e.id,
                        data: chunk,
                    }
                }
            }
        })
    }
}

/// One upload and one download at most. A `FileLane` gives each peer at most
/// one record per turn; there is no queue of file chunks or native work.
pub struct FileEngine {
    directions: Directions,
    incoming: Option<Incoming>,
    outgoing: Option<Upload>,
    in_id: u64,
    out_id: u64,
    in_reply: Option<Record>,
    out_reply: Option<Record>,
    received: Option<Vec<PathBuf>>,
    in_status: Snapshot,
    out_status: Snapshot,
}

impl FileEngine {
    pub fn new(directions: Directions) -> Self {
        Self {
            directions,
            incoming: None,
            outgoing: None,
            in_id: 0,
            out_id: 0,
            in_reply: None,
            out_reply: None,
            received: None,
            in_status: Snapshot::default(),
            out_status: Snapshot::default(),
        }
    }

    pub fn directions(&self) -> Directions {
        self.directions
    }
    pub fn upload(&self) -> Snapshot {
        self.out_status
    }
    pub fn download(&self) -> Snapshot {
        self.in_status
    }

    pub fn send(&mut self, source: Box<dyn Source>) -> Result<u64, FileError> {
        if !self.directions.send || self.outgoing.is_some() || self.out_reply.is_some() {
            return Err(FileError::Unavailable);
        }
        self.out_id = self.out_id.checked_add(1).ok_or(FileError::Unavailable)?;
        self.out_status = Snapshot {
            phase: Phase::Manifest,
            total: source.manifest().bytes(),
            bytes: 0,
        };
        self.outgoing = Some(Upload {
            id: self.out_id,
            deadline: Deadline::review(Instant::now()),
            source,
            state: Output::Begin,
            awaiting_progress_receipt: false,
        });
        Ok(self.out_id)
    }

    pub fn offer(&self) -> Option<Offer<'_>> {
        let incoming = self.incoming.as_ref()?;
        let Input::Offered(manifest) = &incoming.state else {
            return None;
        };
        (!incoming.deadline.expired(Instant::now())).then_some(Offer {
            id: incoming.id,
            manifest,
        })
    }

    /// The application calls this for the exact locally approved offer only.
    /// `make` cannot run until the entire manifest was verified.
    pub fn accept(
        &mut self,
        id: u64,
        make: impl FnOnce(&Manifest) -> std::io::Result<Box<dyn Destination>>,
    ) -> Result<(), FileError> {
        if self.offer().is_none_or(|offer| offer.id != id) {
            return Err(FileError::Unavailable);
        }
        let Some(Incoming {
            state: Input::Offered(manifest),
            ..
        }) = self.incoming.take()
        else {
            unreachable!()
        };
        let stage = match make(&manifest) {
            Ok(stage) => stage,
            Err(error) => {
                self.reject_in(id, Phase::Failed);
                return Err(error.into());
            }
        };
        let mut download = Download {
            manifest,
            stage: Some(stage),
            next: 0,
            file: None,
        };
        if let Err(error) = download.directories() {
            self.reject_in(id, Phase::Failed);
            return Err(error);
        }
        self.incoming = Some(Incoming {
            id,
            deadline: Deadline::approved(Instant::now()),
            state: Input::Copying(download),
        });
        self.in_status.phase = Phase::Copying;
        self.in_reply = Some(Record::Accept(id));
        Ok(())
    }

    pub fn cancel_download(&mut self) {
        if let Some(input) = self.incoming.take() {
            self.reject_in(input.id, Phase::Cancelled);
        }
    }

    pub fn cancel_upload(&mut self) {
        if let Some(output) = self.outgoing.take() {
            // A sequence number may be skipped if Begin was never sent.
            if !matches!(output.state, Output::Begin) {
                self.out_reply = Some(Record::SenderCancel(output.id));
            }
            self.out_status.phase = Phase::Cancelled;
        }
    }

    /// Actual clipboard publication (or drag completion) is a local adapter
    /// operation and is never performed by transport. The roots are retained.
    pub fn received(&self) -> Option<&[PathBuf]> {
        self.received.as_deref()
    }
    pub fn take_received(&mut self) -> Option<Vec<PathBuf>> {
        self.received.take()
    }

    fn reject_in(&mut self, id: u64, phase: Phase) {
        self.incoming = None;
        self.in_reply = Some(Record::ReceiverCancel(id));
        self.in_status.phase = phase;
    }

    fn expire(&mut self, now: Instant) {
        if self
            .incoming
            .as_ref()
            .is_some_and(|i| i.deadline.expired(now))
        {
            self.cancel_download();
        }
        if self
            .outgoing
            .as_ref()
            .is_some_and(|o| o.deadline.expired(now))
        {
            self.cancel_upload();
        }
    }

    pub(super) fn outbound(&mut self) -> Record {
        let now = Instant::now();
        self.expire(now);
        if let Some(record) = self.in_reply.take().or_else(|| self.out_reply.take()) {
            return record;
        }
        let Some(upload) = &mut self.outgoing else {
            return Record::Idle;
        };
        match upload.step(now, &mut self.out_status) {
            Ok(record) => {
                upload.awaiting_progress_receipt = matches!(
                    record,
                    Record::Chunk { .. } | Record::FileEnd { .. } | Record::Finish(_)
                );
                record
            }
            Err(_) => {
                let id = upload.id;
                self.outgoing = None;
                self.out_status.phase = Phase::Failed;
                Record::SenderCancel(id)
            }
        }
    }

    pub(super) fn inbound(&mut self, record: Record) -> Result<(), FileError> {
        let now = Instant::now();
        self.expire(now);
        // FileLane admits just one record per exact turn. The next accepted
        // peer turn acknowledges the last send, even if its body is Idle.
        // Neither another Idle nor unacknowledged local I/O can extend it.
        let receipt = self
            .outgoing
            .as_mut()
            .is_some_and(|o| std::mem::take(&mut o.awaiting_progress_receipt));
        self.apply_inbound(record, now)?;
        if receipt && let Some(upload) = &mut self.outgoing {
            upload.deadline.progressed(now);
        }
        Ok(())
    }

    fn apply_inbound(&mut self, record: Record, now: Instant) -> Result<(), FileError> {
        match record {
            Record::Idle => Ok(()),
            Record::Begin {
                offer,
                count,
                bytes,
            } => {
                if !self.directions.receive
                    || offer <= self.in_id
                    || self.incoming.is_some()
                    || count == 0
                    || count as usize > Limits::ENTRIES
                    || bytes > Limits::BYTES
                {
                    return Err(FileError::Protocol);
                }
                self.in_id = offer;
                if self.received.is_some() || self.in_reply.is_some() {
                    self.in_reply = Some(Record::ReceiverCancel(offer));
                    return Ok(());
                }
                self.in_status = Snapshot {
                    phase: Phase::Manifest,
                    bytes: 0,
                    total: bytes,
                };
                self.incoming = Some(Incoming {
                    id: offer,
                    deadline: Deadline::review(now),
                    state: Input::Pages {
                        count,
                        bytes,
                        entries: Vec::with_capacity(count as usize),
                        hash: codec::manifest_hash(offer, count, bytes),
                    },
                });
                Ok(())
            }
            Record::Accept(id) => {
                if let Some(o) = self.outgoing.as_mut().filter(|o| o.id == id) {
                    if !matches!(o.state, Output::Offered) {
                        return Err(FileError::Protocol);
                    }
                    o.state = Output::Copying {
                        next: 0,
                        file: None,
                    };
                    o.deadline = Deadline::approved(now);
                    self.out_status.phase = Phase::Copying;
                    Ok(())
                } else if id <= self.out_id {
                    Ok(())
                } else {
                    Err(FileError::Protocol)
                }
            }
            Record::ReceiverCancel(id) | Record::Verified(id) => {
                if id > self.out_id {
                    return Err(FileError::Protocol);
                }
                if let Some(o) = self.outgoing.as_ref().filter(|o| o.id == id) {
                    let verified = matches!(record, Record::Verified(_));
                    if verified && !matches!(o.state, Output::Confirming) {
                        return Err(FileError::Protocol);
                    }
                    self.outgoing = None;
                    self.out_status.phase = if verified {
                        Phase::Verified
                    } else {
                        Phase::Cancelled
                    };
                }
                Ok(())
            }
            Record::SenderCancel(id) => {
                if id > self.in_id {
                    return Err(FileError::Protocol);
                }
                if self.incoming.as_ref().is_some_and(|i| i.id == id) {
                    self.incoming = None;
                    self.in_reply = None;
                    self.in_status.phase = Phase::Cancelled;
                }
                Ok(())
            }
            Record::Entries { offer, .. }
            | Record::End { offer, .. }
            | Record::Chunk { offer, .. }
            | Record::FileEnd { offer, .. }
            | Record::Finish(offer) => {
                if offer > self.in_id {
                    return Err(FileError::Protocol);
                }
                let Some(mut input) = self.incoming.take() else {
                    return Ok(());
                };
                if input.id != offer {
                    self.incoming = Some(input);
                    return Ok(());
                }
                match self.download_step(&mut input, record, now) {
                    Ok(true) => self.incoming = Some(input),
                    Ok(false) => (),
                    Err(FileError::Protocol) => return Err(FileError::Protocol),
                    Err(_) => self.reject_in(offer, Phase::Failed),
                }
                Ok(())
            }
        }
    }

    fn download_step(
        &mut self,
        input: &mut Incoming,
        record: Record,
        now: Instant,
    ) -> Result<bool, FileError> {
        match (&mut input.state, record) {
            (
                Input::Pages {
                    count,
                    entries,
                    hash,
                    ..
                },
                Record::Entries { page, .. },
            ) => {
                codec::add_page(entries, &page, *count as usize)?;
                hash.update(page);
            }
            (
                Input::Pages {
                    count,
                    bytes,
                    entries,
                    hash,
                },
                Record::End { hash: expected, .. },
            ) => {
                if entries.len() != *count as usize
                    || Hash::from(std::mem::take(hash).finalize()) != expected
                {
                    return Err(FileError::Integrity);
                }
                input.state = Input::Offered(Manifest::validate(std::mem::take(entries), *bytes)?);
                input.deadline = Deadline::review(now);
                self.in_status.phase = Phase::AwaitingApproval;
            }
            (Input::Copying(d), Record::Chunk { file, data, .. }) => {
                d.chunk(file, &data)?;
                self.in_status.bytes += data.len() as u64;
                input.deadline.progressed(now);
            }
            (Input::Copying(d), Record::FileEnd { file, hash, .. }) => {
                d.file_end(file, hash)?;
                input.deadline.progressed(now);
            }
            (Input::Copying(d), Record::Finish(id)) => {
                if d.next != d.manifest.entries().len() || d.file.is_some() {
                    return Err(FileError::Integrity);
                }
                self.received = Some(d.stage.take().unwrap().commit()?);
                self.in_reply = Some(Record::Verified(id));
                self.in_status.phase = Phase::Verified;
                return Ok(false);
            }
            _ => return Err(FileError::Protocol),
        }
        Ok(true)
    }
}
