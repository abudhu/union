//! Bounded framing and a closed, allocation-free control vocabulary.
use crate::PROTOCOL_VERSION;

use crate::lease::{Key, MouseButton};
use serde::{Deserialize, Serialize};

pub const MAX_CONTROL_BODY: usize = 64;
pub const CAP_VIDEO: u32 = 1;
pub const CAP_INPUT: u32 = 2;
/// Independent bulk framing only; does not grant source or destination access.
pub const CAP_BULK: u32 = 4;
pub(crate) const SESSION_CAPABILITIES: u32 = CAP_VIDEO | CAP_INPUT | CAP_BULK;
pub const MAX_CLIPBOARD_TEXT_BYTES: u32 = 32 * 1024;
pub const MAX_OFFER_FILE_BYTES: u32 = 1024 * 1024 * 1024;
pub type SessionId = [u8; 16];
pub type InstanceId = [u8; 16];

/// Identifies the particular text write that a physical paste follows.
/// Scoped to the control frame's session, generation and current input lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasteStamp {
    pub source: u64,
    pub target: u64,
    pub id: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardFormat {
    Utf8,
    Files,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DragPhase {
    Offered,
    Ready,
    Committed,
    Cancelled,
}

/// Minimum full trial and maximum read-only view duration.
pub const FULL_VIEW_SECONDS: u64 = 60;
/// Includes time to close the lid before ten minutes of sustained use.
pub const MAX_CONTROL_SECONDS: u64 = 720;
pub const CONTROL_ADMISSION_SECONDS: u64 = 120;

/// Host-only evidence for an explicitly admitted view. This carries no authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewFinished {
    pub session: SessionId,
    pub requested_seconds: u64,
    pub capture_elapsed_us: u64,
    pub frames_published: u64,
}

impl ViewFinished {
    pub fn is_full_trial(self) -> bool {
        (FULL_VIEW_SECONDS..=MAX_CONTROL_SECONDS).contains(&self.requested_seconds)
            && self.capture_elapsed_us >= self.requested_seconds * 1_000_000
            && self.frames_published >= 2
    }
}

/// Host-to-client outcome for a continuous input receiver.
/// These acknowledge a lease transition, not native OS delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputReceipt {
    Renewed(u64),
    Released(u64),
    /// Retired lease and inclusive pre-interruption video capture watermark.
    DesktopPaused(u64, u64),
    /// Same watermark with no host lease to retire.
    DesktopUnavailable(u64),
    /// Local outcome of a matching host CancelAcquire, never a bare wire receipt.
    #[serde(skip)]
    PictureUnavailable,
}

/// System pointers or a lease-local warning. Never carries coordinates,
/// a process identity, bitmap or cursor handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum CursorShape {
    Arrow = 1,
    Text,
    Hand,
    Cross,
    Horizontal,
    Vertical,
    /// Repeated settled Windows positions differ from the requested point.
    /// Advisory only; not evidence of elevation or permission to inject.
    Unconfirmed,
}

