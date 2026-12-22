//! Bounded Windows playback PCM and receive-side playout. No OS, clock or I/O.
use std::collections::VecDeque;

use crate::wire::{HEADER_LEN, Header, Kind, SessionId};

pub const BLOCK_US: u64 = 2_500;
pub const PLAYOUT_US: u64 = 45_000;
pub const MAX_AGE_US: u64 = 70_000;
const FUTURE_US: u64 = 15_000;

pub fn is_fresh(capture_us: u64, arrival_us: u64) -> bool {
    capture_us <= arrival_us.saturating_add(FUTURE_US)
        && arrival_us.saturating_sub(capture_us) < MAX_AGE_US
}
const METADATA: usize = 36;
const MAX_PCM: usize = 960;
pub const MAX_PACKET: usize = HEADER_LEN + METADATA + MAX_PCM;
const SLOTS: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Pcm {
    Int16 = 1,
    Float32 = 2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Layout {
    Mono = 1,
    Stereo = 2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Format {
    pub rate: u32,
    pub layout: Layout,
    pub pcm: Pcm,
}

impl Format {
    pub fn valid(self) -> bool {
        (8_000..=48_000).contains(&self.rate)
    }

    pub fn channels(self) -> usize {
        self.layout as usize
    }

    pub fn bytes_per_frame(self) -> usize {
        self.channels() * (self.pcm as usize * 2)
    }

    pub fn frames(self) -> usize {
        (u64::from(self.rate) * BLOCK_US / 1_000_000) as usize
    }

    pub fn frame_us(self, frames: usize) -> u64 {
        (frames as u64 * 1_000_000).div_ceil(u64::from(self.rate))
    }
}

pub struct PlaybackPacket {
    pub generation: u64,
    pub sequence: u64,
    pub endpoint: u32,
    pub capture_us: u64,
    pub format: Format,
    /// Little-endian, interleaved native PCM. Empty denotes one silent block.
    pub pcm: Vec<u8>,
}

impl PlaybackPacket {
    fn valid(&self) -> bool {
        self.generation != 0
            && self.sequence != 0
            && self.endpoint != 0
            && self.format.valid()
            && self.capture_us.checked_add(MAX_AGE_US).is_some()
            && (self.pcm.is_empty()
                || self.pcm.len() == self.format.frames() * self.format.bytes_per_frame())
    }

    pub fn encode(&self, session: SessionId) -> Option<Vec<u8>> {
        if !self.valid() {
            return None;
        }
        let size = METADATA + self.pcm.len();
        let header = Header::new(Kind::Audio, self.generation, self.sequence, size as u32).ok()?;
        let mut bytes = Vec::with_capacity(HEADER_LEN + size);
        bytes.extend_from_slice(&header.encode().ok()?);
        bytes.extend_from_slice(&session);
        bytes.extend_from_slice(&self.endpoint.to_be_bytes());
        bytes.extend_from_slice(&self.capture_us.to_be_bytes());
        bytes.extend_from_slice(&self.format.rate.to_be_bytes());
        bytes.extend_from_slice(&[self.format.layout as u8, self.format.pcm as u8, 0, 0]);
        bytes.extend_from_slice(&self.pcm);
        Some(bytes)
    }

    pub fn decode(wire: &[u8], session: SessionId, generation: u64) -> Option<Self> {
        if !(HEADER_LEN + METADATA..=MAX_PACKET).contains(&wire.len()) {
            return None;
        }
        let (head, body) = wire.split_at(HEADER_LEN);
        let header = Header::decode(head).ok()?;
        if header.kind != Kind::Audio
            || header.generation != generation
            || header.payload_len as usize != body.len()
            || body[..16] != session
            || body[34..36] != [0, 0]
        {
            return None;
        }
        let format = Format {
            rate: u32::from_be_bytes(body[28..32].try_into().ok()?),
            layout: match body[32] {
                1 => Layout::Mono,
                2 => Layout::Stereo,
                _ => return None,
            },
            pcm: match body[33] {
                1 => Pcm::Int16,
                2 => Pcm::Float32,
                _ => return None,
            },
        };
        let mut packet = Self {
            generation,
            sequence: header.sequence,
            endpoint: u32::from_be_bytes(body[16..20].try_into().ok()?),
            capture_us: u64::from_be_bytes(body[20..28].try_into().ok()?),
            format,
            pcm: Vec::new(),
        };
        let pcm = &body[METADATA..];
        if !packet.valid()
            || (!pcm.is_empty() && pcm.len() != format.frames() * format.bytes_per_frame())
        {
            return None;
        }
        packet.pcm = pcm.to_vec();
        Some(packet)
    }
}

pub struct PlaybackBlock {
    sequence: u64,
    time: u64,
    format: Format,
    samples: [f32; 240],
}

impl PlaybackBlock {
    pub fn from_packet(packet: PlaybackPacket) -> Option<Self> {
        if !packet.valid() {
            return None;
        }
        let mut samples = [0.0; 240];
        match packet.format.pcm {
            Pcm::Float32 => {
                for (out, le) in samples.iter_mut().zip(packet.pcm.chunks_exact(4)) {
                    let value = f32::from_le_bytes(le.try_into().ok()?);
                    *out = if value.is_finite() {
                        value.clamp(-1.0, 1.0)
                    } else {
                        0.0
                    };
                }
            }
            Pcm::Int16 => {
                for (out, le) in samples.iter_mut().zip(packet.pcm.chunks_exact(2)) {
                    *out = f32::from(i16::from_le_bytes(le.try_into().ok()?)) / 32768.0;
                }
            }
        }
        Some(Self {
            sequence: packet.sequence,
            time: packet.capture_us,
            format: packet.format,
            samples,
        })
    }
}

/// Keep independent endpoint clocks aligned without rebasing on delayed data.
/// The least-delayed sample over a one-second window controls phase. The
/// offset slews by at most 1000 ppm, not by the size of a packet delay spike.
#[derive(Default)]
pub struct PlaybackClock {
    offset: i64,
    goal: i64,
    last_arrival: Option<u64>,
    minimum: Option<(u64, i64)>,
}

impl PlaybackClock {
    pub fn align(&mut self, capture_us: u64, arrival_us: u64) -> Option<u64> {
        let aligned = capture_us.checked_add_signed(self.offset)?;
        if !is_fresh(aligned, arrival_us) {
            return None;
        }
        let observed = i64::try_from(arrival_us).ok()? - i64::try_from(capture_us).ok()?;
        let minimum = self.minimum.get_or_insert((arrival_us, observed));
        if arrival_us.saturating_sub(minimum.0) >= 1_000_000 {
            // Leave a small path/capture delay budget rather than anchoring
            // the least-delayed sample directly at the current arrival.
            self.goal = minimum.1.saturating_sub(5_000);
            *minimum = (arrival_us, observed);
        } else {
            minimum.1 = minimum.1.min(observed);
        }
        if let Some(last) = self.last_arrival.replace(arrival_us) {
            let slew = (arrival_us.saturating_sub(last).min(100_000) / 1000) as i64;
            self.offset = self.goal.clamp(self.offset - slew, self.offset + slew);
        }
        Some(aligned)
    }
}

pub struct Jitter {
    format: Format,
    blocks: VecDeque<PlaybackBlock>,
    cursor: Option<u64>,
}

impl Jitter {
    pub fn new(format: Format) -> Self {
        Self {
            format,
            blocks: VecDeque::with_capacity(SLOTS),
            cursor: None,
        }
    }

    pub fn push(&mut self, block: PlaybackBlock, arrival_us: u64) -> bool {
        if block.format != self.format
            || !is_fresh(block.time, arrival_us)
            || self
                .cursor
                .is_some_and(|cursor| block.time + self.block_us() <= cursor)
            || self
                .blocks
                .iter()
                .any(|p| p.sequence == block.sequence || p.time == block.time)
        {
            return false;
        }
        let index = self.blocks.partition_point(|p| p.time < block.time);
        if self.blocks.len() == SLOTS {
            if index == 0 {
                return false;
            }
            self.blocks.pop_front();
            self.blocks.insert(index - 1, block);
        } else {
            self.blocks.insert(index, block);
        }
        true
    }

    fn block_us(&self) -> u64 {
        self.format.frame_us(self.format.frames())
    }

    /// Render against elapsed session time, independent of arrival jitter.
    /// Slowly steer the DAC cursor toward the host timeline (0.5% maximum
    /// correction per render); a stopped scheduler never replays its backlog.
    pub fn render(&mut self, now_us: u64, output: &mut [f32]) {
        output.fill(0.0);
        let Some(target) = now_us.checked_sub(PLAYOUT_US) else {
            return;
        };
        let channels = self.format.channels();
        let frames = output.len() / channels;
        let frame_span = self.format.frame_us(frames);
        let slew = frame_span / 200;
        let start = self
            .cursor
            .filter(|cursor| cursor.abs_diff(target) < 12_000)
            .map_or(target, |cursor| {
                target.clamp(cursor.saturating_sub(slew), cursor.saturating_add(slew))
            });
        let block_us = self.block_us();
        let rate = u64::from(self.format.rate);
        for (frame, out) in output.chunks_exact_mut(channels).enumerate() {
            let time = start + frame as u64 * 1_000_000 / rate;
            while self
                .blocks
                .front()
                .is_some_and(|p| p.time + block_us <= time)
            {
                self.blocks.pop_front();
            }
            if let Some(block) = self.blocks.front().filter(|p| p.time <= time) {
                let index = ((time - block.time) * rate / 1_000_000) as usize * channels;
                out.copy_from_slice(&block.samples[index..index + channels]);
            }
        }
        self.cursor = Some(start + frame_span);
    }

    pub fn clear(&mut self) {
        self.blocks.clear();
        self.cursor = None;
    }
}
