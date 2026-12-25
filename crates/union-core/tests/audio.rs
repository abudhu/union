use union_core::audio::{
    BLOCK_US, Format, Jitter, Layout, PLAYOUT_US, Pcm, PlaybackBlock, PlaybackClock, PlaybackPacket,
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

fn ramp(frame: usize, channel: usize) -> f32 {
    let value = (frame + 1) as f32 / 1024.0;
    if channel == 0 { value } else { -value }
}

fn ramp_block(format: Format, sequence: u64, capture: u64, start: usize) -> PlaybackBlock {
    let pcm = (start..start + format.frames())
        .flat_map(|frame| (0..format.channels()).flat_map(move |ch| ramp(frame, ch).to_le_bytes()))
        .collect();
    PlaybackBlock::from_packet(PlaybackPacket {
        format,
        ..packet(sequence, capture, pcm)
    })
    .unwrap()
}

fn render_ramp(jitter: &mut Jitter, format: Format, now: u64, n: usize) -> Vec<f32> {
    let mut rendered = vec![2.0; n * format.channels()];
    jitter.render(now, &mut rendered);
    rendered
}

#[test]
fn audio_aligned_ramp_is_sample_exact_across_blocks_and_callbacks() {
    let origin = 100_013;
    for rate in [48_000, 44_100] {
        for layout in [Layout::Mono, Layout::Stereo] {
            let format = Format {
                rate,
                layout,
                ..FORMAT
            };
            let n = format.frames();
            let mut jitter = Jitter::new(format);
            for i in [1, 0, 3, 2] {
                let stamp = origin + format.frame_us(i * n);
                assert!(jitter.push(
                    ramp_block(format, i as u64 + 1, stamp, i * n),
                    origin + 11_000
                ));
            }
            // Deliberately cross packet boundaries with misaligned render sizes.
            let mut start = 0;
            for count in [47, 166, 4 * n - 213] {
                let start_us = origin + format.frame_us(start) + PLAYOUT_US;
                let out = render_ramp(&mut jitter, format, start_us, count);
                for (i, samples) in out.chunks_exact(format.channels()).enumerate() {
                    for (ch, sample) in samples.iter().enumerate() {
                        assert_eq!(
                            *sample,
                            ramp(start + i, ch),
                            "{rate} Hz {layout:?}, frame {}, channel {ch}",
                            start + i
                        );
                    }
                }
                start += count;
            }
        }
    }
}

#[test]
fn audio_partial_overlap_and_underrun_never_repeat_previously_played_frames() {
    for rate in [48_000, 44_100] {
        let format = Format { rate, ..FORMAT };
        let origin = 100_013;
        let n = format.frames();
        let later = 2 * n - 11;
        let stamp = |frame| origin + format.frame_us(frame);
        let mut jitter = Jitter::new(format);
        assert!(jitter.push(ramp_block(format, 1, origin, 0), origin + 11_000));
        // Play only the tail of the first block, then make an audible-time gap.
        let out = render_ramp(&mut jitter, format, stamp(n - 5) + PLAYOUT_US, 14);
        for (i, samples) in out.chunks_exact(2).enumerate() {
            let value = if i < 5 { ramp(n - 5 + i, 0) } else { 0.0 };
            assert_eq!(samples, [value, -value]);
        }
        // The next two blocks overlap; the first has also missed nine frames.
        assert!(jitter.push(
            ramp_block(format, 2, stamp(n), n),
            stamp(n + 9) + PLAYOUT_US
        ));
        assert!(jitter.push(
            ramp_block(format, 3, stamp(later), 500),
            stamp(n + 9) + PLAYOUT_US
        ));
        assert!(!jitter.push(
            ramp_block(format, 4, origin, 600),
            stamp(n + 9) + PLAYOUT_US
        ));
        let out = render_ramp(&mut jitter, format, stamp(n + 9) + PLAYOUT_US, 2 * n);
        for (i, samples) in out.chunks_exact(2).enumerate() {
            let frame = n + 9 + i;
            let value = match frame {
                f if f < 2 * n => ramp(f, 0),
                f if f < later + n => ramp(500 + f - later, 0),
                _ => 0.0,
            };
            assert_eq!(samples, [value, -value], "{rate} Hz, frame {frame}");
        }
    }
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
fn audio_clock_does_not_bootstrap_by_aging_in_out_of_window_packets() {
    let mut clock = PlaybackClock::default();
    for i in 1..=12 {
        let elapsed = i * 1_000_000;
        assert_eq!(clock.align(elapsed, elapsed + 70_000), None);
        assert_eq!(clock.align(elapsed + 115_001, elapsed + 100_000), None);
    }
    let capture = 13_000_000;
    assert_eq!(clock.align(capture, capture + 9_000), Some(capture));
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