/// Variant order and field order are protocol v1. Never silently reorder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Control {
    Hello {
        version: u16,
        capabilities: u32,
    },
    Heartbeat {
        session: SessionId,
        lease_id: u64,
    },
    Acquire {
        session: SessionId,
        request_id: u64,
    },
    AcquireAck {
        session: SessionId,
        request_id: u64,
        lease_id: u64,
    },
    Release {
        session: SessionId,
        lease_id: u64,
    },
    Key {
        session: SessionId,
        lease_id: u64,
        key: Key,
        pressed: bool,
    },
    Button {
        session: SessionId,
        lease_id: u64,
        button: MouseButton,
        pressed: bool,
    },
    Pointer {
        session: SessionId,
        lease_id: u64,
        x: i32,
        y: i32,
    },
    Pause {
        session: SessionId,
    },
    Open {
        version: u16,
        instance: InstanceId,
        capabilities: u32,
    },
    Welcome {
        version: u16,
        instance: InstanceId,
        session: SessionId,
        capabilities: u32,
    },
    /// Client cancellation, or an interactive host declining this exact
    /// request while the picture is unavailable.
    CancelAcquire {
        session: SessionId,
        request_id: u64,
    },
    /// Metadata only. Valid shape never grants clipboard or filesystem access.
    ClipboardOffer {
        session: SessionId,
        offer_id: u64,
        format: ClipboardFormat,
        bytes: u32,
    },
    ClipboardAck {
        session: SessionId,
        offer_id: u64,
        accepted: bool,
    },
    TransferAuthorize {
        session: SessionId,
        offer_id: u64,
        ticket_id: u64,
    },
    DragState {
        session: SessionId,
        ticket_id: u64,
        phase: DragPhase,
    },
    /// Host announces an exact successor in a frame of the previous generation.
    GenerationChanged {
        session: SessionId,
        generation: u64,
    },
    ViewFinished(ViewFinished),
    InputReceipt {
        session: SessionId,
        receipt: InputReceipt,
    },
    Text {
        session: SessionId,
        lease_id: u64,
        scalar: u32,
    },
    Wheel {
        session: SessionId,
        lease_id: u64,
        dx: i32,
        dy: i32,
    },
    /// Interactive host only: accepted the exact ordered Release and drained
    /// the input owner. Unlike Released this can never describe an expiry.
    ReleaseAck {
        session: SessionId,
        lease_id: u64,
    },
    /// Interactive viewer and host exchange while a desktop is quiet.
    /// Not an input heartbeat; cannot create or renew an input lease.
    DesktopPulse {
        session: SessionId,
    },
    Cursor {
        session: SessionId,
        lease_id: u64,
        shape: CursorShape,
    },
    Paste {
        session: SessionId,
        lease_id: u64,
        stamp: PasteStamp,
    },
}

impl Control {
    pub fn validate(&self) -> Result<(), WireError> {
        let valid = match *self {
            Self::Hello {
                version,
                capabilities,
            } => {
                if version != PROTOCOL_VERSION {
                    return Err(WireError::UnsupportedVersion);
                }
                capabilities & !(CAP_VIDEO | CAP_INPUT) == 0
            }
            Self::DesktopPulse { session } => session != [0; 16],
            Self::Paste {
                session,
                lease_id,
                stamp,
            } => {
                session != [0; 16]
                    && lease_id != 0
                    && stamp.id != 0
                    && stamp.source != 0
                    && stamp.target != 0
            }
            Self::Heartbeat { session, lease_id }
            | Self::Cursor {
                session, lease_id, ..
            }
            | Self::Release { session, lease_id }
            | Self::ReleaseAck { session, lease_id }
            | Self::Key {
                session, lease_id, ..
            }
            | Self::Button {
                session, lease_id, ..
            }
            | Self::Pointer {
                session, lease_id, ..
            } => session != [0; 16] && lease_id != 0,
            Self::Text {
                session,
                lease_id,
                scalar,
            } => {
                session != [0; 16]
                    && lease_id != 0
                    && char::from_u32(scalar).is_some_and(|c| !c.is_control())
            }
            Self::Wheel {
                session,
                lease_id,
                dx,
                dy,
            } => {
                session != [0; 16]
                    && lease_id != 0
                    && (dx, dy) != (0, 0)
                    && dx.unsigned_abs() <= 12_000
                    && dy.unsigned_abs() <= 12_000
            }
            Self::Acquire {
                session,
                request_id,
            }
            | Self::CancelAcquire {
                session,
                request_id,
            } => session != [0; 16] && request_id != 0,
            Self::AcquireAck {
                session,
                request_id,
                lease_id,
            } => session != [0; 16] && request_id != 0 && lease_id != 0,
            Self::Pause { session }
            | Self::InputReceipt {
                session,
                receipt: InputReceipt::DesktopUnavailable(_),
            } => session != [0; 16],
            Self::InputReceipt {
                receipt: InputReceipt::PictureUnavailable,
                ..
            } => false,
            Self::InputReceipt {
                session,
                receipt:
                    InputReceipt::Renewed(id)
                    | InputReceipt::Released(id)
                    | InputReceipt::DesktopPaused(id, _),
            } => session != [0; 16] && id != 0,
            Self::Open {
                version,
                instance,
                capabilities,
            }
            | Self::Welcome {
                version,
                instance,
                capabilities,
                ..
            } => {
                if version != PROTOCOL_VERSION {
                    return Err(WireError::UnsupportedVersion);
                }
                instance != [0; 16]
                    && capabilities & !SESSION_CAPABILITIES == 0
                    && !matches!(*self, Self::Welcome { session, .. } if session == [0; 16])
            }
            Self::ClipboardOffer {
                session,
                offer_id,
                format,
                bytes,
            } => {
                let max = match format {
                    ClipboardFormat::Utf8 => MAX_CLIPBOARD_TEXT_BYTES,
                    ClipboardFormat::Files => MAX_OFFER_FILE_BYTES,
                };
                session != [0; 16] && offer_id != 0 && (1..=max).contains(&bytes)
            }
            Self::ClipboardAck {
                session, offer_id, ..
            } => session != [0; 16] && offer_id != 0,
            Self::TransferAuthorize {
                session,
                offer_id,
                ticket_id,
            } => session != [0; 16] && offer_id != 0 && ticket_id != 0,
            Self::DragState {
                session, ticket_id, ..
            } => session != [0; 16] && ticket_id != 0,
            Self::GenerationChanged {
                session,
                generation,
            } => session != [0; 16] && generation != 0,
            Self::ViewFinished(view) => {
                view.session != [0; 16]
                    && (1..=MAX_CONTROL_SECONDS).contains(&view.requested_seconds)
                    && view.capture_elapsed_us != 0
                    && view.frames_published != 0
            }
        };
        if valid {
            Ok(())
        } else {
            Err(WireError::InvalidControl)
        }
    }
}

