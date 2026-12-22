//! Shared-mode capture of the ordinary Windows default render endpoint.
//! One scoped STA owns every WASAPI interface and releases it on revocation.
use std::{
    collections::VecDeque,
    ffi::c_void,
    ptr, thread,
    time::{Duration, Instant},
};

use union_core::audio::{Format, Layout, Pcm};
use union_net::PlaybackWriter;
use windows::{
    Win32::{
        Media::Audio::{
            AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
            AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK, IAudioCaptureClient, IAudioClient, IMMDevice,
            IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eConsole,
            eRender,
        },
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
                CoTaskMemFree, CoUninitialize,
            },
            Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
        },
    },
    core::GUID,
};

use crate::{host_lifecycle::windows_desktop::native as desktop, report::live_boundary::Admission};

const POLL: Duration = Duration::from_micros(2_000);
const ENDPOINT_POLL: Duration = Duration::from_millis(250);
const SILENCE_BEACON: Duration = Duration::from_millis(100);
const BUFFER_BLOCKS: usize = 8;
const PACKET_POLLS: usize = 4;
const PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

pub(crate) fn run(live: &Admission, mut lane: PlaybackWriter) {
    let Some(original) = desktop::ordinary_desktop() else {
        return;
    };
    if !desktop::session_active()
        || !desktop::receives_input(original)
        || live.desktop_blocked(Some(0))
    {
        return;
    }
    while live.captured_monitor().is_none() {
        if !live.is_live() || live.desktop_blocked(Some(0)) || !desktop::receives_input(original) {
            return;
        }
        thread::sleep(POLL);
    }
    // SAFETY: fresh dedicated thread; this token outlives every COM interface below.
    if unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_err() {
        return;
    }
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: one successful initialization on this thread.
            unsafe { CoUninitialize() };
        }
    }
    let _apartment = Apartment;
    // SAFETY: this thread owns an initialized COM apartment, no aggregation.
    let Ok(devices) = (unsafe {
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)
    }) else {
        return;
    };
    let mut frequency = 0;
    // SAFETY: writable storage for one counter frequency.
    if unsafe { QueryPerformanceFrequency(&mut frequency) }.is_err() || frequency <= 0 {
        return;
    }
    let mut next_check = Instant::now();
    let mut capture: Option<Capture> = None;
    let mut episode = 0u32;
    let mut next_send = None;
    let mut next_beacon = Instant::now();
    let eligible =
        || live.is_live() && !live.desktop_blocked(Some(0)) && desktop::receives_input(original);
    while eligible() {
        let now = Instant::now();
        if now >= next_check {
            next_check = now + ENDPOINT_POLL;
            if !desktop::session_active() || !eligible() {
                break;
            }
            // SAFETY: read the local default console render device, never an input endpoint.
            let device = unsafe { devices.GetDefaultAudioEndpoint(eRender, eConsole) }
                .ok()
                .and_then(|device| endpoint_id(&device).map(|id| (device, id)));
            match device {
                Some((device, id)) if capture.as_ref().is_none_or(|c| c.id != id) => {
                    drop(capture.take());
                    if !eligible() {
                        break;
                    }
                    let Some(next) = episode.checked_add(1) else {
                        break;
                    };
                    episode = next;
                    capture = Capture::open(device, id);
                    next_send = None;
                    next_beacon = now;
                }
                None => {
                    capture = None;
                }
                Some(_) => {}
            }
        }
        if let Some(audio) = &mut capture {
            if (0..PACKET_POLLS).any(|_| !eligible() || !audio.collect(&lane, frequency as u64)) {
                capture = None;
            } else if next_send.is_none_or(|due| now >= due) {
                // No retries: one rejected block becomes silence, never debt.
                if let Some((stamp, pcm)) = audio.pending.pop_front().or_else(|| {
                    // A quiet WASAPI loopback can stop delivering packets.
                    // A metadata-only block keeps the remote clock aligned.
                    (now >= next_beacon).then(|| (lane.elapsed_us(), Vec::new()))
                }) {
                    if !eligible() {
                        break;
                    }
                    lane.try_send(episode, stamp, audio.format, pcm);
                    next_beacon = now + SILENCE_BEACON;
                    next_send = Some(
                        now + Duration::from_micros(
                            audio
                                .format
                                .frame_us(audio.format.frames())
                                .saturating_sub(250),
                        ),
                    );
                }
            }
        }
        // Drop/reopen a failed device only on the next device poll; video never waits.
        let deadline = next_send
            .filter(|&at| at > now)
            .unwrap_or(now + POLL)
            .min(now + POLL);
        thread::sleep(deadline.saturating_duration_since(Instant::now()));
    }
}

struct TaskMem(*const c_void);
impl Drop for TaskMem {
    fn drop(&mut self) {
        // SAFETY: owned GetMixFormat/GetId allocation from the COM allocator.
        unsafe { CoTaskMemFree(Some(self.0)) };
    }
}

fn endpoint_id(device: &IMMDevice) -> Option<Vec<u16>> {
    // SAFETY: local IMMDevice, same apartment. GetId transfers a NUL-terminated string.
    let id = unsafe { device.GetId() }.ok()?;
    let _free = TaskMem(id.0.cast());
    if id.is_null() {
        return None;
    }
    // SAFETY: valid for this call, owned by _free; never exposed to logs or peer.
    Some(unsafe { id.as_wide() }.to_vec())
}

