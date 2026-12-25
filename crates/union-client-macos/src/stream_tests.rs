use super::*;
use crate::presentation::{EnqueueStatus, PictureStamp, test_support::TestAuthority};
use std::{cell::RefCell, rc::Rc};
use union_core::video::{ColorMatrix, ColorRange, ConfigMeta};

type Events = Rc<RefCell<Vec<&'static str>>>;
pub(super) const FIRST: VideoScope = VideoScope {
    session_id: [1; 16],
    control_generation: 1,
    video_generation: 1,
};
pub(super) const NEXT: VideoScope = VideoScope {
    session_id: [1; 16],
    control_generation: 2,
    video_generation: 2,
};

// Header-only RBSP examples for portable parser/state tests. Never submitted to VT.
pub(super) fn config(scope: VideoScope) -> Record<'static> {
    Record::Config(
        CodecConfig::new(
            ConfigMeta {
                generation: scope.video_generation,
                config_id: 1,
                width: 640,
                height: 368,
                range: ColorRange::Limited,
                matrix: ColorMatrix::Bt709,
            },
            &[103, 66, 0, 31, 244, 5, 1, 124, 128],
            &[104, 206, 60, 128],
        )
        .unwrap(),
    )
}
pub(super) fn au(scope: VideoScope, sequence: u64, capture_us: u64) -> Record<'static> {
    au_with_duration(scope, sequence, capture_us, 33333)
}
pub(super) fn au_with_duration(
    scope: VideoScope,
    sequence: u64,
    capture_us: u64,
    duration_us: u32,
) -> Record<'static> {
    let (keyframe, bytes) = if sequence == 0 {
        (true, &[0, 0, 0, 3, 101, 184, 66])
    } else {
        (false, &[0, 0, 0, 3, 65, 226, 80])
    };
    Record::AccessUnit(
        AccessUnit::new(
            AuMeta {
                generation: scope.video_generation,
                config_id: 1,
                capture_us,
                sequence,
                duration_us,
                keyframe,
            },
            bytes,
        )
        .unwrap(),
    )
}