/// Serialize into caller-owned storage; this vocabulary has no dynamic fields.
pub fn encode_control<'a>(message: &Control, out: &'a mut [u8]) -> Result<&'a [u8], WireError> {
    message.validate()?;
    let bound = out.len().min(MAX_CONTROL_BODY);
    postcard::to_slice(message, &mut out[..bound])
        .map(|body| &*body)
        .map_err(|_| WireError::BufferTooSmall)
}

/// No allocation or length-prefixed collections are permitted in Control.
/// Validate header before allocating payload storage; this additional 64-byte
/// subset cap is checked before invoking the deserializer.
pub fn decode_control(header: &Header, body: &[u8]) -> Result<Control, WireError> {
    header.validate()?;
    if header.kind != Kind::Control {
        return Err(WireError::WrongKind);
    }
    if body.len() != header.payload_len as usize {
        return Err(WireError::LengthMismatch);
    }
    if body.len() > MAX_CONTROL_BODY {
        return Err(WireError::PayloadTooLarge);
    }
    let (message, remaining) =
        postcard::take_from_bytes::<Control>(body).map_err(|_| WireError::MalformedControl)?;
    if !remaining.is_empty() {
        return Err(WireError::TrailingControlBytes);
    }
    message.validate()?;
    Ok(message)
}

pub const HEADER_LEN: usize = 24;

#[derive(Debug)]
pub struct SendSequence {
    next: Option<u64>,
}
impl SendSequence {
    pub fn new(first: u64) -> Self {
        Self { next: Some(first) }
    }
    /// Consume a number even if the subsequent transport send fails. Reusing
    /// numbers or wrapping at u64::MAX is forbidden; end the generation instead.
    pub fn reserve(&mut self) -> Result<u64, WireError> {
        let current = self.next.ok_or(WireError::SequenceExhausted)?;
        self.next = current.checked_add(1);
        Ok(current)
    }
}
#[derive(Debug)]
pub struct ReceiveOrder {
    kind: Kind,
    generation: u64,
    last: Option<u64>,
}
impl ReceiveOrder {
    pub fn new(kind: Kind, generation: u64) -> Self {
        Self {
            kind,
            generation,
            last: None,
        }
    }
    /// Gate before body dispatch (and preferably before reading it). A later
    /// malformed body terminates the stream; it must not reset this validator.
    pub fn accept(&mut self, header: &Header) -> Result<(), WireError> {
        self.check(header)?;
        self.last = Some(header.sequence);
        Ok(())
    }

