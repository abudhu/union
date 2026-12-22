use sha2::{Digest, Sha256};

use super::{Entry, FileError, Kind, Limits};

pub(super) const RECORD_MAX: usize = Limits::CHUNK + 13;
pub(super) type Hash = [u8; 32];

pub(super) enum Record {
    Idle,
    Begin {
        offer: u64,
        count: u32,
        bytes: u64,
    },
    Entries {
        offer: u64,
        page: Vec<u8>,
    },
    End {
        offer: u64,
        hash: Hash,
    },
    Accept(u64),
    SenderCancel(u64),
    ReceiverCancel(u64),
    Chunk {
        offer: u64,
        file: u32,
        data: Vec<u8>,
    },
    FileEnd {
        offer: u64,
        file: u32,
        hash: Hash,
    },
    Finish(u64),
    Verified(u64),
}

impl Record {
    pub(super) fn idle(&self) -> bool {
        matches!(self, Self::Idle)
    }

    pub(super) fn encode(self) -> Vec<u8> {
        match self {
            Self::Idle => vec![0],
            Self::Begin {
                offer,
                count,
                bytes,
            } => {
                let mut buf = base(1, offer, 12);
                buf.extend(count.to_be_bytes());
                buf.extend(bytes.to_be_bytes());
                buf
            }
            Self::Entries { offer, page } => append(2, offer, 0, &page),
            Self::End { offer, hash } => append(3, offer, 0, &hash),
            Self::Accept(offer) => base(4, offer, 0),
            Self::SenderCancel(offer) => base(5, offer, 0),
            Self::ReceiverCancel(offer) => base(6, offer, 0),
            Self::Chunk { offer, file, data } => append(7, offer, file, &data),
            Self::FileEnd { offer, file, hash } => append(8, offer, file, &hash),
            Self::Finish(offer) => base(9, offer, 0),
            Self::Verified(offer) => base(10, offer, 0),
        }
    }

    pub(super) fn decode(mut buf: Vec<u8>) -> Result<Self, FileError> {
        let (&tag, rest) = buf.split_first().ok_or(FileError::Protocol)?;
        if tag == 0 && rest.is_empty() {
            return Ok(Self::Idle);
        }
        let (id, rest) = rest.split_at_checked(8).ok_or(FileError::Protocol)?;
        let offer = u64::from_be_bytes(id.try_into().unwrap());
        if offer == 0 {
            return Err(FileError::Protocol);
        }
        Ok(match (tag, rest.len()) {
            (1, 12) => Self::Begin {
                offer,
                count: u32::from_be_bytes(rest[..4].try_into().unwrap()),
                bytes: u64::from_be_bytes(rest[4..].try_into().unwrap()),
            },
            (2, n) if (1..=Limits::CHUNK).contains(&n) => {
                buf.drain(..9);
                Self::Entries { offer, page: buf }
            }
            (3, 32) => Self::End {
                offer,
                hash: rest.try_into().unwrap(),
            },
            (4, 0) => Self::Accept(offer),
            (5, 0) => Self::SenderCancel(offer),
            (6, 0) => Self::ReceiverCancel(offer),
            (7, n) if (5..=Limits::CHUNK + 4).contains(&n) => {
                let file = file_id(rest)?;
                buf.drain(..13);
                Self::Chunk {
                    offer,
                    file,
                    data: buf,
                }
            }
            (8, 36) => Self::FileEnd {
                offer,
                file: file_id(rest)?,
                hash: rest[4..].try_into().unwrap(),
            },
            (9, 0) => Self::Finish(offer),
            (10, 0) => Self::Verified(offer),
            _ => return Err(FileError::Protocol),
        })
    }
}

fn base(tag: u8, offer: u64, extra: usize) -> Vec<u8> {
    let mut buf = Vec::with_capacity(9 + extra);
    buf.push(tag);
    buf.extend(offer.to_be_bytes());
    buf
}

fn append(tag: u8, offer: u64, file: u32, data: &[u8]) -> Vec<u8> {
    let mut buf = base(tag, offer, data.len() + if file == 0 { 0 } else { 4 });
    if file != 0 {
        buf.extend(file.to_be_bytes());
    }
    buf.extend(data);
    buf
}

fn file_id(rest: &[u8]) -> Result<u32, FileError> {
    let id = u32::from_be_bytes(rest[..4].try_into().unwrap());
    if id == 0 {
        Err(FileError::Protocol)
    } else {
        Ok(id)
    }
}

const ENTRY_HEADER: usize = 19;

pub(super) fn page(entries: &[Entry]) -> (usize, Vec<u8>) {
    let mut buf = Vec::new();
    let mut consumed = 0;
    for e in entries {
        if buf.len() + ENTRY_HEADER + e.name.len() > Limits::CHUNK {
            break;
        }
        buf.extend(e.id.to_be_bytes());
        buf.extend(e.parent.to_be_bytes());
        buf.push(if e.kind == Kind::File { 1 } else { 0 });
        buf.extend(e.bytes.to_be_bytes());
        buf.extend((e.name.len() as u16).to_be_bytes());
        buf.extend(e.name.as_bytes());
        consumed += 1;
    }
    (consumed, buf)
}

pub(super) fn add_page(
    out: &mut Vec<Entry>,
    mut page: &[u8],
    count: usize,
) -> Result<(), FileError> {
    while !page.is_empty() {
        if out.len() == count {
            return Err(FileError::Protocol);
        }
        let (header, rest) = page
            .split_at_checked(ENTRY_HEADER)
            .ok_or(FileError::Protocol)?;
        let len = u16::from_be_bytes(header[17..19].try_into().unwrap()) as usize;
        if !(1..=Limits::NAME).contains(&len) {
            return Err(FileError::Protocol);
        }
        let (name, remaining) = rest.split_at_checked(len).ok_or(FileError::Protocol)?;
        out.push(Entry {
            id: u32::from_be_bytes(header[..4].try_into().unwrap()),
            parent: u32::from_be_bytes(header[4..8].try_into().unwrap()),
            kind: match header[8] {
                0 => Kind::Directory,
                1 => Kind::File,
                _ => return Err(FileError::Protocol),
            },
            bytes: u64::from_be_bytes(header[9..17].try_into().unwrap()),
            name: std::str::from_utf8(name)
                .map_err(|_| FileError::Protocol)?
                .to_owned(),
        });
        page = remaining;
    }
    Ok(())
}

pub(super) fn manifest_hash(offer: u64, count: u32, bytes: u64) -> Sha256 {
    let mut hash = Sha256::new();
    hash.update(b"Union files v1 manifest\0");
    hash.update(offer.to_be_bytes());
    hash.update(count.to_be_bytes());
    hash.update(bytes.to_be_bytes());
    hash
}
