//! Authenticated, one-way QUIC datagrams. No stream accepts or stream credit.
use super::*;
use std::time::Instant as WallInstant;
use union_core::audio::{Format, MAX_AGE_US, PlaybackPacket};

pub(super) struct AudioState {
    epoch: WallInstant,
    // Dropping this sender cancels the owned reader without requiring a packet.
    life: watch::Sender<()>,
    claimed: bool,
}

impl AudioState {
    pub(super) fn negotiated(
        link: &Connection,
        interactive: bool,
        epoch: WallInstant,
    ) -> Option<Self> {
        (interactive && crate::tls::has_playback_audio(link)).then(|| Self {
            epoch,
            life: watch::channel(()).0,
            claimed: false,
        })
    }
}

impl DataStreams {
    /// Claim the one sender for a mutually opted-in, admitted host session.
    pub fn playback_writer(&self) -> Option<PlaybackWriter> {
        if self.0.role != Role::Host {
            return None;
        }
        let mut state = self.state();
        let empty_send_space = state.live().ok()?.datagram_send_buffer_space();
        let lane = state.audio.as_mut()?;
        if std::mem::replace(&mut lane.claimed, true) {
            return None;
        }
        Some(PlaybackWriter {
            data: self.clone(),
            epoch: lane.epoch,
            sequence: 0,
            empty_send_space,
        })
    }

    /// Claim the one reader for a mutually opted-in, admitted viewer.
    pub fn playback_reader(&self) -> Option<PlaybackReader> {
        if self.0.role != Role::Client {
            return None;
        }
        let mut state = self.state();
        let link = state.live().ok()?.clone();
        let lane = state.audio.as_mut()?;
        if std::mem::replace(&mut lane.claimed, true) {
            return None;
        }
        Some(PlaybackReader {
            data: self.clone(),
            link,
            life: lane.life.subscribe(),
            epoch: lane.epoch,
        })
    }

    pub(crate) fn stop_audio(&self) {
        self.state().audio = None;
    }
}

pub struct PlaybackWriter {
    data: DataStreams,
    epoch: WallInstant,
    sequence: u64,
    empty_send_space: usize,
}

impl PlaybackWriter {
    pub fn elapsed_us(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }

    /// No waiting or retransmit. Reserve no second datagram while one is
    /// queued, and yield whenever video owns the write turn or is rebinding.
    pub fn try_send(
        &mut self,
        endpoint: u32,
        capture_us: u64,
        format: Format,
        pcm: Vec<u8>,
    ) -> bool {
        if self.elapsed_us().saturating_sub(capture_us) >= MAX_AGE_US / 2 {
            return false;
        }
        let Ok(state) = self.data.0.state.try_lock() else {
            return false;
        };
        let (Some(_), Ok(generation), Ok(link)) = (&state.audio, state.current(), state.live())
        else {
            return false;
        };
        if !state.lanes.send[lane_index(DataKind::Video)]
            .as_ref()
            .is_some_and(|video| matches!(&video.work, Work::Idle(Some(_))))
            || link.datagram_send_buffer_space() != self.empty_send_space
        {
            return false;
        }
        let Some(sequence) = self.sequence.checked_add(1) else {
            return false;
        };
        let packet = PlaybackPacket {
            generation,
            sequence,
            endpoint,
            capture_us,
            format,
            pcm,
        };
        let Some(bytes) = packet.encode(self.data.0.binding.session) else {
            return false;
        };
        if link.send_datagram(bytes.into()).is_err() {
            return false;
        }
        self.sequence = sequence;
        true
    }
}

pub struct PlaybackReader {
    data: DataStreams,
    link: Connection,
    life: watch::Receiver<()>,
    epoch: WallInstant,
}

impl PlaybackReader {
    pub fn epoch(&self) -> WallInstant {
        self.epoch
    }

    pub async fn next_packet(&mut self) -> Option<PlaybackPacket> {
        loop {
            let raw = tokio::select! {
                biased;
                _ = self.life.changed() => return None,
                bytes = self.link.read_datagram() => bytes.ok()?,
            };
            let generation = {
                let state = self.data.state();
                state.audio.as_ref()?;
                state.current().ok()
            };
            if let Some(packet) = generation.and_then(|generation| {
                PlaybackPacket::decode(&raw, self.data.0.binding.session, generation)
            }) {
                return Some(packet);
            }
            // A peer's bounded, invalid input must not monopolize the worker.
            tokio::task::yield_now().await;
        }
    }
}