    /// Validate without consuming an order slot.
    pub(crate) fn check(&self, header: &Header) -> Result<(), WireError> {
        header.validate()?;
        if header.kind != self.kind {
            return Err(WireError::WrongKind);
        }
        if header.generation != self.generation {
            return Err(WireError::WrongGeneration);
        }
        if self.last.is_some_and(|last| header.sequence <= last) {
            return Err(WireError::StaleSequence);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum Kind {
    Control = 1,
    Video = 2,
    File = 3,
    Audio = 4,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireError {
    HeaderLength,
    UnsupportedVersion,
    UnknownKind,
    PayloadTooLarge,
    EmptyPayload,
    WrongKind,
    LengthMismatch,
    MalformedControl,
    TrailingControlBytes,
    InvalidControl,
    BufferTooSmall,
    SequenceExhausted,
    StaleSequence,
    WrongGeneration,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub version: u16,
    pub kind: Kind,
    pub generation: u64,
    pub sequence: u64,
    pub payload_len: u32,
}
impl Header {
    pub fn new(
        kind: Kind,
        generation: u64,
        sequence: u64,
        payload_len: u32,
    ) -> Result<Self, WireError> {
        let h = Self {
            version: PROTOCOL_VERSION,
            kind,
            generation,
            sequence,
            payload_len,
        };
        h.validate()?;
        Ok(h)
    }
    /// Call before allocating or reading a payload. Public fields cannot bypass
    /// send-side validation because `encode` checks them again.
    pub fn validate(&self) -> Result<(), WireError> {
        if self.version != PROTOCOL_VERSION {
            return Err(WireError::UnsupportedVersion);
        }
        if self.payload_len == 0 {
            return Err(WireError::EmptyPayload);
        }
        let max = match self.kind {
            Kind::Video => 4_194_304,
            _ => 65_536,
        };
        if self.payload_len > max {
            return Err(WireError::PayloadTooLarge);
        }
        Ok(())
    }
    pub fn encode(&self) -> Result<[u8; HEADER_LEN], WireError> {
        self.validate()?;
        let mut bytes = [0; HEADER_LEN];
        bytes[0..2].copy_from_slice(&self.version.to_be_bytes());
        bytes[2..4].copy_from_slice(&(self.kind as u16).to_be_bytes());
        bytes[4..12].copy_from_slice(&self.generation.to_be_bytes());
        bytes[12..20].copy_from_slice(&self.sequence.to_be_bytes());
        bytes[20..24].copy_from_slice(&self.payload_len.to_be_bytes());
        Ok(bytes)
    }
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if bytes.len() != HEADER_LEN {
            return Err(WireError::HeaderLength);
        }
        // Exact-length check above makes each fixed-size conversion infallible.
        let version = u16::from_be_bytes(bytes[0..2].try_into().unwrap());
        if version != PROTOCOL_VERSION {
            return Err(WireError::UnsupportedVersion);
        }
        let kind = match u16::from_be_bytes(bytes[2..4].try_into().unwrap()) {
            1 => Kind::Control,
            2 => Kind::Video,
            3 => Kind::File,
            4 => Kind::Audio,
            _ => return Err(WireError::UnknownKind),
        };
        let h = Self {
            version,
            kind,
            generation: u64::from_be_bytes(bytes[4..12].try_into().unwrap()),
            sequence: u64::from_be_bytes(bytes[12..20].try_into().unwrap()),
            payload_len: u32::from_be_bytes(bytes[20..24].try_into().unwrap()),
        };
        h.validate()?;
        Ok(h)
    }
}
