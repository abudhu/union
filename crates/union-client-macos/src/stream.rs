//! Hardware-only, headless-capable consumer of a verified typed video lane.
//! One ordered submission is in flight. Completed output is borrowed locally
//! or moved into a single presentation slot; compressed references are never
//! coalesced. The decoder owner is !Send and holds no AppKit objects.

use std::{ffi::c_void, time::Instant};
use union_core::{
    hevc,
    video::{AccessUnit, AuMeta, CodecConfig, Record, VideoCodec, VideoReceiver, VideoScope},
};
use union_net::{ClientConnection, PresentationAuthority, VideoFailure, VideoReader};

use crate::{
    h264,
    native::{Image, StreamDecoder},
    presentation::{LiveAuthority, Output, PresentationOutput, Source, is_main_thread},
};

pub mod live;

pub(crate) const MICROSECOND_SCALE: i32 = 1_000_000;

#[derive(Clone, Copy)]
pub(crate) struct Timing {
    pub(crate) pts_us: i64,
    pub(crate) duration_us: i64,
}
impl Timing {
    fn checked(pts_us: i64, duration_us: u32) -> Result<(Self, i64), String> {
        let duration_us = i64::from(duration_us);
        if pts_us < 0 || duration_us == 0 {
            return Err("invalid CMTime sample span".into());
        }
        let next_pts_us = pts_us
            .checked_add(duration_us)
            .ok_or("invalid CMTime sample span")?;
        Ok((
            Self {
                pts_us,
                duration_us,
            },
            next_pts_us,
        ))
    }
}

/// Snapshot of actual decoder callbacks and the consumer's owned references.
#[derive(Clone, Copy, Debug, Default)]
pub struct NativeStats {
    pub hardware_verified: bool,
    pub decoded: usize,
    pub callbacks: usize,
    pub asynchronous_callbacks: usize,
    pub callback_errors: usize,
    pub last_callback_status: i32,
    pub callback_panics: usize,
    pub callback_after_close: usize,
    pub queue_overflow: usize,
    pub retained: usize,
    pub released: usize,
    pub sample_waits: usize,
    pub final_drain_ok: bool,
    pub invalidation_completed: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct StreamReport {
    /// Validated configuration for this lane, even if hardware setup failed.
    pub codec: Option<VideoCodec>,
    pub received: usize,
    pub submitted: usize,
    pub completed: usize,
    pub keyframes: usize,
    pub following_reference_pictures: usize,
    /// Decoded after the renderer pinned the prior image, before its enqueue acknowledgment.
    pub decoded_ahead_of_enqueue: usize,
    pub replaced_images: usize,
    pub clean_eof: bool,
    pub native: NativeStats,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Configured,
    Decoded(AuMeta),
}

/// A failed receive preserves the original typed transport error (if any)
/// separately from the native retirement result.
#[derive(Debug)]
enum ReceiveError {
    Video(VideoFailure),
    Consumer(String),
}

#[derive(Debug)]
pub struct ReceiveFailure {
    error: ReceiveError,
    teardown: Option<String>,
}

impl ReceiveFailure {
    pub fn video_error(&self) -> Option<&VideoFailure> {
        match &self.error {
            ReceiveError::Video(error) => Some(error),
            ReceiveError::Consumer(_) => None,
        }
    }

    pub fn teardown_error(&self) -> Option<&str> {
        self.teardown.as_deref()
    }
}

impl std::fmt::Display for ReceiveFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.error {
            ReceiveError::Video(error) => write!(f, "typed video receive: {error}")?,
            ReceiveError::Consumer(error) => f.write_str(error)?,
        }
        if let Some(teardown) = &self.teardown
            && !matches!(&self.error, ReceiveError::Consumer(error) if error == teardown)
        {
            write!(f, "; teardown: {teardown}")?;
        }
        Ok(())
    }
}

pub(crate) trait DecodeBackend {
    type Image;
    fn submit(&mut self, bytes: &[u8], timing: Timing) -> Result<(), String>;
    fn complete(&mut self, timing: Timing) -> Result<Self::Image, String>;
    fn shutdown(&mut self) -> Result<(), String>;
    fn stats(&self) -> NativeStats;
}

enum StreamParameters {
    H264(h264::StreamParameters),
    Hevc(hevc::Parameters),
}

