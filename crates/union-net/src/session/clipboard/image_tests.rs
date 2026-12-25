use super::*;
use crate::image::{ImageSync, NativeImage};
use union_core::clipboard_image::{Pixels, encode};

const BOTH: Directions = Directions {
    send: true,
    receive: true,
};
const SEND: Directions = Directions {
    send: true,
    receive: false,
};
const RECEIVE: Directions = Directions {
    send: false,
    receive: true,
};
const TICK: Duration = Duration::from_millis(16);

fn fixture(color: u8) -> Vec<u8> {
    encode(&Pixels {
        width: 2,
        height: 1,
        rgba: vec![color, 0, 0, 255, 0, color, 0, 255],
    })
    .unwrap()
}

#[tokio::test(start_paused = true)]
async fn extension_matrix_selects_exact_intersection_on_admitted_control() {
    let profile = |bits| crate::InteractiveExtensions {
        images: bits & 1 != 0,
        playback_audio: bits & 2 != 0,
    };
    let names = [
        b"union-control/2".as_slice(),
        b"union-control/2+image/1",
        b"union-control/2+audio/1",
        b"union-control/2+image/1+audio/1",
    ];
    for h in 0..4 {
        for m in 0..4 {
            let lab = InputLab::with_extensions(profile(h), profile(m)).unwrap();
            let (host, mac) = lab.pair().await.unwrap();
            assert_eq!(host.info(), mac.info());
            assert!(mac.lease_id().is_none());
            let expected = names[h & m];
            for link in [&host.owner.link.0, &mac.link.0] {
                let tls = link
                    .handshake_data()
                    .unwrap()
                    .downcast::<quinn::crypto::rustls::HandshakeData>()
                    .unwrap();
                assert_eq!(tls.protocol.as_deref(), Some(expected));
            }
            assert_eq!(host.clipboard_images(BOTH).is_some(), h & m & 1 != 0);
            assert_eq!(mac.clipboard_images(BOTH).is_some(), h & m & 1 != 0);
            assert_eq!(host.data().playback_writer().is_some(), h & m & 2 != 0);
            assert_eq!(mac.data().playback_reader().is_some(), h & m & 2 != 0);
            assert!(host.data().playback_reader().is_none());
            assert!(mac.data().playback_writer().is_none());
            assert!(mac.data().file_sharing(Directions::default()).is_none());
            drop((host, mac));
            lab.shutdown().await.unwrap();
        }
    }
}