fn mix_format(raw: *const WAVEFORMATEX) -> Option<Format> {
    if raw.is_null() {
        return None;
    }
    // SAFETY: called only for a successful GetMixFormat allocation that contains this prefix.
    let Wave {
        tag,
        channels,
        rate,
        bits,
        align,
        extension,
    } = unsafe { raw.read_unaligned() }.into();
    let (type_id, mask, valid_bits) = match tag {
        1 => (PCM, 0, bits),
        3 => (FLOAT, 0, bits),
        0xfffe if extension >= 22 => {
            // SAFETY: WAVEFORMATEXTENSIBLE has the WAVEFORMATEX prefix and a 22-byte extension.
            let extended = unsafe { raw.cast::<WAVEFORMATEXTENSIBLE>().read_unaligned() };
            // SAFETY: uncompressed extensible PCM uses this member of the union.
            (extended.SubFormat, extended.dwChannelMask, unsafe {
                extended.Samples.wValidBitsPerSample
            })
        }
        _ => return None,
    };
    let layout = match (channels, mask) {
        (1, 0 | 4) => Layout::Mono,
        (2, 0 | 3) => Layout::Stereo,
        _ => return None,
    };
    let pcm = match (type_id, bits, valid_bits) {
        (PCM, 16, 16) => Pcm::Int16,
        (FLOAT, 32, 32) => Pcm::Float32,
        _ => return None,
    };
    let format = Format { rate, layout, pcm };
    (format.valid() && usize::from(align) == format.bytes_per_frame()).then_some(format)
}

struct Wave {
    tag: u16,
    channels: u16,
    rate: u32,
    bits: u16,
    align: u16,
    extension: u16,
}
impl From<WAVEFORMATEX> for Wave {
    fn from(w: WAVEFORMATEX) -> Self {
        Self {
            tag: w.wFormatTag,
            channels: w.nChannels,
            rate: w.nSamplesPerSec,
            bits: w.wBitsPerSample,
            align: w.nBlockAlign,
            extension: w.cbSize,
        }
    }
}

struct Capture {
    id: Vec<u16>,
    format: Format,
    reader: IAudioCaptureClient,
    client: IAudioClient,
    limit: u32,
    partial: Vec<u8>,
    partial_stamp: u64,
    pending: VecDeque<(u64, Vec<u8>)>,
}

impl Capture {
    fn open(device: IMMDevice, id: Vec<u16>) -> Option<Self> {
        // SAFETY: only the chosen eRender device, owned on this apartment.
        // Initialize shared loopback using the exact device mix format, no render stream.
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_INPROC_SERVER, None).ok()?;
            let raw = client.GetMixFormat().ok()?;
            let _free = TaskMem(raw.cast());
            let format = mix_format(raw)?;
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK,
                    300_000,
                    0,
                    raw,
                    None,
                )
                .ok()?;
            let limit = client.GetBufferSize().ok()?;
            let reader = client.GetService().ok()?;
            client.Start().ok()?;
            Some(Self {
                id,
                format,
                reader,
                client,
                limit,
                partial: Vec::with_capacity(format.frames() * format.bytes_per_frame()),
                partial_stamp: 0,
                pending: VecDeque::with_capacity(BUFFER_BLOCKS),
            })
        }
    }

    fn collect(&mut self, lane: &PlaybackWriter, frequency: u64) -> bool {
        let mut data = ptr::null_mut();
        let (mut frames, mut flags, mut qpc) = (0, 0, 0);
        // SAFETY: same apartment as GetService, no outstanding GetBuffer; outputs
        // are writable and no packet data is accessed after the matching release.
        unsafe {
            match self.reader.GetNextPacketSize() {
                Ok(0) => return true,
                Err(_) => return false,
                _ => (),
            }
            if self
                .reader
                .GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))
                .is_err()
            {
                return false;
            }
            if flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0 {
                self.partial.clear();
                self.pending.clear();
            }
            let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
            let size = self.format.bytes_per_frame() * frames as usize;
            let mut now = 0;
            if frames <= self.limit
                && (silent || (!data.is_null() && frames != 0))
                && flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 == 0
                && QueryPerformanceCounter(&mut now).is_ok()
                && now >= 0
            {
                let age_us = ((now as u128 * 10_000_000 / u128::from(frequency)) as u64)
                    .saturating_sub(qpc)
                    / 10;
                let elapsed = lane.elapsed_us();
                if age_us < 35_000 && elapsed >= age_us {
                    let bytes = if silent {
                        None
                    } else {
                        Some(std::slice::from_raw_parts(data, size))
                    };
                    self.blocks(elapsed - age_us, frames as usize, bytes);
                } else {
                    self.partial.clear();
                }
            } else {
                self.partial.clear();
            }
            self.reader.ReleaseBuffer(frames).is_ok()
        }
    }

    fn blocks(&mut self, stamp: u64, frames: usize, pcm: Option<&[u8]>) {
        let frame_width = self.format.bytes_per_frame();
        let size = self.format.frames() * frame_width;
        let mut offset = 0;
        while offset < frames {
            if self.partial.is_empty() {
                self.partial_stamp = stamp + self.format.frame_us(offset);
            }
            let take = (frames - offset).min((size - self.partial.len()) / frame_width);
            let start = offset * frame_width;
            offset += take;
            if let Some(pcm) = pcm {
                self.partial
                    .extend_from_slice(&pcm[start..offset * frame_width]);
            } else {
                self.partial
                    .resize(self.partial.len() + take * frame_width, 0);
            }
            if self.partial.len() == size {
                let block = if self.partial.iter().all(|&b| b == 0) {
                    self.partial.clear();
                    Vec::new()
                } else {
                    std::mem::replace(&mut self.partial, Vec::with_capacity(size))
                };
                if self.pending.len() == BUFFER_BLOCKS {
                    self.pending.pop_front();
                }
                self.pending.push_back((self.partial_stamp, block));
            }
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: same STA; no packet is outstanding when the owner drops.
        let _ = unsafe { self.client.Stop() };
    }
}