impl StreamParameters {
    fn validate(config: CodecConfig<'_>) -> Result<Self, String> {
        Ok(match config.codec() {
            VideoCodec::H264 => Self::H264(h264::StreamParameters::validate(config)?),
            VideoCodec::Hevc => Self::Hevc(hevc::Parameters::validate(config)?),
        })
    }

    fn check_picture(&self, au: AccessUnit<'_>) -> Result<bool, String> {
        match self {
            Self::H264(p) => p.check_picture(au),
            Self::Hevc(p) => p.check_picture(au).map_err(String::from),
        }
    }
}

struct Chain<D: DecodeBackend, A: LiveAuthority> {
    source: Source<A>,
    receiver: VideoReceiver,
    session: Option<(StreamParameters, D)>,
    latest: Option<(AuMeta, D::Image)>,
    presentation: Option<Output<D::Image, A>>,
    next_pts_us: i64,
    retired: bool,
    shutdown_error: Option<String>,
    report: StreamReport,
}
impl<D: DecodeBackend, A: LiveAuthority> Chain<D, A> {
    fn new(source: Source<A>) -> Result<Self, String> {
        if !source.is_current() {
            return Err("reader is not from the live video scope".into());
        }
        Ok(Self {
            receiver: VideoReceiver::new(source.scope).map_err(core_error)?,
            source,
            session: None,
            latest: None,
            presentation: None,
            next_pts_us: 0,
            retired: false,
            shutdown_error: None,
            report: StreamReport::default(),
        })
    }