#[tokio::test(start_paused = true)]
async fn combined_profile_routes_three_independent_clipboards_and_fences_old_scope() {
    let opts = crate::InteractiveExtensions {
        images: true,
        playback_audio: true,
    };
    let lab = InputLab::with_extensions(opts, opts).unwrap();
    let (host, mac) = lab.pair().await.unwrap();
    let host_data = host.data();
    let mac_data = mac.data();
    let mut host_files = host_data.file_sharing(SEND).unwrap();
    let mut mac_files = mac_data.file_sharing(RECEIVE).unwrap();
    let (files, (ht, hi)) = tokio::join!(
        async { tokio::try_join!(host_files.negotiate(), mac_files.negotiate()).unwrap() },
        async {
            let mut hi = host.clipboard_images(RECEIVE).unwrap().0;
            let mut mi = mac.clipboard_images(SEND).unwrap().0;
            let mut ht = host.clipboard(SEND).unwrap();
            let mut mt = mac.clipboard(RECEIVE).unwrap();
            for _ in 0..100 {
                for lane in [&mut ht, &mut mt, &mut hi, &mut mi] {
                    if lane.update(Some(1)).unwrap().is_some() {
                        lane.mark_baseline().unwrap();
                    }
                }
                if [&ht, &mt, &hi, &mi].iter().all(|lane| lane.synchronized()) {
                    break;
                }
                sleep(TICK).await;
            }
            assert!([&ht, &mt, &hi, &mi].iter().all(|lane| lane.synchronized()));
            (ht, hi)
        },
    );
    assert!(files.0.send && !files.0.receive && !files.1.send && files.1.receive);
    host_data.fence_generation(2);
    assert!(!ht.ready() && !hi.ready() && !host_files.is_live());
    drop((host, mac));
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn image_alpn_asymmetric_and_idle_image_slot_do_not_change_text() {
    for (want_host, want_mac) in [(false, false), (true, false), (false, true), (true, true)] {
        let lab = InputLab::with_image_consent(want_host, want_mac).unwrap();
        let (host, mut mac) = lab.pair().await.unwrap();
        assert_eq!(host.info(), mac.info());
        assert_eq!(mac.info().capabilities, CAP_INPUT | CAP_VIDEO);
        assert!(mac.lease_id().is_none());
        let h = host.clipboard_images(BOTH);
        let m = mac.clipboard_images(BOTH);
        assert_eq!(h.is_some(), want_host && want_mac);
        assert_eq!(m.is_some(), want_host && want_mac);
        // If reserved, never start DI/1: index 1 carries no bytes at all.
        let mut h_text = host.clipboard(BOTH).unwrap();
        let mut m_text = mac.clipboard(BOTH).unwrap();
        for _ in 0..100 {
            if h_text.update(Some(1)).unwrap().is_some() {
                h_text.mark_baseline().unwrap();
            }
            if m_text.update(Some(1)).unwrap().is_some() {
                m_text.mark_baseline().unwrap();
            }
            if h_text.synchronized() && m_text.synchronized() {
                break;
            }
            sleep(TICK).await;
        }
        assert!(h_text.synchronized() && m_text.synchronized());
        let text = "private synthetic Unicode 🧪";
        m_text
            .send(TextFrame::Offer {
                id: 1,
                text: text.into(),
            })
            .unwrap();
        let mut received = false;
        for _ in 0..50 {
            sleep(TICK).await;
            h_text.update(Some(1)).unwrap();
            if let Some(TextFrame::Offer { id: 1, text: s }) = h_text.receive().unwrap() {
                assert_eq!(s, text);
                received = true;
                break;
            }
        }
        assert!(received);
        mac.desktop_pulse().await.unwrap();
        assert!(mac.live_info().is_some());
        drop((h, m, h_text, m_text, host, mac));
        lab.shutdown().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn image_stream_flow_control_leaves_two_video_grants_text_and_control() {
    let lab = InputLab::with_image_consent(true, true).unwrap();
    let (mut host, mut mac) = lab.pair().await.unwrap();
    let _text_grant = host.clipboard(BOTH).unwrap();
    let (mut mac_image, _unread_image) = mac.link.0.open_bi().await.unwrap();
    mac_image.write_all(b"DI").await.unwrap();
    let (mut host_image, _image_input) = host.owner.link.0.accept_bi().await.unwrap();
    let (mut mac_text, _unread_text) = mac.link.0.open_bi().await.unwrap();
    mac_text.write_all(b"DU").await.unwrap();
    let (mut host_text, _text_input) = host.owner.link.0.accept_bi().await.unwrap();
    let mut video = host.owner.link.0.open_uni().await.unwrap();
    let mut replacement = host.owner.link.0.open_uni().await.unwrap();
    const GRANT: usize = 640 * 1024;
    let fill = vec![0; GRANT];
    // No Mac data lane is read, including both raw synthetic video streams.
    timeout(IO_LIMIT, async {
        tokio::try_join!(
            host_image.write_all(&fill),
            host_text.write_all(&fill),
            video.write_all(&fill),
            replacement.write_all(&fill)
        )
    })
    .await
    .unwrap()
    .unwrap();
    assert!(
        pin!(host_image.write(b"over credit"))
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    host.runtime
        .send(
            &host.owner,
            &mut host.control.as_mut().unwrap().send,
            host.data
                .presentation_authority()
                .current_scope()
                .unwrap()
                .control_generation,
            Control::DesktopPulse {
                session: mac.info().session,
            },
        )
        .await
        .unwrap();
    timeout(IO_LIMIT, std::future::poll_fn(|cx| mac.poll_receive(cx)))
        .await
        .unwrap()
        .unwrap();
    drop((host, mac));
    lab.shutdown().await.unwrap();
}

struct Board {
    count: u64,
    clipboard: Vec<u8>,
    snapshots: u64,
    writes: u64,
    open: bool,
    active: bool,
}

impl Board {
    fn new(color: u8) -> Self {
        Self {
            count: 1,
            clipboard: fixture(color),
            snapshots: 0,
            writes: 0,
            open: false,
            active: true,
        }
    }
    fn copy(&mut self, png: Vec<u8>) {
        self.count += 1;
        self.clipboard = png;
    }
}

impl NativeImage for Board {
    fn active(&self) -> bool {
        self.active
    }
    fn begin(&mut self, _: Directions) -> Option<u64> {
        self.open = true;
        Some(self.count)
    }
    fn stop(&mut self) {
        self.open = false
    }
    fn counter(&self) -> Option<u64> {
        self.open.then_some(self.count)
    }
    fn snapshot(&mut self) -> Option<(u64, Option<Vec<u8>>)> {
        self.snapshots += 1;
        self.open
            .then(|| (self.count, Some(self.clipboard.clone())))
    }
    fn write(
        &mut self,
        expected: u64,
        png: &[u8],
        pixels: Pixels,
        allowed: &dyn Fn() -> bool,
    ) -> Option<u64> {
        assert_eq!((pixels.width, pixels.height), (2, 1));
        if !self.active || !self.open || self.count != expected || !allowed() {
            return None;
        }
        self.copy(png.to_vec());
        self.writes += 1;
        Some(self.count)
    }
}

async fn drive(
    h: (&mut ImageSync, &mut Board),
    m: (&mut ImageSync, &mut Board),
    token: Option<u64>,
) {
    for _ in 0..36 {
        h.0.tick(token, h.1);
        m.0.tick(token, m.1);
        sleep(TICK).await;
    }
}

#[tokio::test(start_paused = true)]
async fn image_sync_requires_fresh_copies_in_both_directions_and_never_echoes() {
    let lab = InputLab::with_image_consent(true, true).unwrap();
    let (h, m) = lab.pair().await.unwrap();
    assert!(h.clipboard_images(Directions::default()).is_none());
    let (mut host, mut mac) = (
        ImageSync::new(h.clipboard_images(BOTH).unwrap()),
        ImageSync::new(m.clipboard_images(BOTH).unwrap()),
    );
    let (mut win, mut appkit) = (Board::new(10), Board::new(20));
    drive((&mut host, &mut win), (&mut mac, &mut appkit), Some(1)).await;
    assert_eq!((win.snapshots, appkit.snapshots), (0, 0));
    assert_eq!((win.writes, appkit.writes), (0, 0));
    assert!(win.open && appkit.open);
    for color in [31, 31] {
        // copied again, not an echo or content-based duplicate
        appkit.copy(fixture(color));
        drive((&mut host, &mut win), (&mut mac, &mut appkit), Some(1)).await;
        assert_eq!(win.clipboard, fixture(color));
    }
    assert_eq!((win.snapshots, appkit.snapshots), (0, 2));
    assert_eq!((win.writes, appkit.writes), (2, 0));
    win.copy(fixture(75));
    drive((&mut host, &mut win), (&mut mac, &mut appkit), Some(1)).await;
    assert_eq!(appkit.clipboard, fixture(75));
    assert_eq!((win.writes, appkit.writes), (2, 1));
    appkit.copy(b"not a PNG".to_vec());
    drive((&mut host, &mut win), (&mut mac, &mut appkit), Some(1)).await;
    assert_eq!((win.writes, appkit.writes), (2, 1));
    assert!(!host.failed() && !mac.failed());
    drop(h);
    lab.shutdown().await.unwrap();
    mac.tick(Some(1), &mut appkit);
    assert!(!appkit.open);
}

#[tokio::test(start_paused = true)]
async fn image_direction_mismatch_never_opens_either_native_board() {
    let lab = InputLab::with_image_consent(true, true).unwrap();
    let (h, m) = lab.pair().await.unwrap();
    let (mut host, mut mac) = (
        ImageSync::new(h.clipboard_images(SEND).unwrap()),
        ImageSync::new(m.clipboard_images(SEND).unwrap()),
    );
    let (mut win, mut appkit) = (Board::new(10), Board::new(20));
    drive((&mut host, &mut win), (&mut mac, &mut appkit), Some(1)).await;
    assert!(!win.open && !appkit.open);
    assert_eq!(
        (win.snapshots, appkit.snapshots, win.writes, appkit.writes),
        (0, 0, 0, 0)
    );
    assert!(host.failed());
    assert!(m.live_info().is_some());
    drop((h, m));
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn image_inflight_never_replaces_a_newer_copy_or_replays_across_pause() {
    let lab = InputLab::with_image_consent(true, true).unwrap();
    let (h, m) = lab.pair().await.unwrap();
    let (mut host, mut mac) = (
        ImageSync::new(h.clipboard_images(RECEIVE).unwrap()),
        ImageSync::new(m.clipboard_images(SEND).unwrap()),
    );
    let (mut win, mut appkit) = (Board::new(10), Board::new(20));
    drive((&mut host, &mut win), (&mut mac, &mut appkit), Some(1)).await;
    appkit.copy(fixture(31));
    mac.tick(Some(1), &mut appkit); // Offer
    sleep(TICK).await;
    host.tick(Some(1), &mut win); // Request using counter 1
    sleep(TICK).await;
    mac.tick(Some(1), &mut appkit); // Body in flight
    win.copy(fixture(90));
    drive((&mut host, &mut win), (&mut mac, &mut appkit), Some(1)).await;
    assert_eq!(win.clipboard, fixture(90));
    assert_eq!((win.writes, win.snapshots, appkit.writes), (0, 0, 0));

    appkit.copy(fixture(42));
    mac.tick(Some(1), &mut appkit);
    sleep(TICK).await;
    host.tick(Some(1), &mut win);
    mac.tick(None, &mut appkit); // Request does not survive the source pause
    sleep(TICK).await;
    host.tick(Some(1), &mut win);
    assert!(!win.open && !appkit.open);
    appkit.copy(fixture(54));
    drive((&mut host, &mut win), (&mut mac, &mut appkit), Some(2)).await;
    assert_eq!(win.writes, 0);
    appkit.copy(fixture(66));
    mac.tick(Some(2), &mut appkit);
    sleep(TICK).await;
    host.tick(Some(2), &mut win);
    sleep(TICK).await;
    mac.tick(Some(2), &mut appkit);
    // Retire the generation with a body in flight, then keep the same native
    // token. The verified transport generation alone must force a baseline.
    for data in [&h.data, &m.data] {
        data.fence_generation(2);
    }
    host.tick(Some(2), &mut win);
    mac.tick(Some(2), &mut appkit);
    assert!(!win.open && !appkit.open);
    for data in [&h.data, &m.data] {
        data.publish_generation(2, || {});
    }
    drive((&mut host, &mut win), (&mut mac, &mut appkit), Some(2)).await;
    assert_eq!(win.writes, 0);
    appkit.copy(fixture(77));
    drive((&mut host, &mut win), (&mut mac, &mut appkit), Some(2)).await;
    assert_eq!(win.clipboard, fixture(77));
    assert_eq!((win.writes, appkit.writes), (1, 0));
    drop((h, m));
    lab.shutdown().await.unwrap();
}
