//! Mac render-only audio. The private worker owns Core Audio; the callback
//! never waits for the network, AppKit, or the receive queue lock.
use std::{
    ffi::c_void,
    ptr::{self, NonNull},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    thread,
    time::Instant,
};

use tokio::sync::watch;
use union_core::audio::{Format, Jitter, PlaybackBlock, PlaybackClock};
use union_net::PlaybackReader;

const BUFFER_US: usize = 5_000;
const NUM_BUFFERS: usize = 2;

pub(crate) const MUTE: u8 = 101;
pub(crate) const UNMUTE: u8 = 102;

pub(crate) struct Controls {
    volume: AtomicU8,
    muted: AtomicBool,
}

impl Controls {
    pub(crate) fn new(volume: u8, muted: bool) -> Self {
        Self {
            volume: AtomicU8::new(volume),
            muted: AtomicBool::new(muted),
        }
    }

    pub(crate) fn command(&self, byte: u8) -> bool {
        match byte {
            0..=100 => self.volume.store(byte, Ordering::Release),
            MUTE | UNMUTE => self.muted.store(byte == MUTE, Ordering::Release),
            _ => return false,
        }
        true
    }

    fn gain(&self) -> f32 {
        if self.muted.load(Ordering::Acquire) {
            0.0
        } else {
            f32::from(self.volume.load(Ordering::Acquire)) / 100.0
        }
    }
}

pub(crate) struct Owner {
    stop: Option<watch::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Owner {
    pub(crate) fn spawn(
        mut reader: PlaybackReader,
        controls: Arc<Controls>,
        launcher: Option<watch::Sender<()>>,
    ) -> std::io::Result<Self> {
        let (stop, mut active) = watch::channel(());
        let thread = thread::Builder::new().name("union-playback-audio".into()).spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread().build() else { return };
            let clock = reader.epoch();
            runtime.block_on(async {
                let mut output: Option<Queue> = None;
                let mut last = 0;
                let mut timeline = PlaybackClock::default();
                loop {
                    let mut packet = tokio::select! {
                        biased;
                        _ = active.changed() => break,
                        _ = async {
                            match launcher.as_ref() {
                                Some(launcher) => launcher.closed().await,
                                None => std::future::pending().await,
                            }
                        } => break,
                        packet = reader.next_packet() => match packet { Some(packet) => packet, None => break },
                    };
                    let arrival = clock.elapsed().as_micros() as u64;
                    if packet.endpoint < last { continue; }
                    let Some(capture) = timeline.align(packet.capture_us, arrival) else { continue };
                    packet.capture_us = capture;
                    if packet.endpoint > last {
                        last = packet.endpoint;
                        drop(output.take());
                        output = Queue::live(packet.format, clock, Arc::clone(&controls));
                    }
                    let Some(queue) = &output else { continue };
                    let Some(block) = PlaybackBlock::from_packet(packet) else { continue };
                    if let Ok(mut jitter) = queue.context().jitter.lock() {
                        jitter.push(block, arrival);
                    }
                }
            });
        })?;
        Ok(Self {
            stop: Some(stop),
            thread: Some(thread),
        })
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[repr(C)]
struct Description {
    rate: f64,
    kind: u32,
    flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels: u32,
    bits_per_channel: u32,
    reserved: u32,
}

impl Description {
    fn float(format: Format) -> Self {
        let bytes = format.channels() as u32 * 4;
        Self {
            rate: f64::from(format.rate),
            kind: u32::from_be_bytes(*b"lpcm"),
            flags: 1 | 8,
            bytes_per_packet: bytes,
            frames_per_packet: 1,
            bytes_per_frame: bytes,
            channels: format.channels() as u32,
            bits_per_channel: 32,
            reserved: 0,
        }
    }
}

#[repr(C)]
struct Buffer {
    capacity: u32,
    data: *mut f32,
    size: u32,
    // No other fields are read or written; Core Audio owns the full object.
}

type RawQueue = *mut c_void;
#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioQueueNewOutput(
        format: *const Description,
        callback: extern "C" fn(*mut c_void, RawQueue, *mut Buffer),
        context: *mut c_void,
        run_loop: *const c_void,
        mode: *const c_void,
        flags: u32,
        out: *mut RawQueue,
    ) -> i32;
    fn AudioQueueAllocateBuffer(queue: RawQueue, capacity: u32, buffer: *mut *mut Buffer) -> i32;
    fn AudioQueueEnqueueBuffer(
        queue: RawQueue,
        buffer: *mut Buffer,
        count: u32,
        descriptions: *const c_void,
    ) -> i32;
    fn AudioQueueStart(queue: RawQueue, start: *const c_void) -> i32;
    fn AudioQueueDispose(queue: RawQueue, immediate: u8) -> i32;
}