struct Owned(Events);
impl Drop for Owned {
    fn drop(&mut self) {
        self.0.borrow_mut().push("release image");
    }
}
struct Fake {
    events: Events,
    timings: Vec<(i64, i64)>,
    pending: bool,
    fail_wait: bool,
    fail_shutdown: bool,
}
impl DecodeBackend for Fake {
    type Image = Owned;
    fn submit(&mut self, _: &[u8], timing: Timing) -> Result<(), String> {
        assert!(!self.pending, "overlapping compressed submissions");
        self.timings.push((timing.pts_us, timing.duration_us));
        self.pending = true;
        self.events.borrow_mut().push("submit");
        Ok(())
    }
    fn complete(&mut self, _: Timing) -> Result<Self::Image, String> {
        assert!(self.pending);
        self.events.borrow_mut().push("wait");
        if self.fail_wait {
            return Err("test wait failure".into());
        }
        self.pending = false;
        self.events.borrow_mut().push("complete");
        Ok(Owned(self.events.clone()))
    }
    fn shutdown(&mut self) -> Result<(), String> {
        self.events.borrow_mut().extend(["drain", "invalidate"]);
        self.pending = false;
        if self.fail_shutdown {
            return Err("test shutdown failure".into());
        }
        Ok(())
    }
    fn stats(&self) -> NativeStats {
        NativeStats::default()
    }
}
impl Drop for Fake {
    fn drop(&mut self) {
        assert!(!self.pending);
        self.events.borrow_mut().push("drop context");
    }
}
fn open(events: &Events) -> impl FnOnce(CodecConfig<'_>) -> Result<Fake, String> + '_ {
    |_| {
        events.borrow_mut().push("create");
        Ok(Fake {
            events: events.clone(),
            timings: Vec::new(),
            pending: false,
            fail_wait: false,
            fail_shutdown: false,
        })
    }
}

#[test]
fn sixty_hz_access_units_advance_by_exact_wire_duration_despite_capture_gaps() {
    let owner = TestAuthority::new(FIRST);
    let events = Events::default();
    let mut chain = Chain::new(owner.source(FIRST)).unwrap();
    chain.admit(FIRST, config(FIRST), open(&events)).unwrap();
    for (sequence, capture) in [(0, 10), (1, 16_676), (2, 80_000)] {
        let record = au_with_duration(FIRST, sequence, capture, 16_667);
        chain.admit(FIRST, record, |_| unreachable!()).unwrap();
        let meta = chain.latest.as_ref().unwrap().0;
        assert_eq!((meta.sequence, meta.duration_us), (sequence, 16_667));
    }
    assert_eq!(
        chain.session.as_ref().unwrap().1.timings,
        [(0, 16_667), (16_667, 16_667), (33_334, 16_667)]
    );
    assert_eq!(chain.next_pts_us, 50_001);
}

#[test]
fn successor_cannot_switch_codecs_or_inherit_an_old_decoder_report() {
    let owner = TestAuthority::new(FIRST);
    let events = Events::default();
    let mut chain = Chain::new(owner.source(FIRST)).unwrap();
    chain.admit(FIRST, config(FIRST), open(&events)).unwrap();
    chain.retire().unwrap();
    assert_eq!(chain.report().codec, Some(VideoCodec::H264));
    owner.set(Some(NEXT));
    chain.advance(owner.source(NEXT)).unwrap();
    assert_eq!(chain.report().codec, None);
    let Record::Config(avc) = config(NEXT) else {
        unreachable!()
    };
    let hevc = CodecConfig::hevc(avc.meta(), &[64, 1, 128], &[66, 1, 128], &[68, 1, 128]).unwrap();
    assert_eq!(
        chain
            .admit(NEXT, Record::Config(hevc), |_| unreachable!())
            .unwrap_err(),
        "codec changed across video generations"
    );
    assert_eq!(chain.report().codec, None);
    chain.admit(NEXT, config(NEXT), open(&events)).unwrap();
    chain
        .admit(NEXT, au(NEXT, 0, 10), |_| unreachable!())
        .unwrap();
    assert_eq!(chain.report().completed, 1);
}

// Offline only. Each file contains one lane: u32 BE length + Record bytes
// for the configuration, followed by the same framing for every coded picture.
#[cfg(target_arch = "aarch64")]
#[test]
#[ignore = "requires Apple Silicon hardware and UNION_CODEC_RESULTS containing six .wire lanes"]
fn surface_live_hardware_decode() {
    use std::{fs::File, io::Read, path::PathBuf};
    use union_core::{
        codec_bench::{FRAMES, HEIGHT, RATES, WIDTH},
        video::{FRAME_PREFIX_LEN, MAX_AU_BYTES},
    };

    let root = PathBuf::from(std::env::var_os("UNION_CODEC_RESULTS").expect("UNION_CODEC_RESULTS"));
    let mut storage = Vec::new();
    let mut callbacks = 0;
    for codec in [VideoCodec::H264, VideoCodec::Hevc] {
        for rate in RATES {
            let case = format!("{}-{rate}.wire", codec.name());
            let mut file = File::open(root.join(&case)).unwrap_or_else(|e| panic!("{case}: {e}"));
            let owner = TestAuthority::new(FIRST);
            let mut chain = Chain::new(owner.source(FIRST)).unwrap();
            for index in 0..=FRAMES {
                let mut length = [0; 4];
                file.read_exact(&mut length).unwrap();
                let len = u32::from_be_bytes(length) as usize;
                assert!(len <= FRAME_PREFIX_LEN + MAX_AU_BYTES, "{case} #{index}");
                if storage.len() < len {
                    storage.resize(len, 0);
                }
                file.read_exact(&mut storage[..len]).unwrap();
                let record = Record::decode(&storage[..len])
                    .unwrap_or_else(|e| panic!("{case} #{index}: {e:?}"));
                let expected = match record {
                    Record::Config(c) => {
                        assert_eq!(index, 0);
                        assert_eq!(c.codec(), codec);
                        assert_eq!(usize::from(c.meta().width), WIDTH);
                        assert_eq!(usize::from(c.meta().height), HEIGHT);
                        Event::Configured
                    }
                    Record::AccessUnit(au) => {
                        assert_eq!(au.codec(), codec);
                        assert_eq!(au.meta().sequence + 1, index as u64);
                        Event::Decoded(au.meta())
                    }
                };
                let event = chain
                    .admit(FIRST, record, StreamDecoder::open)
                    .unwrap_or_else(|e| panic!("{case} #{index}: {e}"));
                assert_eq!(event, expected);
            }
            assert_eq!(file.read(&mut [0]).unwrap(), 0, "{case}: trailing data");
            chain.retire().unwrap();
            let report = chain.report();
            let n = report.native;
            assert_eq!(report.codec, Some(codec));
            assert_eq!(report.received, FRAMES);
            assert_eq!(report.submitted, FRAMES);
            assert_eq!(report.completed, FRAMES);
            assert_eq!(report.replaced_images, FRAMES - 1);
            assert!(report.keyframes > 0);
            assert!(n.hardware_verified && n.final_drain_ok && n.invalidation_completed);
            assert_eq!(n.decoded, FRAMES);
            assert_eq!(n.callbacks, FRAMES);
            assert_eq!(n.sample_waits, FRAMES);
            assert_eq!(n.retained, FRAMES);
            assert_eq!(n.released, FRAMES);
            assert_eq!(n.callback_errors, 0);
            assert_eq!(n.callback_panics, 0);
            assert_eq!(n.callback_after_close, 0);
            assert_eq!(n.queue_overflow, 0);
            callbacks += n.callbacks;
            eprintln!("{case}: {report:?}");
        }
    }
    assert_eq!(callbacks, 1080);
}

#[test]
fn equal_capture_times_keep_wire_metadata_and_use_unique_generation_local_pts() {
    let owner = TestAuthority::new(FIRST);
    let events = Events::default();
    let mut chain = Chain::new(owner.source(FIRST)).unwrap();
    chain.admit(FIRST, config(FIRST), open(&events)).unwrap();
    for (sequence, duration) in [(0, 33_334), (1, 33_333), (2, 20_000)] {
        let record = au_with_duration(FIRST, sequence, 77, duration);
        let Record::AccessUnit(au) = record else {
            unreachable!();
        };
        assert_eq!(
            chain.admit(FIRST, record, |_| unreachable!()).unwrap(),
            Event::Decoded(au.meta())
        );
        assert_eq!(chain.latest.as_ref().unwrap().0, au.meta());
    }
    assert_eq!(
        chain.session.as_ref().unwrap().1.timings,
        [(0, 33_334), (33_334, 33_333), (66_667, 20_000)]
    );
    chain.retire().unwrap();
    owner.set(Some(NEXT));
    chain.advance(owner.source(NEXT)).unwrap();
    chain.admit(NEXT, config(NEXT), open(&events)).unwrap();
    let capture = i64::MAX as u64 + 1;
    chain
        .admit(NEXT, au(NEXT, 0, capture), |_| unreachable!())
        .unwrap();
    assert_eq!(chain.latest.as_ref().unwrap().0.capture_us, capture);
    assert_eq!(chain.session.as_ref().unwrap().1.timings, [(0, 33_333)]);
}

#[test]
fn ordered_stream_drains_before_context_drop_and_never_exposes_old_output() {
    let owner = TestAuthority::new(FIRST);
    let events = Events::default();
    let mut chain = Chain::new(owner.source(FIRST)).unwrap();
    chain.admit(FIRST, config(FIRST), open(&events)).unwrap();
    for (sequence, capture) in [(0, 10), (1, 33_343)] {
        chain
            .admit(FIRST, au(FIRST, sequence, capture), |_| unreachable!())
            .unwrap();
        assert_eq!(chain.latest.as_ref().unwrap().0.sequence, sequence);
    }
    assert!(
        chain
            .admit(FIRST, au(FIRST, 1, 33_343), |_| unreachable!())
            .is_err()
    );
    assert!(chain.latest(&owner).is_some());
    assert!(chain.latest(&TestAuthority::new(FIRST)).is_none());
    owner.set(Some(NEXT));
    assert!(chain.latest(&owner).is_none());
    chain.retire().unwrap();
    assert!(chain.latest.is_none());
    chain.advance(owner.source(NEXT)).unwrap();
    assert!(
        chain
            .admit(FIRST, config(FIRST), |_| unreachable!())
            .is_err()
    );
    chain.admit(NEXT, config(NEXT), open(&events)).unwrap();
    assert!(
        chain
            .admit(NEXT, au(NEXT, 0, 10), |_| unreachable!())
            .is_err(),
        "keep host clock watermark"
    );
    chain
        .admit(NEXT, au(NEXT, 0, 66_676), |_| unreachable!())
        .unwrap();
    drop(chain);
    assert_eq!(
        *events.borrow(),
        [
            "create",
            "submit",
            "wait",
            "complete",
            "submit",
            "wait",
            "complete",
            "release image",
            "drain",
            "invalidate",
            "release image",
            "drop context",
            "create",
            "submit",
            "wait",
            "complete",
            "drain",
            "invalidate",
            "release image",
            "drop context",
        ]
    );
}

#[test]
fn failed_wait_drains_before_drop_and_failed_shutdown_blocks_rebind() {
    let owner = TestAuthority::new(FIRST);
    let events = Events::default();
    let mut chain = Chain::new(owner.source(FIRST)).unwrap();
    chain.admit(FIRST, config(FIRST), open(&events)).unwrap();
    chain
        .admit(FIRST, au(FIRST, 0, 10), |_| unreachable!())
        .unwrap();
    let backend = &mut chain.session.as_mut().unwrap().1;
    backend.fail_wait = true;
    backend.fail_shutdown = true;
    assert_eq!(
        chain
            .admit(FIRST, au(FIRST, 1, 11), |_| unreachable!())
            .unwrap_err(),
        "test wait failure"
    );
    assert_eq!(chain.retire().unwrap_err(), "test shutdown failure");
    assert!(chain.latest.is_none());
    owner.set(Some(NEXT));
    assert!(
        chain
            .advance(owner.source(NEXT))
            .unwrap_err()
            .contains("failed native shutdown")
    );
    drop(chain);
    assert_eq!(
        *events.borrow(),
        [
            "create",
            "submit",
            "wait",
            "complete",
            "submit",
            "wait",
            "drain",
            "invalidate",
            "release image",
            "drop context"
        ]
    );
}

#[test]
fn checked_microseconds_reject_signed_span_overflow_before_submission() {
    let owner = TestAuthority::new(FIRST);
    let events = Events::default();
    let mut chain = Chain::new(owner.source(FIRST)).unwrap();
    chain.admit(FIRST, config(FIRST), open(&events)).unwrap();
    chain.next_pts_us = i64::MAX - 33_332;
    assert_eq!(
        chain
            .admit(FIRST, au(FIRST, 0, 10), |_| unreachable!())
            .unwrap_err(),
        "invalid CMTime sample span"
    );
    assert_eq!(*events.borrow(), ["create"]);
    assert_eq!(chain.next_pts_us, i64::MAX - 33_332);
    chain
        .admit(
            FIRST,
            au_with_duration(FIRST, 0, 10, 33_332),
            |_| unreachable!(),
        )
        .unwrap();
    assert_eq!(chain.next_pts_us, i64::MAX);
    assert!(
        chain
            .admit(FIRST, au(FIRST, 1, 10), |_| unreachable!())
            .is_err()
    );
    assert_eq!(
        chain.session.as_ref().unwrap().1.timings,
        [(i64::MAX - 33_332, 33_332)]
    );
    assert_eq!(chain.latest.as_ref().unwrap().0.sequence, 0);
}

#[test]
fn equal_scopes_from_distinct_owners_cannot_enqueue() {
    use crate::presentation::{Presenter, Renderer};

    #[derive(Default)]
    struct Display(Vec<VideoScope>);
    impl Renderer<()> for Display {
        fn enqueue(
            &mut self,
            scope: VideoScope,
            _: AuMeta,
            _: &(),
            _: PictureStamp,
        ) -> Result<EnqueueStatus, String> {
            self.0.push(scope);
            Ok(EnqueueStatus::Enqueued(0))
        }
        fn flush(&mut self) -> Result<bool, String> {
            panic!("a foreign owner cannot authorize a renderer operation")
        }
    }

    let owner = TestAuthority::new(FIRST);
    let foreign = TestAuthority::new(FIRST);
    assert!(owner != foreign);
    assert_eq!(owner.current_scope(), foreign.current_scope());
    let (mut output, mut presenter) = Presenter::pair(owner.clone());
    let source = owner.source(FIRST);
    assert!(
        output.bind(&foreign.source(FIRST)).is_err(),
        "foreign initial bind"
    );
    output.bind(&source).unwrap();
    let Record::AccessUnit(au) = au(FIRST, 0, 0) else {
        unreachable!();
    };
    assert!(
        !output
            .complete(
                &source,
                au.meta(),
                (),
                tokio::time::Instant::now(),
                tokio::time::Instant::now()
            )
            .unwrap()
    );
    let mut display = Display::default();
    assert!(presenter.service(&foreign, &mut display).is_err());
    assert!(
        display.0.is_empty(),
        "equal scope is not local connection identity"
    );
    presenter.service(&owner, &mut display).unwrap();
    assert_eq!(display.0, [FIRST]);
    foreign.set(None);
    assert!(presenter.service(&foreign, &mut display).is_err());
    assert_eq!(display.0, [FIRST]);
}

#[test]
fn drawable_timeout_retries_a_lone_frame_but_releases_a_superseded_job() {
    use crate::presentation::{Presenter, Renderer};
    struct Sharp(EnqueueStatus, Vec<u64>);
    impl Renderer<Owned> for Sharp {
        fn enqueue(
            &mut self,
            _: VideoScope,
            meta: AuMeta,
            _: &Owned,
            _: PictureStamp,
        ) -> Result<EnqueueStatus, String> {
            self.1.push(meta.sequence);
            Ok(self.0)
        }
        fn flush(&mut self) -> Result<bool, String> {
            Ok(true)
        }
    }
    let owner = TestAuthority::new(FIRST);
    let (mut output, mut presenter) = Presenter::pair(owner.clone());
    let events = Events::default();
    let mut chain = Chain::new(owner.source(FIRST)).unwrap();
    output.bind(&chain.source).unwrap();
    chain.presentation = Some(output);
    chain.admit(FIRST, config(FIRST), open(&events)).unwrap();
    let mut display = Sharp(EnqueueStatus::Started, vec![]);
    for n in [0, 1, 3] {
        chain
            .admit(FIRST, au(FIRST, n, n), |_| unreachable!())
            .unwrap();
        display.0 = EnqueueStatus::Started;
        presenter.service(&owner, &mut display).unwrap();
        if n == 1 {
            chain
                .admit(FIRST, au(FIRST, 2, 2), |_| unreachable!())
                .unwrap();
        }
        display.0 = EnqueueStatus::NoDrawable;
        presenter.service(&owner, &mut display).unwrap();
        assert!(presenter.report().last_attempt.is_none());
        display.0 = EnqueueStatus::Enqueued(2);
        presenter.service(&owner, &mut display).unwrap();
    }
    assert_eq!(display.1, [0, 0, 0, 1, 1, 2, 3, 3, 3]);
    assert_eq!(presenter.report().renderer_backpressure, 0);
    assert_eq!(presenter.timing().drawable_misses, 3);
    chain.retire().unwrap();
    assert_eq!(chain.report.replaced_images, 1);
    assert_eq!(chain.report.completed, presenter.report().enqueued + 1);
}

#[tokio::test(start_paused = true)]
async fn slow_sharp_keeps_rendering_its_original_image_while_newer_frames_replace_each_other() {
    use crate::presentation::{Presenter, Renderer};
    use std::time::Duration;
    use tokio::time::{Instant, advance};

    #[derive(Default)]
    struct Sharp {
        job: Option<(u64, Instant)>,
        shown: Vec<u64>,
    }
    impl Renderer<Owned> for Sharp {
        fn enqueue(
            &mut self,
            _: VideoScope,
            meta: AuMeta,
            _: &Owned,
            _: PictureStamp,
        ) -> Result<EnqueueStatus, String> {
            if let Some((sequence, due)) = self.job {
                assert_eq!(meta.sequence, sequence, "pending source was replaced");
                if Instant::now() < due {
                    return Ok(EnqueueStatus::Busy);
                }
                self.shown.push(sequence);
                self.job = None;
                Ok(EnqueueStatus::Enqueued(2))
            } else {
                self.job = Some((meta.sequence, Instant::now() + Duration::from_millis(70)));
                Ok(EnqueueStatus::Started)
            }
        }
        fn flush(&mut self) -> Result<bool, String> {
            unreachable!()
        }
    }

    let owner = TestAuthority::new(FIRST);
    let (mut output, mut presenter) = Presenter::pair(owner.clone());
    let events = Events::default();
    let mut chain = Chain::new(owner.source(FIRST)).unwrap();
    output.bind(&chain.source).unwrap();
    chain.presentation = Some(output);
    chain.admit(FIRST, config(FIRST), open(&events)).unwrap();
    let mut sharp = Sharp::default();
    chain
        .admit(FIRST, au(FIRST, 0, 0), |_| unreachable!())
        .unwrap();
    presenter.service(&owner, &mut sharp).unwrap();
    advance(Duration::from_millis(70)).await;
    presenter.service(&owner, &mut sharp).unwrap();
    assert!(
        presenter.image_deadline().is_none(),
        "GPU completion is not display"
    );
    let mut visible = presenter.last_submission();
    let mut prior = Instant::now() - Duration::from_millis(70);
    for first in [1, 6, 11] {
        let received = Instant::now();
        for sequence in first..first + 5 {
            chain
                .admit(
                    FIRST,
                    au(FIRST, sequence, sequence * 16_667),
                    |_| unreachable!(),
                )
                .unwrap();
            presenter.service(&owner, &mut sharp).unwrap();
            advance(Duration::from_millis(16)).await;
        }
        presenter.service(&owner, &mut sharp).unwrap();
        assert_eq!(sharp.shown.last(), Some(&first));
        presenter.observe(visible);
        presenter.observe(visible);
        visible = presenter.last_submission();
        assert_eq!(
            presenter.report().observed_picture,
            presenter.report().enqueued - 1
        );
        assert_eq!(
            presenter.image_deadline(),
            Some(prior + Duration::from_millis(250))
        );
        prior = received;
    }
    assert_eq!(sharp.shown, [0, 1, 6, 11]);
    // Drain the last waiting image, not an earlier job's ACK.
    presenter.service(&owner, &mut sharp).unwrap();
    advance(Duration::from_millis(70)).await;
    presenter.service(&owner, &mut sharp).unwrap();
    assert_eq!(sharp.shown.last(), Some(&15));
    assert_eq!(chain.report.replaced_images, 11);
    assert_eq!(presenter.report().enqueued, 5);
    assert_eq!(presenter.report().last_display_mode, 2);
    assert_eq!(presenter.report().observed_picture, 3);
    assert_eq!(
        presenter.timing().by_display_mode[2]
            .receive_to_observation
            .samples,
        3
    );
    advance(Duration::from_millis(100)).await;
    assert!(
        presenter.image_deadline().is_none(),
        "a queued drawable cannot renew an old raster"
    );
    presenter.observe(presenter.last_submission());
    assert_eq!(presenter.report().observed_picture, 5);
    assert!(
        presenter.image_deadline().is_some(),
        "the observed final frame uses its own receipt"
    );
}

#[test]
fn first_idr_started_but_not_enqueued_still_blocks_retirement() {
    use crate::presentation::{Presenter, Renderer};
    struct Sharp(bool);
    impl Renderer<Owned> for Sharp {
        fn enqueue(
            &mut self,
            _: VideoScope,
            _: AuMeta,
            _: &Owned,
            _: PictureStamp,
        ) -> Result<EnqueueStatus, String> {
            Ok(EnqueueStatus::Started)
        }
        fn flush(&mut self) -> Result<bool, String> {
            Ok(self.0)
        }
    }
    let owner = TestAuthority::new(FIRST);
    let (mut output, mut presenter) = Presenter::pair(owner.clone());
    let events = Events::default();
    let mut chain = Chain::new(owner.source(FIRST)).unwrap();
    output.bind(&chain.source).unwrap();
    chain.presentation = Some(output);
    chain.admit(FIRST, config(FIRST), open(&events)).unwrap();
    chain
        .admit(FIRST, au(FIRST, 0, 0), |_| unreachable!())
        .unwrap();
    let mut sharp = Sharp(false);
    presenter.service(&owner, &mut sharp).unwrap();
    assert_eq!(presenter.report().enqueued, 0);
    assert!(presenter.image_deadline().is_none());
    owner.set(Some(NEXT));
    assert!(!presenter.quiesce(&owner, &mut sharp).unwrap());
    sharp.0 = true;
    assert!(presenter.quiesce(&owner, &mut sharp).unwrap());
    assert!(presenter.report().last_attempt.is_none());
}

#[tokio::test(start_paused = true)]
async fn presentation_handoff_keeps_only_latest_and_flushes_before_successor() {
    use crate::presentation::{Presenter, Renderer};
    use std::time::Duration;
    use tokio::time::advance;

    #[derive(Default)]
    struct Display {
        ready: bool,
        calls: Vec<(VideoScope, u64)>,
        order: Vec<&'static str>,
    }
    impl Renderer<Owned> for Display {
        fn enqueue(
            &mut self,
            scope: VideoScope,
            meta: AuMeta,
            _: &Owned,
            _: PictureStamp,
        ) -> Result<EnqueueStatus, String> {
            if self.ready {
                self.calls.push((scope, meta.sequence));
                self.order.push("enqueue");
            }
            Ok(if self.ready {
                EnqueueStatus::Enqueued(0)
            } else {
                EnqueueStatus::Busy
            })
        }

        fn flush(&mut self) -> Result<bool, String> {
            self.order.push("flush");
            Ok(self.ready)
        }
    }

    let owner = TestAuthority::new(FIRST);
    let (mut output, mut presenter) = Presenter::pair(owner.clone());
    let events = Events::default();
    let releases = || {
        events
            .borrow()
            .iter()
            .filter(|e| **e == "release image")
            .count()
    };
    let mut chain = Chain::new(owner.source(FIRST)).unwrap();
    output.bind(&chain.source).unwrap();
    chain.presentation = Some(output);
    chain.admit(FIRST, config(FIRST), open(&events)).unwrap();

    let mut display = Display::default();
    chain
        .admit(FIRST, au(FIRST, 0, 0), |_| unreachable!())
        .unwrap();
    presenter.service(&owner, &mut display).unwrap();
    assert_eq!(releases(), 0, "not-ready retains only the newest output");
    advance(Duration::from_millis(10)).await;
    chain
        .admit(FIRST, au(FIRST, 1, 1), |_| unreachable!())
        .unwrap();
    assert_eq!(releases(), 1, "replacement released the original owner");
    advance(Duration::from_millis(3)).await;
    display.ready = true;
    presenter.service(&owner, &mut display).unwrap();
    presenter.service(&owner, &mut display).unwrap();
    assert_eq!(display.calls, [(FIRST, 1)], "no duplicate enqueue");
    assert!(presenter.image_deadline().is_none());
    presenter.observe(presenter.last_submission());
    let timing = presenter.timing();
    assert_eq!(timing.decode_to_enqueue.samples, 1);
    assert_eq!(timing.decode_to_enqueue.max, Duration::from_millis(3));
    assert!(presenter.image_deadline().is_some());
    advance(Duration::from_millis(246)).await;
    assert!(presenter.image_deadline().is_some());
    presenter.service(&owner, &mut display).unwrap();
    advance(Duration::from_millis(1)).await;
    assert!(
        presenter.image_deadline().is_none(),
        "an unchanged image cannot keep a drag live"
    );
    let idle = Duration::from_secs(180);
    advance(idle - Duration::from_millis(247)).await;
    presenter.service(&owner, &mut display).unwrap();
    assert!(presenter.image_deadline().is_none());
    let timing = presenter.timing();
    assert_eq!(timing.since_last_enqueue, Some(idle));
    assert_eq!(
        timing.inter_enqueue.samples, 0,
        "still waiting, not a gap yet"
    );
    assert_eq!(releases(), 2);

    chain
        .admit(FIRST, au(FIRST, 2, 2), |_| unreachable!())
        .unwrap();
    // The local reset may retire output before verified control advances.
    display.ready = false;
    assert!(
        presenter
            .quiesce(&TestAuthority::new(FIRST), &mut display)
            .is_err()
    );
    assert!(!presenter.quiesce(&owner, &mut display).unwrap());
    assert_eq!(releases(), 3, "old pending image released on rollover");
    assert!(
        presenter.image_deadline().is_none(),
        "old displayed image is no longer an input target"
    );
    assert_eq!(display.order, ["enqueue", "flush"]);
    chain
        .admit(FIRST, au(FIRST, 3, 3), |_| unreachable!())
        .unwrap();
    assert_eq!(
        releases(),
        4,
        "late completion cannot repopulate revoked scope"
    );
    chain.retire().unwrap();
    assert!(
        chain.advance(owner.source(NEXT)).is_err(),
        "reset has no successor authority"
    );
    owner.set(Some(NEXT));
    let foreign = TestAuthority::new(NEXT);
    assert!(chain.advance(foreign.source(NEXT)).is_err());
    let output = chain.presentation.as_mut().unwrap();
    assert!(output.bind(&foreign.source(NEXT)).is_err());
    assert!(output.bind(&owner.source(FIRST)).is_err());
    assert!(chain.retired);
    chain.advance(owner.source(NEXT)).unwrap();
    chain.admit(NEXT, config(NEXT), open(&events)).unwrap();
    chain
        .admit(NEXT, au(NEXT, 0, 4), |_| unreachable!())
        .unwrap();
    presenter.service(&owner, &mut display).unwrap();
    assert_eq!(display.calls, [(FIRST, 1)], "flush may still be pending");
    display.ready = true;
    presenter.service(&owner, &mut display).unwrap();
    assert_eq!(
        display.calls,
        [(FIRST, 1)],
        "flush completion is its own tick"
    );
    presenter.service(&owner, &mut display).unwrap();
    assert_eq!(display.calls, [(FIRST, 1), (NEXT, 0)]);
    presenter.observe(presenter.last_submission());
    assert!(presenter.image_deadline().is_some());
    let timing = presenter.timing();
    assert_eq!(timing.inter_enqueue.samples, 1);
    assert_eq!(timing.inter_enqueue_over_250ms, 1);
    assert_eq!(timing.inter_enqueue.max, idle);
    assert_eq!(timing.decode_to_enqueue.samples, 2);
    assert_eq!(timing.decode_to_enqueue.total, Duration::from_millis(3));
    assert_eq!(releases(), 5);

    chain
        .admit(NEXT, au(NEXT, 1, 5), |_| unreachable!())
        .unwrap();
    display.ready = false;
    presenter.service(&owner, &mut display).unwrap();
    advance(Duration::from_millis(251)).await;
    display.ready = true;
    presenter.service(&owner, &mut display).unwrap();
    assert_eq!(display.calls.last(), Some(&(NEXT, 1)));
    assert_eq!(presenter.timing().since_last_enqueue, Some(Duration::ZERO));
    assert!(
        presenter.image_deadline().is_none(),
        "backpressure must not refresh a stale input target"
    );
    let third = VideoScope {
        control_generation: 3,
        video_generation: 3,
        ..NEXT
    };
    owner.set(Some(third));
    display.ready = false;
    assert!(!presenter.quiesce(&owner, &mut display).unwrap());
    chain.retire().unwrap();
    display.ready = true;
    assert!(presenter.quiesce(&owner, &mut display).unwrap());
    assert!(display.order.ends_with(&["enqueue", "flush", "flush"]));
    chain.advance(owner.source(third)).unwrap();
    assert_eq!(chain.report().received, 0);
    chain.admit(third, config(third), open(&events)).unwrap();
    assert!(
        chain
            .admit(third, au(third, 0, 4), |_| unreachable!())
            .is_err(),
        "fresh decoder must keep the generation-two capture watermark"
    );
    chain
        .admit(third, au(third, 0, 6), |_| unreachable!())
        .unwrap();
    assert_eq!(chain.session.as_ref().unwrap().1.timings, [(0, 33_333)]);
    presenter.service(&owner, &mut display).unwrap();
    chain
        .admit(third, au(third, 1, 7), |_| unreachable!())
        .unwrap();
    owner.set(None);
    presenter.service(&owner, &mut display).unwrap();
    assert_eq!(
        releases(),
        8,
        "observed control close releases the pending image"
    );
    assert_eq!(
        display.calls,
        [(FIRST, 1), (NEXT, 0), (NEXT, 1), (third, 0)]
    );
    assert_eq!(display.order.last(), Some(&"flush"));
    let before = events.borrow().iter().filter(|e| **e == "complete").count();
    assert_eq!(before, 8, "coalesce images, not compressed references");
    chain.retire().unwrap();
    assert_eq!(releases(), 8);
}

#[test]
fn presentation_handoff_retirement_releases_pending_before_native_shutdown() {
    use crate::presentation::Presenter;

    let owner = TestAuthority::new(FIRST);
    let (mut output, presenter) = Presenter::<Owned, _>::pair(owner.clone());
    let events = Events::default();
    let mut chain = Chain::new(owner.source(FIRST)).unwrap();
    output.bind(&chain.source).unwrap();
    chain.presentation = Some(output);
    chain.admit(FIRST, config(FIRST), open(&events)).unwrap();
    chain
        .admit(FIRST, au(FIRST, 0, 0), |_| unreachable!())
        .unwrap();
    assert!(
        chain.latest.is_none(),
        "there is no second consumer-side retain"
    );
    chain.retire().unwrap();
    assert_eq!(
        events.borrow().as_slice(),
        [
            "create",
            "submit",
            "wait",
            "complete",
            "release image",
            "drain",
            "invalidate",
            "drop context"
        ]
    );
    drop(presenter);
    drop(chain);
    assert_eq!(
        events
            .borrow()
            .iter()
            .filter(|e| **e == "release image")
            .count(),
        1
    );
}

#[tokio::test]
async fn scheduler_ticks_during_pending_control_and_flushes_before_replacement() {
    use crate::presentation::{Presenter, Renderer};
    use std::{future::poll_fn, task::Poll, time::Duration};
    use union_core::{session::ClientUpdate, wire::CAP_VIDEO};
    use union_net::{DataKind, InputLab, SessionFailure};

    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        Enqueue(VideoScope, u64),
        Flush(bool),
    }
    #[derive(Default)]
    struct Display {
        calls: Vec<Call>,
        flush_done: bool,
    }
    impl Renderer<Owned> for Display {
        fn enqueue(
            &mut self,
            scope: VideoScope,
            meta: AuMeta,
            _: &Owned,
            _: PictureStamp,
        ) -> Result<EnqueueStatus, String> {
            self.calls.push(Call::Enqueue(scope, meta.sequence));
            Ok(EnqueueStatus::Enqueued(0))
        }
        fn flush(&mut self) -> Result<bool, String> {
            self.calls.push(Call::Flush(self.flush_done));
            Ok(self.flush_done)
        }
    }

    tokio::time::timeout(Duration::from_secs(8), async {
        let lab = InputLab::new_video().unwrap();
        let (host, mut client) = lab.pair().await.unwrap();
        assert_eq!(client.info().capabilities, CAP_VIDEO);
        let command = host.control();
        let outgoing = host.data();
        let incoming = client.data();
        let exercise = async {
            let reader_source = async || {
                // Only an ordinary typed preamble; the image owners below
                // are in-process doubles, with no decoder or AppKit.
                let (_writer, reader) =
                    tokio::try_join!(outgoing.open(DataKind::Video), incoming.accept(),).unwrap();
                let reader = reader.into_video().unwrap();
                Source {
                    owner: reader.presentation_authority(),
                    scope: reader.scope(),
                }
            };
            let old = reader_source().await;
            let (mut output, mut presenter) = Presenter::pair(old.owner.clone());
            let events = Events::default();
            let mut display = Display::default();
            let publish =
                |output: &mut Output<_, _>, source: &Source<PresentationAuthority>, seq| {
                    let Record::AccessUnit(au) = au(source.scope, seq, seq) else {
                        unreachable!();
                    };
                    assert!(
                        !output
                            .complete(
                                source,
                                au.meta(),
                                Owned(events.clone()),
                                tokio::time::Instant::now(),
                                tokio::time::Instant::now()
                            )
                            .unwrap()
                    );
                };
            output.bind(&old).unwrap();
            publish(&mut output, &old, 0);

            poll_fn(|cx| {
                // No peer command was issued yet. The same scheduler first
                // polls read, then triggers a synchronous tick on Pending.
                assert!(client.poll_receive(cx).is_pending());
                presenter.service_control(&client, &mut display).unwrap();
                Poll::Ready(())
            })
            .await;
            assert_eq!(display.calls, [Call::Enqueue(old.scope, 0)]);
            publish(&mut output, &old, 1); // Must not enqueue after the verified notice.
            command.advance_generation().unwrap();
            assert_eq!(
                poll_fn(|cx| client.poll_receive(cx)).await.unwrap(),
                ClientUpdate::GenerationChanged,
            );
            assert!(!old.is_current());
            presenter.service_control(&client, &mut display).unwrap();
            assert_eq!(
                display.calls,
                [Call::Enqueue(old.scope, 0), Call::Flush(false)]
            );
            assert_eq!(events.borrow().len(), 2, "revoked pending image released");

            let generation = client.info().generation;
            command
                .status()
                .wait_for(|status| status.info.generation == generation)
                .await
                .unwrap();
            let next = reader_source().await;
            assert_eq!(
                next.scope.control_generation,
                old.scope.control_generation + 1
            );
            assert!(next.is_current());
            output.bind(&next).unwrap();
            publish(&mut output, &next, 0);
            presenter.service_control(&client, &mut display).unwrap();
            display.flush_done = true;
            presenter.service_control(&client, &mut display).unwrap();
            assert_eq!(
                display.calls,
                [
                    Call::Enqueue(old.scope, 0),
                    Call::Flush(false),
                    Call::Flush(false),
                    Call::Flush(true)
                ],
            );
            presenter.service_control(&client, &mut display).unwrap();
            assert_eq!(display.calls.last(), Some(&Call::Enqueue(next.scope, 0)));

            publish(&mut output, &next, 1);
            let (closed, stopped) = tokio::join!(biased;
                poll_fn(|cx| client.poll_receive(cx)), lab.shutdown_host(),
            );
            let Err(SessionFailure::Connection(error)) = closed else {
                panic!("expected orderly peer close while reading: {closed:?}");
            };
            assert_eq!(error.to_string(), "closed by peer: shutdown (code 0)");
            stopped.unwrap();
            assert!(!next.is_current());
            presenter.service_control(&client, &mut display).unwrap();
            assert_eq!(
                display.calls,
                [
                    Call::Enqueue(old.scope, 0),
                    Call::Flush(false),
                    Call::Flush(false),
                    Call::Flush(true),
                    Call::Enqueue(next.scope, 0),
                    Call::Flush(true)
                ],
            );
            assert_eq!(
                events.borrow().len(),
                4,
                "all synthetic image owners released"
            );
            client.shutdown().await.unwrap();
        };
        let (host_end, ()) = tokio::join!(host.run(), exercise);
        host_end.unwrap();
    })
    .await
    .expect("scheduler watchdog");
}
