use super::*;
use crate::{DataKind, DataStreams};
use union_core::{
    audio::{Format, Layout, Pcm},
    session::SessionInfo,
    wire::{CAP_INPUT, CAP_VIDEO},
};

async fn pair(host_profile: &[u8], client_profile: &[u8]) -> (DataStreams, DataStreams) {
    let (host_id, host_pin) = memory::identity(Role::Host).unwrap();
    let (viewer_id, viewer_pin) = memory::identity(Role::Client).unwrap();
    let (host, viewer) =
        memory::endpoints_with_alpn(&host_id, &viewer_pin, Duration::ZERO, host_profile).unwrap();
    let mut dial = client_config_with_alpn(&viewer_id, &host_pin, client_profile).unwrap();
    dial.transport_config(view_transport(Role::Client, client_profile));
    let (host_link, client_link) = tokio::join!(
        async { host.accept().await.unwrap().unwrap() },
        viewer
            .connect_with(dial, memory::HOST.into(), Role::Host.dns_name())
            .unwrap()
    );
    let info = SessionInfo {
        session: [0x13; 16],
        generation: 1,
        capabilities: CAP_VIDEO | CAP_INPUT,
    };
    (
        DataStreams::new(&host_link, Role::Host, info, INTERACTIVE_ALPN),
        DataStreams::new(&client_link.unwrap(), Role::Client, info, INTERACTIVE_ALPN),
    )
}

#[tokio::test]
async fn playback_audio_requires_both_tls_opt_ins_without_breaking_legacy_video() {
    for profiles in [
        [INTERACTIVE_ALPN, INTERACTIVE_ALPN],
        [INTERACTIVE_ALPN, PLAYBACK_AUDIO_ALPN],
        [PLAYBACK_AUDIO_ALPN, INTERACTIVE_ALPN],
    ] {
        let (host, viewer) = pair(profiles[0], profiles[1]).await;
        assert!(host.playback_writer().is_none());
        assert!(viewer.playback_reader().is_none());
        let (_writer, reader) = tokio::join!(host.open(DataKind::Video), viewer.accept());
        assert_eq!(reader.unwrap().kind(), DataKind::Video);
    }
}

#[tokio::test]
async fn playback_audio_yields_on_video_rebind_and_revokes_pending_read() {
    let (host, viewer) = pair(PLAYBACK_AUDIO_ALPN, PLAYBACK_AUDIO_ALPN).await;
    let mut audio = host.playback_writer().unwrap();
    let mut listening = viewer.playback_reader().unwrap();
    assert!(host.playback_reader().is_none() && viewer.playback_writer().is_none());
    assert!(host.playback_writer().is_none() && viewer.playback_reader().is_none());
    let format = Format {
        rate: 48_000,
        layout: Layout::Stereo,
        pcm: Pcm::Float32,
    };
    let send =
        |audio: &mut crate::PlaybackWriter| audio.try_send(1, audio.elapsed_us(), format, vec![]);
    assert!(!send(&mut audio), "audio must yield until there is video");
    let (out, rx) = tokio::join!(host.open(DataKind::Video), viewer.accept());
    assert!(out.is_ok());
    assert_eq!(rx.unwrap().kind(), DataKind::Video);
    assert!(send(&mut audio));
    assert!(
        !send(&mut audio),
        "audio must not queue behind another datagram"
    );
    let silent = tokio::time::timeout(Duration::from_secs(1), listening.next_packet())
        .await
        .unwrap()
        .unwrap();
    assert!(silent.pcm.is_empty());
    let sample = [0.5_f32.to_le_bytes(), (-0.5_f32).to_le_bytes()].concat();
    let signal = sample.repeat(format.frames());
    assert!(audio.try_send(1, audio.elapsed_us(), format, signal.clone()));
    let rendered = tokio::time::timeout(Duration::from_secs(1), listening.next_packet())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rendered.pcm, signal);
    drop(out);
    assert!(
        !send(&mut audio),
        "audio must yield while video is rebinding"
    );
    viewer.stop_audio();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), listening.next_packet())
            .await
            .unwrap()
            .is_none()
    );
    assert!(viewer.playback_reader().is_none());
    host.retire(|| {});
    assert!(!send(&mut audio));
}