struct Context {
    active: AtomicBool,
    jitter: Mutex<Jitter>,
    epoch: Instant,
    controls: Arc<Controls>,
    buffer_bytes: u32,
}

extern "C" fn render(context: *mut c_void, queue: RawQueue, buffer: *mut Buffer) {
    // SAFETY: Core Audio supplies the Context passed to NewOutput, which the
    // queue owner retains until synchronous disposal quiesces callbacks. The
    // buffer is owned by this callback until it is re-enqueued.
    let (context, buffer_ref) = unsafe { (&*context.cast::<Context>(), &mut *buffer) };
    if !context.active.load(Ordering::Acquire) || buffer_ref.capacity < context.buffer_bytes {
        return;
    }
    // SAFETY: this queue allocates whole interleaved f32 buffers; the data is
    // naturally aligned and `capacity` bounds our exclusive access.
    let samples = unsafe {
        std::slice::from_raw_parts_mut(buffer_ref.data, context.buffer_bytes as usize / 4)
    };
    let now = context.epoch.elapsed().as_micros() as u64;
    let gain = context.controls.gain();
    if let Ok(mut jitter) = context.jitter.try_lock() {
        // The just completed buffer is recycled behind the other 5 ms buffer.
        jitter.render(now + BUFFER_US as u64, samples);
        for sample in samples.iter_mut() {
            *sample *= gain;
        }
    } else {
        samples.fill(0.0);
    }
    buffer_ref.size = context.buffer_bytes;
    if context.active.load(Ordering::Acquire) {
        // SAFETY: initialized bytes and no compressed packet descriptions for PCM.
        let _ = unsafe { AudioQueueEnqueueBuffer(queue, buffer, 0, ptr::null()) };
    }
}

struct Queue {
    raw: NonNull<c_void>,
    context: NonNull<Context>,
}

impl Queue {
    fn context(&self) -> &Context {
        // SAFETY: this owner retains the allocation until queue disposal.
        unsafe { self.context.as_ref() }
    }

    fn new(format: Format, epoch: Instant, controls: Arc<Controls>) -> Option<Self> {
        let buffer_bytes =
            (format.rate as usize * BUFFER_US / 1_000_000 * format.channels() * 4) as u32;
        let context = Box::into_raw(Box::new(Context {
            active: AtomicBool::new(true),
            jitter: Mutex::new(Jitter::new(format)),
            epoch,
            controls,
            buffer_bytes,
        }));
        let mut raw = ptr::null_mut();
        // SAFETY: valid PCM description for the call; stable context. No run
        // loop is supplied, so Core Audio owns scheduling of the callback.
        if unsafe {
            AudioQueueNewOutput(
                &Description::float(format),
                render,
                context.cast(),
                ptr::null(),
                ptr::null(),
                0,
                &mut raw,
            )
        } != 0
        {
            // SAFETY: NewOutput failed; no callback owner was created.
            unsafe { drop(Box::from_raw(context)) };
            return None;
        }
        Some(Self {
            raw: NonNull::new(raw).expect("successful AudioQueueNewOutput"),
            context: NonNull::new(context).expect("Box pointer"),
        })
    }

    fn live(format: Format, epoch: Instant, controls: Arc<Controls>) -> Option<Self> {
        let queue = Self::new(format, epoch, controls)?;
        let bytes = queue.context().buffer_bytes;
        for _ in 0..NUM_BUFFERS {
            let buffer = queue.allocate(bytes)?;
            // SAFETY: newly allocated buffer not yet enqueued, given byte capacity.
            unsafe {
                ptr::write_bytes((*buffer).data.cast::<u8>(), 0, bytes as usize);
            }
            queue.enqueue(buffer, bytes)?;
        }
        // SAFETY: configured queue and initialized buffers; null timestamp starts ASAP.
        (unsafe { AudioQueueStart(queue.raw.as_ptr(), ptr::null()) } == 0).then_some(queue)
    }

