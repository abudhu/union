use union_core::audio::{
    BLOCK_US, Format, Jitter, Layout, Pcm, PlaybackBlock, PlaybackClock, PlaybackPacket,
};

const FORMAT: Format = Format {
    rate: 48_000,
    layout: Layout::Stereo,
    pcm: Pcm::Float32,
};
const SESSION: [u8; 16] = [7; 16];

fn tone() -> Vec<u8> {
    (0..FORMAT.frames())
        .flat_map(|i| {
            let v = (std::f32::consts::TAU * 440.0 * i as f32 / 48_000.0).sin() * 0.5;
            [v, -v].into_iter().flat_map(f32::to_le_bytes)
        })
        .collect()
}

fn packet(seq: u64, capture: u64, pcm: Vec<u8>) -> PlaybackPacket {
    PlaybackPacket {
        generation: 1,
        sequence: seq,
        endpoint: 1,
        capture_us: capture,
        format: FORMAT,
        pcm,
    }
}

#[test]
fn audio_wire_native_format_silence_and_binding() {
    let data = packet(8, 100_000, tone());
    let wire = data.encode(SESSION).unwrap();
    assert_eq!(
        PlaybackPacket::decode(&wire, SESSION, 1).unwrap().pcm,
        data.pcm
    );
    assert!(PlaybackPacket::decode(&wire, [3; 16], 1).is_none());
    assert!(PlaybackPacket::decode(&wire, SESSION, 2).is_none());
    assert!(PlaybackPacket::decode(&wire[..wire.len() - 1], SESSION, 1).is_none());
    assert!(packet(8, 100_000, vec![0; 2]).encode(SESSION).is_none());
    let silence = packet(9, 100_000 + BLOCK_US, vec![]);
    let wire = silence.encode(SESSION).unwrap();
    assert!(
        PlaybackPacket::decode(&wire, SESSION, 1)
            .unwrap()
            .pcm
            .is_empty()
    );
}

#[test]
fn audio_jitter_reorders_and_drops_late_blocks_without_replay() {
    let mut jitter = Jitter::new(FORMAT);
    let block = |seq, t| PlaybackBlock::from_packet(packet(seq, t, tone())).unwrap();
    assert!(jitter.push(block(2, 102_500), 110_000));
    assert!(jitter.push(block(1, 100_000), 111_000));
    assert!(!jitter.push(block(1, 100_000), 112_000));
    let mut out = [0.0; 480];
    jitter.render(144_000, &mut out);
    assert!(out.iter().any(|&sample| sample > 0.4));
    assert!(out.chunks_exact(2).all(|s| s[0] == -s[1]));
    assert!(!jitter.push(block(3, 105_000), 190_000));
    jitter.render(190_000, &mut out);
    assert_eq!(out, [0.0; 480]);
}

#[test]
fn audio_clock_tracks_long_run_skew_without_rebasing_on_stale_arrival() {
    for direction in [-1, 1] {
        let mut clock = PlaybackClock::default();
        for tick in 1_u64..=3_000 {
            let arrival = tick * 100_000;
            let skew = direction * tick as i64 * 20;
            let capture = (arrival - 6_000).checked_add_signed(skew).unwrap();
            let aligned = clock
                .align(capture, arrival)
                .expect("fresh despite long-run skew");
            if tick > 100 {
                assert!((arrival - 5_000).abs_diff(aligned) < 1_000);
            }
        }
        assert_eq!(clock.align(100_000, 300_001_000), None);
    }
}

#[test]
fn audio_clock_slews_across_render_jitter_without_chasing_network_arrival() {
    let mut jitter = Jitter::new(FORMAT);
    let pcm: Vec<_> = [0.5_f32, -0.5]
        .into_iter()
        .cycle()
        .take(FORMAT.frames() * 2)
        .flat_map(f32::to_le_bytes)
        .collect();
    for sequence in 1..=24 {
        let stamp = 100_000 + (sequence - 1) * BLOCK_US;
        assert!(jitter.push(
            PlaybackBlock::from_packet(packet(sequence, stamp, pcm.clone())).unwrap(),
            stamp + (sequence % 3) * 7_000
        ));
    }
    let mut render = [3.0; 480];
    jitter.render(120_000, &mut render);
    assert_eq!(render, [0.0; 480]);
    jitter.render(145_000, &mut render);
    assert!(render.chunks_exact(2).all(|s| s == [0.5, -0.5]));
    for delta in [5_001, 10_003, 15_004, 20_006] {
        jitter.render(145_000 + delta, &mut render);
        assert!(render.chunks_exact(2).all(|s| s == [0.5, -0.5]));
    }
    jitter.render(220_000, &mut render);
    assert_eq!(render, [0.0; 480]);
}

#[test]
fn audio_silence_and_reconnect_have_no_old_samples() {
    let mut old = Jitter::new(FORMAT);
    old.push(
        PlaybackBlock::from_packet(packet(1, 10_000, tone())).unwrap(),
        11_000,
    );
    let mut successor = Jitter::new(FORMAT);
    successor.push(
        PlaybackBlock::from_packet(packet(1, 10_000, vec![])).unwrap(),
        11_000,
    );
    let mut render = [3.0; 240];
    successor.render(50_000, &mut render);
    assert_eq!(render, [0.0; 240]);
    old.clear();
    old.render(50_000, &mut render);
    assert_eq!(render, [0.0; 240]);
}