    fn admit(
        &mut self,
        source: VideoScope,
        record: Record<'_>,
        open: impl FnOnce(CodecConfig<'_>) -> Result<D, String>,
    ) -> Result<Event, String> {
        self.admit_received(source, record, tokio::time::Instant::now(), open, None)
    }

    fn admit_received(
        &mut self,
        source: VideoScope,
        record: Record<'_>,
        received: tokio::time::Instant,
        open: impl FnOnce(CodecConfig<'_>) -> Result<D, String>,
        gate: Option<&live::DecoderGate>,
    ) -> Result<Event, String> {
        if source != self.source.scope || self.retired {
            return Err("record is not from the active video scope".into());
        }
        match record {
            Record::Config(config) => {
                if self.session.is_some() || config.meta().generation != source.video_generation {
                    return Err("unexpected codec configuration for this scope".into());
                }
                if self.receiver.codec().is_some_and(|c| c != config.codec()) {
                    return Err("codec changed across video generations".into());
                }
                let parameters = StreamParameters::validate(config)?;
                self.report.codec = Some(config.codec());
                // VT copies the validated parameter sets on open. Keep only
                // the parser state for checking this lane's subsequent AUs.
                let decoder = open(config)?;
                self.receiver
                    .install_config(source, config)
                    .map_err(core_error)?;
                self.session = Some((parameters, decoder));
                Ok(Event::Configured)
            }
            Record::AccessUnit(au) => {
                self.report.received += 1;
                let (p, decoder) = self
                    .session
                    .as_mut()
                    .ok_or("picture before codec configuration")?;
                let reference = p.check_picture(au)?;
                let meta = au.meta();
                // CoreMedia requires unique PTS within a stream. Use the
                // admitted sample durations, not the host capture timeline.
                let (timing, next_pts_us) = Timing::checked(self.next_pts_us, meta.duration_us)?;
                self.receiver.accept(source, au).map_err(core_error)?;
                self.next_pts_us = next_pts_us;
                let submitted = tokio::time::Instant::now();
                decoder.submit(au.avcc(), timing)?;
                self.report.submitted += 1;
                let image = decoder.complete(timing)?;
                self.report.completed += 1;
                self.report.keyframes += usize::from(meta.keyframe);
                self.report.following_reference_pictures +=
                    usize::from(reference && !meta.keyframe);
                let replaced = if let Some(output) = self.presentation.as_mut() {
                    // Do not hold the stop fence over native decode. A sample
                    // completing after cancellation releases its image here;
                    // decoder and shutdown failures still propagate normally.
                    let publish =
                        || output.complete(&self.source, meta, image, received, submitted);
                    match gate {
                        Some(gate) => gate.if_running(publish).transpose()?.unwrap_or(false),
                        None => publish()?,
                    }
                } else {
                    self.latest.replace((meta, image)).is_some()
                };
                self.report.replaced_images += usize::from(replaced);
                Ok(Event::Decoded(meta))
            }
        }
    }

    fn retire(&mut self) -> Result<(), String> {
        if !self.retired {
            // Revoke and release any presented-mode output before potentially
            // blocking in decoder teardown. No renderer is touched here.
            if let Some(output) = self.presentation.as_mut() {
                self.report.replaced_images += output.revoke();
            }
            // Exactly the scope bound when the reader was accepted, never media bytes.
            self.receiver
                .retire(self.source.scope)
                .map_err(core_error)?;
            self.retired = true;
            if let Some((_, mut decoder)) = self.session.take() {
                self.shutdown_error = decoder.shutdown().err();
                self.latest = None;
                // Take the final accounting after both owned image slots are empty.
                self.report.native = decoder.stats();
            }
        }
        self.shutdown_error.clone().map_or(Ok(()), Err)
    }

    fn advance(&mut self, source: Source<A>) -> Result<(), String> {
        if self.source.owner != source.owner || !source.is_current() {
            return Err("successor is not from the original live control owner and scope".into());
        }
        if let Some(error) = &self.shutdown_error {
            return Err(format!(
                "cannot rebind after failed native shutdown: {error}"
            ));
        }
        self.receiver.advance(source.scope).map_err(core_error)?;
        self.source = source;
        self.next_pts_us = 0;
        self.retired = false;
        self.report = StreamReport::default();
        if let Some(output) = self.presentation.as_mut()
            && let Err(error) = output.bind(&self.source)
        {
            self.retire()?;
            return Err(error);
        }
        Ok(())
    }

    fn latest(&self, control_owner: &A) -> Option<&(AuMeta, D::Image)> {
        if self.source.owner != *control_owner || !self.source.is_current() {
            return None;
        }
        self.latest.as_ref()
    }

    fn report(&self) -> StreamReport {
        let mut report = self.report;
        if let Some((_, decoder)) = &self.session {
            report.native = decoder.stats();
        }
        report
    }
}
impl<D: DecodeBackend, A: LiveAuthority> Drop for Chain<D, A> {
    fn drop(&mut self) {
        let _ = self.retire();
    }
}
fn core_error(error: union_core::video::VideoError) -> String {
    format!("video admission: {error:?}")
}

/// Borrowed checked limited-range NV12 buffer, with the stream's declared
/// BT.709 matrix. It is not necessarily tagged BT.709 by CoreVideo when
/// the source omitted VUI; any RGB conversion must honor the wire matrix.
/// `meta.capture_us` is on the host's monotonic timeline, not a local clock.
pub struct DecodedFrame<'a> {
    pub scope: VideoScope,
    pub meta: AuMeta,
    pub(crate) image: &'a Image,
}
impl DecodedFrame<'_> {
    /// Validated decoder-local `(CMTime value, timescale)`; not a host or UI clock.
    pub fn presentation_timestamp(&self) -> (i64, i32) {
        self.image.presentation_timestamp()
    }

    /// A borrowed `CVPixelBufferRef`. Never mutate it or use the pointer after
    /// the borrow; this API doesn't confer retain ownership. Any AppKit or
    /// layer calls must remain on the process main thread.
    pub fn as_pixel_buffer(&self) -> *mut c_void {
        self.image.raw.as_ptr()
    }
}

/// Owns the typed reader, core receiver state, hardware session and latest
/// image on one thread. Use a fresh consumer only for a new authenticated
/// session; within a session call `retire` then `advance` on a verified rollover.
pub struct VideoConsumer {
    reader: Option<VideoReader>,
    chain: Chain<StreamDecoder, PresentationAuthority>,
    eof_observed_at: Option<Instant>,
}

fn reader_source(reader: &VideoReader) -> Source<PresentationAuthority> {
    Source {
        owner: reader.presentation_authority(),
        scope: reader.scope(),
    }
}

impl VideoConsumer {
    pub fn new(reader: VideoReader) -> Result<Self, String> {
        let chain = Chain::new(reader_source(&reader))?;
        Ok(Self {
            reader: Some(reader),
            chain,
            eof_observed_at: None,
        })
    }