    fn allocate(&self, capacity: u32) -> Option<*mut Buffer> {
        let mut out = ptr::null_mut();
        // SAFETY: queue live; the out pointer is writable, owned by queue on success.
        let status = unsafe { AudioQueueAllocateBuffer(self.raw.as_ptr(), capacity, &mut out) };
        (status == 0 && !out.is_null()).then_some(out)
    }

    fn enqueue(&self, buffer: *mut Buffer, size: u32) -> Option<()> {
        // SAFETY: callers initialized precisely `size` bytes in this owned queue buffer.
        unsafe {
            (*buffer).size = size;
            (AudioQueueEnqueueBuffer(self.raw.as_ptr(), buffer, 0, ptr::null()) == 0).then_some(())
        }
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        self.context().active.store(false, Ordering::Release);
        // SAFETY: owner thread, not a callback. Immediate disposal is
        // synchronous; only recover the context when Core Audio confirms.
        unsafe {
            if AudioQueueDispose(self.raw.as_ptr(), 1) == 0 {
                drop(Box::from_raw(self.context.as_ptr()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use union_core::audio::{Layout, Pcm};

    #[test]
    fn playback_audio_mute_does_not_change_volume() {
        let controls = Controls::new(100, false);
        assert!(controls.command(45));
        assert_eq!(controls.gain(), 0.45);
        assert!(controls.command(MUTE));
        assert_eq!(controls.gain(), 0.0);
        assert!(controls.command(20));
        assert_eq!(controls.gain(), 0.0);
        assert!(controls.command(UNMUTE));
        assert_eq!(controls.gain(), 0.20);
        assert!(!controls.command(255));
        assert_eq!(controls.gain(), 0.20);
    }

    #[repr(C)]
    struct Timestamp {
        sample: f64,
        host: u64,
        rate: f64,
        word_clock: u64,
        smpte: [u32; 6],
        flags: u32,
        reserved: u32,
    }

    #[link(name = "AudioToolbox", kind = "framework")]
    unsafe extern "C" {
        fn AudioQueueSetOfflineRenderFormat(
            queue: RawQueue,
            format: *const Description,
            layout: *const c_void,
        ) -> i32;
        fn AudioQueueOfflineRender(
            queue: RawQueue,
            timestamp: *const Timestamp,
            buffer: *mut Buffer,
            frames: u32,
        ) -> i32;
    }

    #[test]
    fn playback_audio_renders_tone_offline_and_disposes() {
        let format = Format {
            rate: 48_000,
            layout: Layout::Stereo,
            pcm: Pcm::Float32,
        };
        let queue =
            Queue::new(format, Instant::now(), Arc::new(Controls::new(100, false))).unwrap();
        let frames = 480;
        let size = frames * 8;
        // SAFETY: PCM description, standard stereo; offline mode is enabled
        // BEFORE start, so neither the input nor output device is opened.
        unsafe {
            assert_eq!(
                AudioQueueSetOfflineRenderFormat(
                    queue.raw.as_ptr(),
                    &Description::float(format),
                    ptr::null()
                ),
                0
            );
            for _ in 0..2 {
                let input = queue.allocate(size).unwrap();
                for i in 0..frames as usize {
                    let sample = (std::f32::consts::TAU * 440.0 * i as f32 / 48_000.0).sin() * 0.5;
                    (*input).data.add(i * 2).write(sample);
                    (*input).data.add(i * 2 + 1).write(-sample);
                }
                queue.enqueue(input, size).unwrap();
            }
            let output = queue.allocate(size).unwrap();
            assert_eq!(AudioQueueStart(queue.raw.as_ptr(), ptr::null()), 0);
            let time = Timestamp {
                sample: 0.0,
                host: 0,
                rate: 0.0,
                word_clock: 0,
                smpte: [0; 6],
                flags: 1,
                reserved: 0,
            };
            assert_eq!(
                AudioQueueOfflineRender(queue.raw.as_ptr(), &time, output, frames),
                0
            );
            assert_eq!((*output).size, size);
            let samples = std::slice::from_raw_parts((*output).data, (frames * 2) as usize);
            assert!(samples.iter().any(|&sample| sample > 0.4));
            assert!(
                samples
                    .chunks_exact(2)
                    .all(|s| (s[0] + s[1]).abs() < 0.0001)
            );
        }
        drop(queue);
    }
}