    /// Move completed images to the presenter instead of making them available
    /// through `latest`. Construct and drive this consumer on the decoder's
    /// owner thread, not from an AppKit event/presentation callback.
    pub fn with_presentation(
        reader: VideoReader,
        output: PresentationOutput,
    ) -> Result<Self, String> {
        if is_main_thread() {
            return Err("presented video requires a decoder owner off the main thread".into());
        }
        let mut consumer = Self::new(reader)?;
        let PresentationOutput(mut output) = output;
        output.bind(&consumer.chain.source)?;
        consumer.chain.presentation = Some(output);
        Ok(consumer)
    }

    /// Keep a pending receive pinned until completion, or intentionally drop
    /// it to retire this lane. No callback work survives retirement.
    pub async fn receive(&mut self) -> Result<Option<Event>, String> {
        self.receive_typed(|_| {})
            .await
            .map_err(|error| error.to_string())
    }

    /// Same retirement and cancellation guarantees as `receive`. The observer
    /// runs on the decoder owner after a typed read failure, before potentially
    /// blocking native teardown, and must not wait. It confers no authority.
    pub async fn receive_typed(
        &mut self,
        observe: impl FnOnce(&VideoFailure),
    ) -> Result<Option<Event>, ReceiveFailure> {
        let mut op = Receive {
            owner: self,
            finished: false,
        };
        let result = op.owner.receive_bound().await;
        let result = result.map_err(|error| {
            if let ReceiveError::Video(failure) = &error {
                observe(failure);
            }
            ReceiveFailure {
                error,
                teardown: op.owner.retire().err(),
            }
        });
        op.finished = true;
        result
    }

    async fn receive_bound(&mut self) -> Result<Option<Event>, ReceiveError> {
        let reader = self
            .reader
            .as_mut()
            .ok_or_else(|| ReceiveError::Consumer("video lane is retired".into()))?;
        let received = reader.receive().await.map_err(ReceiveError::Video)?;
        if let Some(received) = received {
            self.chain
                .admit(received.scope(), received.record(), StreamDecoder::open)
                .map(Some)
                .map_err(ReceiveError::Consumer)
        } else {
            self.eof_observed_at = Some(Instant::now());
            self.retire().map_err(ReceiveError::Consumer)?;
            self.chain.report.clean_eof = true;
            Ok(None)
        }
    }

    /// On verified control advance, immediately revoke the old presentation
    /// state (also flush any renderer owned by the caller), then retire this
    /// consumer before accepting the next typed lane. Idempotent.
    pub fn retire(&mut self) -> Result<(), String> {
        self.reader.take();
        self.chain.retire()
    }

    /// Bind an already accepted successor of this exact local connection,
    /// never a generation named by media. The old decoder must have drained;
    /// the core host clock watermark survives.
    pub fn advance(&mut self, next: VideoReader) -> Result<(), String> {
        self.chain.advance(reader_source(&next))?;
        self.reader = Some(next);
        self.eof_observed_at = None;
        Ok(())
    }

    /// Borrow only with the original control owner and a matching live scope
    /// at the time of this call. A frame borrow must end before processing a
    /// control update or closure.
    ///
    /// ```compile_fail
    /// use union_client_macos::stream::VideoConsumer;
    /// use union_net::ClientConnection;
    /// async fn stale(video: &VideoConsumer, control: &mut ClientConnection) {
    ///     let frame = video.latest(control).unwrap();
    ///     let _update = control.receive().await;
    ///     let _buffer = frame.as_pixel_buffer();
    /// }
    /// ```
    pub fn latest<'a>(&'a self, control: &'a ClientConnection) -> Option<DecodedFrame<'a>> {
        let (meta, image) = self.chain.latest(&control.presentation_authority())?;
        Some(DecodedFrame {
            scope: self.chain.source.scope,
            meta: *meta,
            image,
        })
    }

    /// Local time at which the typed reader observed FIN, before any native
    /// drain. This is not a host capture timestamp or proof of clean teardown.
    pub fn eof_observed_at(&self) -> Option<Instant> {
        self.eof_observed_at
    }

    pub fn report(&self) -> StreamReport {
        self.chain.report()
    }
}

// A polled VideoReader read may have consumed part of a logical record. On
// cancellation the read resets its own lane, then this guard retires native work.
struct Receive<'a> {
    owner: &'a mut VideoConsumer,
    finished: bool,
}
impl Drop for Receive<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.owner.retire();
        }
    }
}

#[cfg(test)]
#[path = "stream_tests.rs"]
mod tests;
