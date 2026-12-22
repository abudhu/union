//! Synthetic state and byte tests; none invoke Media Foundation.
use crate::stream::*;
use std::time::{Duration, Instant};
use union_core::video::{self, MAX_AU_BYTES, VideoCodec};

fn stamp(capture_us: u64) -> Stamp {
    Stamp {
        capture_us,
        duration_us: 33_333,
    }
}

#[test]
fn gpu_rate_rejects_downgrade_and_preserves_native_and_wire_durations() {
    use union_core::session::ViewRate::{Hz30, Hz60};
    let ratio = |n: u32, d: u32| (u64::from(n) << 32) | u64::from(d);
    check_frame_rate(Hz60, ratio(60_000, 1000)).unwrap();
    for pair in [
        (30, 1),
        (60_000, 1001),
        (121, 2),
        (0, 0),
        (0, 1),
        (60, u32::MAX),
    ] {
        assert!(check_frame_rate(Hz60, ratio(pair.0, pair.1)).is_err());
    }
    for (rate, duration) in [(Hz30, 33_333), (Hz60, 16_667)] {
        let mut config = GenerationConfig::new(1, 640, 352).unwrap();
        let mut flow = Flow::default();
        for (sequence, capture_us) in [100, 18_001, 300_008].into_iter().enumerate() {
            let stamp = Stamp {
                capture_us,
                duration_us: rate.duration_us(),
            };
            flow.event(Event::NeedInput).unwrap();
            let serial = flow.submit(stamp).unwrap();
            flow.event(Event::HaveOutput).unwrap();
            flow.check_output((capture_us as i64 * 10, i64::from(duration) * 10))
                .unwrap();
            let payload = if sequence == 0 {
                annex(&[SPS, PPS, IDR])
            } else {
                annex(&[P])
            };
            let au = match config
                .sample(serial, stamp, &payload, Some(sequence == 0))
                .unwrap()
            {
                Produced::Bootstrap { first, .. } => first,
                Produced::Frame(au) => au,
            };
            let meta = au.record().unwrap().meta();
            assert_eq!((meta.capture_us, meta.duration_us), (capture_us, duration));
            flow.complete_output();
        }
    }
}

#[test]
fn stream_credit_and_single_inflight_are_independent() {
    let mut flow = Flow::default();
    assert!(flow.submit(stamp(0)).is_err());
    assert!(flow.event(Event::HaveOutput).is_err());
    flow.event(Event::NeedInput).unwrap();
    flow.event(Event::NeedInput).unwrap();
    assert_eq!(flow.submit(stamp(0)).unwrap(), 0);
    assert!(flow.submit(stamp(33_333)).is_err());
    flow.event(Event::HaveOutput).unwrap();
    assert!(flow.event(Event::HaveOutput).is_err());
    flow.check_output((0, 333_330)).unwrap();
    flow.complete_output();
    assert!(flow.submit(stamp(0)).is_err());
    assert_eq!(flow.submit(stamp(33_333)).unwrap(), 1);
    assert!(flow.submit(stamp(66_666)).is_err());
}

#[test]
fn stream_matches_output_timestamp_and_duration_after_event() {
    let mut flow = Flow::default();
    flow.event(Event::NeedInput).unwrap();
    flow.submit(stamp(33_333)).unwrap();
    assert!(flow.check_output((333_330, 333_330)).is_err());
    flow.event(Event::HaveOutput).unwrap();
    assert!(flow.check_output((0, 333_330)).is_err());
    assert!(flow.check_output((333_330, 333_331)).is_err());
    flow.check_output((333_330, 333_330)).unwrap();
    flow.complete_output();
    assert!(flow.check_output((333_330, 333_330)).is_err());
    assert!(stamp(u64::MAX).native().is_err());
}

#[test]
fn stream_drain_is_last_and_cannot_abandon_output() {
    let mut flow = Flow::default();
    assert!(flow.event(Event::DrainComplete).is_err());
    assert!(flow.request_drain().is_err());
    flow.event(Event::NeedInput).unwrap();
    flow.submit(stamp(1)).unwrap();
    assert!(flow.request_drain().is_err());
    flow.event(Event::HaveOutput).unwrap();
    assert!(flow.request_drain().is_err());
    flow.check_output((10, 333_330)).unwrap();
    flow.complete_output();
    flow.request_drain().unwrap();
    flow.event(Event::NeedInput).unwrap(); // already queued by the transform
    assert!(flow.submit(stamp(2)).is_err());
    assert!(flow.event(Event::HaveOutput).is_err());
    flow.event(Event::DrainComplete).unwrap();
    assert!(flow.event(Event::DrainComplete).is_err());
    assert!(flow.event(Event::NeedInput).is_err());
    assert!(flow.request_drain().is_err());
}

#[test]
fn stream_deadline_fails_even_for_a_ready_event_after_expiry() {
    let now = Instant::now();
    let cap = now + Duration::from_millis(10);
    let deadline = Deadline::new(now, cap, Duration::from_secs(2));
    assert!(deadline.remaining(now).is_ok());
    assert!(deadline.remaining(cap).is_err());
    let phase = Deadline::new(now, now + Duration::from_secs(2), Duration::from_millis(10));
    assert!(phase.remaining(cap).is_err());
}

// Small synthetic progressive Baseline headers, NOT hardware output or complete pictures.
const SPS: &[u8] = &[
    0x67, 0x42, 0, 0x28, 0xda, 2, 0x80, 0xb6, 0x9a, 0x80, 0x80, 0x80, 0x81,
];
const PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
const IDR: &[u8] = &[0x65, 0xb8, 0x4a, 0x80];
const P: &[u8] = &[0x41, 0xe3, 0x95];
// First MB, slice type, PPS, frame number, and (for IDR) idr_pic_id.
const IDR_PREFIX: &str = "1011100001";
const P_PREFIX: &str = "1110001";

fn header_nal(header: u8, fields: &[&str]) -> Vec<u8> {
    let mut bits = fields.concat().into_bytes();
    bits.push(b'1'); // RBSP stop bit, not slice syntax.
    bits.resize(bits.len().next_multiple_of(8), b'0');
    let mut nal = vec![header];
    for chunk in bits.chunks_exact(8) {
        let byte = chunk.iter().fold(0, |acc, &bit| (acc << 1) | (bit - b'0'));
        if byte <= 3 && nal.ends_with(&[0, 0]) {
            nal.push(3);
        }
        nal.push(byte);
    }
    nal
}

fn ue(value: u32) -> String {
    let code = format!("{:b}", value + 1);
    "0".repeat(code.len() - 1) + &code
}

fn se(value: i32) -> String {
    ue(if value > 0 {
        value as u32 * 2 - 1
    } else {
        value.unsigned_abs() * 2
    })
}

fn pps(weighting: u8, qp: i32, qs: i32, chroma_qp: i32, deblock: bool) -> Vec<u8> {
    header_nal(
        0x68,
        &[
            "1100111", // IDs, CAVLC, no bottom delta/FMO, default L0/L1 ref counts
            &format!("{weighting:03b}"),
            &se(qp),
            &se(qs),
            &se(chroma_qp),
            if deblock { "100" } else { "000" }, // deblocking, no constrained intra/redundancy
        ],
    )
}

fn annex(nals: &[&[u8]]) -> Vec<u8> {
    nals.iter()
        .flat_map(|nal| [0, 0, 0, 1].into_iter().chain(nal.iter().copied()))
        .collect()
}

// Synthetic Main syntax only: two columns of one CTU, no decodable image.
const VPS_H: &[u8] = &[
    64, 1, 12, 1, 255, 255, 1, 96, 0, 0, 3, 0, 176, 0, 0, 3, 0, 0, 3, 0, 120, 172, 9,
];
const SPS_H: &[u8] = &[
    66, 1, 1, 1, 96, 0, 0, 3, 0, 176, 0, 0, 3, 0, 0, 3, 0, 120, 160, 16, 32, 65, 101, 174, 228,
    193, 46, 38, 160, 32, 32, 32, 16,
];
const PPS_H: &[u8] = &[68, 1, 192, 113, 132, 184, 72];
const PPS_H_OTHER: &[u8] = &[68, 1, 193, 113, 132, 184, 72];
const PPS_H_5: &[u8] = &[68, 1, 52, 7, 24, 75, 132, 128];
const IDR_H: &[u8] = &[38, 1, 175, 128, 128];
const IDR_H_2: &[u8] = &[38, 1, 41, 240, 128];
const P_H: &[u8] = &[2, 1, 208, 13, 224, 128];
const P_H_2: &[u8] = &[2, 1, 82, 1, 188, 128];

#[test]
fn hevc_bootstrap_selects_referenced_in_band_pps_and_retains_both_slices() {
    let mut encoder = GenerationConfig::new_hevc(1, 128, 64).unwrap();
    // A distinct, unused PPS ID is readable, but its body is not usable.
    let stale = annex(&[VPS_H, SPS_H, &PPS_H_5[..3]]);
    encoder.update_hevc_header(&stale).unwrap();
    let initial = annex(&[VPS_H, SPS_H, PPS_H, IDR_H, IDR_H_2]);
    let Produced::Bootstrap { config, first } =
        encoder.sample(0, stamp(1), &initial, Some(true)).unwrap()
    else {
        panic!("lost HEVC bootstrap")
    };
    let config = config.record().unwrap();
    assert_eq!(config.codec(), VideoCodec::Hevc);
    assert_eq!(config.vps(), Some(VPS_H));
    assert_eq!((config.sps(), config.pps()), (SPS_H, PPS_H));
    let first = first.record().unwrap();
    assert_eq!(first.codec(), VideoCodec::Hevc);
    assert!(first.meta().keyframe);
    assert_eq!(
        first.avcc(),
        [
            0, 0, 0, 5, 38, 1, 175, 128, 128, 0, 0, 0, 5, 38, 1, 41, 240, 128
        ]
    );
    encoder.update_hevc_header(&stale).unwrap();
    let predicted = annex(&[P_H, P_H_2]);
    let Produced::Frame(p) = encoder.sample(1, stamp(2), &predicted, None).unwrap() else {
        panic!("expected HEVC P frame")
    };
    let p = p.record().unwrap();
    assert!(!p.meta().keyframe);
    assert_eq!(p.codec(), VideoCodec::Hevc);
    assert_eq!(p.meta().sequence, 1);
    let Produced::Frame(refresh) = encoder.sample(2, stamp(3), &initial, None).unwrap() else {
        panic!("a periodic IDR must not repeat the bootstrap")
    };
    assert!(refresh.record().unwrap().meta().keyframe);
    assert_eq!(refresh.record().unwrap().avcc(), first.avcc());
    assert!(
        encoder
            .update_hevc_header(&annex(&[VPS_H, SPS_H, PPS_H]))
            .is_err()
    );
    let changed = annex(&[VPS_H, SPS_H, PPS_H_OTHER, IDR_H, IDR_H_2]);
    assert!(encoder.sample(3, stamp(4), &changed, None).is_err());
    let mut next = GenerationConfig::new_hevc(2, 128, 64).unwrap();
    assert!(
        next.sample(0, stamp(5), &annex(&[IDR_H, IDR_H_2]), None)
            .is_err()
    );
    let Produced::Bootstrap { config, .. } = next.sample(0, stamp(5), &initial, None).unwrap()
    else {
        panic!("new HEVC generation needs a fresh bootstrap")
    };
    assert_eq!(config.record().unwrap().meta().generation, 2);
}

#[test]
fn hevc_rejects_wrong_codec_incomplete_conflicting_or_late_sets() {
    let mut encoder = GenerationConfig::new_hevc(1, 128, 64).unwrap();
    let header = annex(&[VPS_H, SPS_H, PPS_H]);
    let avc = annex(&[SPS, PPS]);
    let mut legacy = GenerationConfig::new(1, 128, 64).unwrap();
    assert!(legacy.update_hevc_header(&header).is_err());
    assert!(
        encoder
            .update_header(crate::codec::parse_config(&avc).unwrap())
            .is_err()
    );
    encoder.update_hevc_header(&[]).unwrap();
    for bad in [
        avc,
        annex(&[VPS_H, SPS_H]),
        annex(&[VPS_H, SPS_H, PPS_H, PPS_H]),
        annex(&[VPS_H, SPS_H, PPS_H, IDR_H]),
        annex(&[VPS_H, SPS_H, &[68; video::MAX_PARAMETER_SET_BYTES + 1]]),
    ] {
        assert!(encoder.update_hevc_header(&bad).is_err());
    }
    encoder.update_hevc_header(&header).unwrap();
    let idr = annex(&[IDR_H, IDR_H_2]);
    for bad in [
        annex(&[SPS, PPS, IDR]),
        annex(&[VPS_H, SPS_H, PPS_H_OTHER, IDR_H, IDR_H_2]),
        annex(&[VPS_H, SPS_H, PPS_H_5, IDR_H, IDR_H_2]),
        annex(&[IDR_H, VPS_H, SPS_H, PPS_H, IDR_H_2]),
        annex(&[PPS_H, IDR_H, IDR_H_2]),
        annex(&[IDR_H, IDR_H]),
        annex(&[IDR_H, P_H_2]),
        annex(&[P_H, P_H_2]),
        [idr.as_slice(), &[0, 0, 1]].concat(),
        vec![0, 0, 0, 5, 38, 1, 175, 128, 128],
    ] {
        assert!(encoder.sample(0, stamp(1), &bad, None).is_err());
    }
    assert!(encoder.sample(0, stamp(1), &idr, Some(false)).is_err());
    assert!(matches!(
        encoder.sample(0, stamp(1), &idr, Some(true)),
        Ok(Produced::Bootstrap { .. })
    ));
}

#[test]
fn hevc_rejects_stale_outputs_invalid_native_time_and_wrong_clean_points() {
    let mut encoder = GenerationConfig::new_hevc(1, 128, 64).unwrap();
    let initial = annex(&[VPS_H, SPS_H, PPS_H, IDR_H, IDR_H_2]);
    encoder.sample(0, stamp(7), &initial, None).unwrap();
    assert!(encoder.sample(0, stamp(8), &initial, None).is_err());
    let p = annex(&[P_H, P_H_2]);
    for (sequence, capture) in [(1, 6), (1, 7), (2, 8), (1, i64::MAX as u64)] {
        assert!(encoder.sample(sequence, stamp(capture), &p, None).is_err());
    }
    let mut zero = stamp(8);
    zero.duration_us = 0;
    assert!(encoder.sample(1, zero, &p, None).is_err());
    assert!(encoder.sample(1, stamp(8), &p, Some(true)).is_err());
    assert!(matches!(
        encoder.sample(1, stamp(8), &p, Some(false)),
        Ok(Produced::Frame(_))
    ));
}

#[test]
fn hevc_caps_normalized_bytes_including_length_word_growth() {
    let mut encoder = GenerationConfig::new_hevc(1, 128, 64).unwrap();
    let header = annex(&[VPS_H, SPS_H, PPS_H]);
    encoder.update_hevc_header(&header).unwrap();
    let mut idr = [&[0, 0, 1][..], IDR_H, &[0, 0, 1], IDR_H_2].concat();
    idr.resize(MAX_AU_BYTES - 1, 0xff);
    // Both three-byte prefixes grow; this picture is one byte over the limit.
    assert!(encoder.sample(0, stamp(1), &idr, None).is_err());
    idr.pop();
    let Produced::Bootstrap { first, .. } = encoder.sample(0, stamp(1), &idr, None).unwrap() else {
        panic!("expected an inclusive HEVC size limit")
    };
    assert_eq!(first.description().1, MAX_AU_BYTES);
}

#[test]
fn stream_bootstrap_pairs_config_with_retained_sequence_zero_idr() {
    let mut config = GenerationConfig::new(1, 640, 352).unwrap();
    assert!(
        config
            .sample(0, stamp(1), &annex(&[IDR]), Some(true))
            .is_err()
    );
    assert!(
        config
            .sample(0, stamp(1), &annex(&[SPS, PPS, P]), None)
            .is_err()
    );
    let Produced::Bootstrap {
        config: header,
        first,
    } = config
        .sample(0, stamp(1), &annex(&[SPS, PPS, IDR]), Some(true))
        .unwrap()
    else {
        panic!("lost bootstrap")
    };
    let header = header.record().unwrap();
    assert_eq!((header.sps(), header.pps()), (SPS, PPS));
    let first = first.record().unwrap();
    assert_eq!(first.meta().sequence, 0);
    assert!(first.meta().keyframe);
    assert_eq!(first.avcc(), [0, 0, 0, 4, 0x65, 0xb8, 0x4a, 0x80]);
    let Produced::Frame(second) = config
        .sample(1, stamp(33_334), &annex(&[P]), Some(false))
        .unwrap()
    else {
        panic!("lost second frame")
    };
    assert_eq!(second.record().unwrap().meta().sequence, 1);
    assert!(
        config
            .sample(1, stamp(2), &annex(&[P]), Some(true))
            .is_err()
    );
    let mut changed = SPS.to_vec();
    changed[3] ^= 1;
    assert!(
        config
            .sample(2, stamp(66_667), &annex(&[&changed, PPS, IDR]), None)
            .is_err()
    );
    assert!(
        config
            .sample(2, stamp(66_667), &annex(&[IDR, P]), None)
            .is_err()
    );
    assert!(config.sample(2, stamp(66_667), first.avcc(), None).is_err());

    let mut next = GenerationConfig::new(2, 640, 352).unwrap();
    next.update_header(crate::codec::parse_config(&annex(&[SPS, PPS])).unwrap())
        .unwrap();
    assert!(next.sample(0, stamp(100_000), &annex(&[P]), None).is_err());
    assert!(matches!(
        next.sample(0, stamp(100_000), &annex(&[IDR]), None)
            .unwrap(),
        Produced::Bootstrap { .. }
    ));
}

#[test]
fn stream_reports_exact_rejected_advertised_sample_size() {
    for (codec, name) in [(VideoCodec::H264, "H.264"), (VideoCodec::Hevc, "HEVC")] {
        let limit = max_source_bytes(codec);
        assert!(validate_source_size(codec, 1).is_ok());
        assert!(validate_source_size(codec, limit).is_ok());
        for (bytes, reason) in [(0, "zero"), (limit + 1, "above_cap")] {
            assert_eq!(
                validate_source_size(codec, bytes).unwrap_err().to_string(),
                format!(
                    "empty or oversized native {name} sample: advertised_bytes={bytes}, reason={reason}, cap_bytes={limit}"
                ),
            );
        }
    }
}

#[test]
fn stream_checks_raw_bound_and_inclusive_avcc_size_after_stripping_config() {
    let limit = MAX_AU_BYTES + 2 * (video::MAX_PARAMETER_SET_BYTES + 4);
    assert!(validate_source_size(VideoCodec::H264, limit).is_ok());
    assert!(validate_source_size(VideoCodec::H264, limit + 1).is_err());
    assert!(validate_source_size(VideoCodec::H264, 0).is_err());
    let mut config = GenerationConfig::new(1, 640, 352).unwrap();
    let mut idr = IDR.to_vec();
    idr.resize(MAX_AU_BYTES - 4, 0xff);
    let Produced::Bootstrap { first, .. } = config
        .sample(0, stamp(1), &annex(&[SPS, PPS, &idr]), None)
        .unwrap()
    else {
        panic!("lost bootstrap")
    };
    assert_eq!(first.record().unwrap().avcc().len(), MAX_AU_BYTES);
    idr.push(0xff);
    assert!(config.sample(1, stamp(2), &annex(&[&idr]), None).is_err());
}

#[test]
fn stream_rejects_late_parameter_sets_and_conflicting_picture_metadata() {
    let mut config = GenerationConfig::new(1, 640, 352).unwrap();
    assert!(
        config
            .sample(0, stamp(1), &annex(&[IDR, SPS, PPS]), None)
            .is_err()
    );
    let mut full = SPS.to_vec();
    full[8] = 0x9b;
    assert!(
        config
            .sample(0, stamp(1), &annex(&[&full, PPS, IDR]), None)
            .is_err()
    );
    assert!(
        GenerationConfig::new(1, 642, 352)
            .unwrap()
            .sample(0, stamp(1), &annex(&[SPS, PPS, IDR]), None)
            .is_err()
    );
    config
        .sample(0, stamp(1), &annex(&[SPS, PPS, IDR]), None)
        .unwrap();
    let late_start = header_nal(0x41, &["010110001", "11", "00", "1", "010"]);
    let other_picture = header_nal(0x41, &["010110010", "11", "00", "1", "010"]);
    assert!(
        config
            .sample(1, stamp(2), &annex(&[&late_start]), None)
            .is_err()
    );
    assert!(
        config
            .sample(1, stamp(2), &annex(&[P, &other_picture]), None)
            .is_err()
    );
    assert!(
        config
            .sample(1, stamp(2), &annex(&[P, &late_start]), None)
            .is_ok()
    );
}

fn assert_rejected_config(sps: &[u8], pps: &[u8]) {
    let mut config = GenerationConfig::new(1, 640, 352).unwrap();
    let in_band = config.sample(0, stamp(1), &annex(&[sps, pps, IDR]), None);
    let mt_header = config.update_header(crate::codec::parse_config(&annex(&[sps, pps])).unwrap());
    assert!(
        in_band.is_err() && mt_header.is_err(),
        "SPS {sps:02x?}, PPS {pps:02x?}"
    );
    assert!(config.sample(0, stamp(1), &annex(&[IDR]), None).is_err());
    assert!(matches!(
        config.sample(0, stamp(1), &annex(&[SPS, PPS, IDR]), None),
        Ok(Produced::Bootstrap { .. })
    ));
}

#[test]
fn stream_conformance_checks_bootstrap_level() {
    let mut sps = SPS.to_vec();
    for level in [0, 14, 63] {
        sps[3] = level;
        assert_rejected_config(&sps, PPS);
    }
}

#[test]
fn stream_conformance_checks_coded_geometry_before_crop() {
    // 241 coded MB columns cropped by 16 pixels to the advertised 3840.
    let sps = header_nal(
        0x67,
        &[
            "010000100000000000101000",
            "110110100",
            &ue(240),
            &ue(21),
            "111",
            "1",
            &ue(8),
            "11",
            "0",
        ],
    );
    let mut config = GenerationConfig::new(1, 3840, 352).unwrap();
    assert!(
        config
            .sample(0, stamp(1), &annex(&[&sps, PPS, IDR]), None)
            .is_err()
    );
}

#[test]
fn stream_conformance_checks_poc_and_cropped_dimensions() {
    let sps = header_nal(
        0x67,
        &[
            "010000101100000000101000", // Constrained Baseline level 4.0
            "11110100", // SPS 0, 4-bit frame number, POC 0 with 4-bit LSB, one ref, no gaps
            &ue(39),
            &ue(22),
            "111",
            "111",
            &ue(4),
            "0", // crop 368 to 360, no VUI
        ],
    );
    let pps = header_nal(0x68, &["1101111000111100"]); // PPS with bottom delta present
    let idr = header_nal(0x65, &[IDR_PREFIX, "0000", &se(0), "00", "1", "010"]);
    let p = header_nal(0x41, &[P_PREFIX, "0010", &se(-1), "00", "0", "1", "010"]);
    let later = header_nal(0x41, &["010110001", "0010", &se(-1), "00", "0", "1", "010"]);
    let other = header_nal(0x41, &["010110001", "0010", &se(1), "00", "0", "1", "010"]);
    let mut config = GenerationConfig::new(1, 640, 360).unwrap();
    assert!(matches!(
        config.sample(0, stamp(1), &annex(&[&sps, &pps, &idr]), None),
        Ok(Produced::Bootstrap { .. })
    ));
    assert!(
        config
            .sample(1, stamp(2), &annex(&[&p, &other]), None)
            .is_err()
    );
    assert!(
        config
            .sample(1, stamp(2), &annex(&[&p, &later]), None)
            .is_ok()
    );
}

#[test]
fn stream_conformance_rejects_weighted_pps() {
    for weighting in [0b100, 0b001, 0b010] {
        assert_rejected_config(SPS, &pps(weighting, 0, 0, 0, true));
    }
}

#[test]
fn stream_conformance_checks_signed_pps_offsets() {
    for (qp, qs, chroma_qp) in [
        (26, 0, 0),
        (0, 26, 0),
        (-27, 0, 0),
        (0, -27, 0),
        (0, 0, 13),
        (0, 0, -13),
    ] {
        assert_rejected_config(SPS, &pps(0, qp, qs, chroma_qp, true));
    }
    for (qp, qs, chroma_qp) in [(-26, 25, -12), (25, -26, 12)] {
        let pps = pps(0, qp, qs, chroma_qp, true);
        let mut config = GenerationConfig::new(1, 640, 352).unwrap();
        assert!(matches!(
            config.sample(0, stamp(1), &annex(&[SPS, &pps, IDR]), None),
            Ok(Produced::Bootstrap { .. })
        ));
    }
}

#[test]
fn stream_conformance_reuses_published_pps_for_idr_and_p() {
    let known = pps(0, -26, 0, 0, false);
    let changed = pps(0, 0, 0, 0, false);
    let idr = header_nal(0x65, &[IDR_PREFIX, "00", "1"]); // No deblocking fields.
    let wrong_qp_idr = header_nal(0x65, &[IDR_PREFIX, "00", &se(-1)]);
    let wrong_qp_p = header_nal(0x41, &[P_PREFIX, "00", "0", &se(-1)]);
    let p = header_nal(0x41, &[P_PREFIX, "00", "0", "1"]);
    let mut config = GenerationConfig::new(1, 640, 352).unwrap();
    config
        .update_header(crate::codec::parse_config(&annex(&[SPS, &known])).unwrap())
        .unwrap();
    let missing_qp = header_nal(0x65, &[IDR_PREFIX, "00"]);
    assert!(
        config
            .sample(0, stamp(1), &annex(&[&missing_qp]), None)
            .is_err()
    );
    assert!(
        config
            .sample(0, stamp(1), &annex(&[&wrong_qp_idr]), None)
            .is_err()
    );
    let Produced::Bootstrap {
        config: header,
        first,
    } = config.sample(0, stamp(1), &annex(&[&idr]), None).unwrap()
    else {
        panic!("lost bootstrap")
    };
    let header = header.record().unwrap();
    assert_eq!((header.sps(), header.pps()), (SPS, known.as_slice()));
    let first = first.record().unwrap();
    assert!(first.meta().keyframe);
    assert_eq!(
        (first.meta().sequence, &first.avcc()[4..]),
        (0, idr.as_slice())
    );
    assert!(
        config
            .sample(1, stamp(2), &annex(&[&changed, &p]), None)
            .is_err()
    );
    assert!(
        config
            .sample(1, stamp(2), &annex(&[&wrong_qp_p]), None)
            .is_err()
    );
    assert!(matches!(
        config.sample(1, stamp(2), &annex(&[&p]), None),
        Ok(Produced::Frame(_))
    ));
}

#[test]
fn stream_conformance_requires_idr_marking_qp_and_deblocking_fields() {
    let mut config = GenerationConfig::new(1, 640, 352).unwrap();
    let mut accepted = Vec::new();
    for (missing, tail) in [
        ("no_output_of_prior_pics_flag", ""),
        ("long_term_reference_flag", "0"),
        ("slice_qp_delta", "00"),
        ("disable_deblocking_filter_idc", "001"),
        ("slice_alpha_c0_offset_div2", "0011"), // filter idc = 0
        ("slice_beta_offset_div2", "00111"),
    ] {
        let idr = header_nal(0x65, &[IDR_PREFIX, tail]);
        if config
            .sample(0, stamp(1), &annex(&[SPS, PPS, &idr]), None)
            .is_ok()
        {
            accepted.push(missing);
            config = GenerationConfig::new(1, 640, 352).unwrap();
        }
    }
    assert!(accepted.is_empty(), "accepted IDR without {accepted:?}");
    let idr = header_nal(0x65, &[IDR_PREFIX, "11", "1", "011", &se(-6), &se(6)]);
    assert!(matches!(
        config.sample(0, stamp(1), &annex(&[SPS, PPS, &idr]), None),
        Ok(Produced::Bootstrap { .. })
    ));
}

#[test]
fn stream_conformance_requires_p_reference_fields() {
    let mut config = GenerationConfig::new(1, 640, 352).unwrap();
    config
        .sample(0, stamp(1), &annex(&[SPS, PPS, IDR]), None)
        .unwrap();
    let mut accepted = Vec::new();
    for (missing, tail) in [
        ("num_ref_idx_active_override_flag", ""),
        ("num_ref_idx_l0_active_minus1", "1"),
        ("ref_pic_list_modification_flag_l0", "11"),
        ("adaptive_ref_pic_marking_mode_flag", "110"),
        ("slice_qp_delta", "1100"),
    ] {
        let p = header_nal(0x41, &[P_PREFIX, tail]);
        if config.sample(1, stamp(2), &annex(&[&p]), None).is_ok() {
            accepted.push(missing);
        }
    }
    assert!(accepted.is_empty(), "accepted P without {accepted:?}");

    let nonref_p = header_nal(0x01, &[P_PREFIX, "00", "1", "010"]);
    let non_idr_i = header_nal(0x41, &["101110001", "0", "1", "010"]);
    for nal in [&nonref_p, &non_idr_i] {
        let Produced::Frame(frame) = config.sample(1, stamp(2), &annex(&[nal]), None).unwrap()
        else {
            panic!("lost non-IDR picture")
        };
        assert_eq!(&frame.record().unwrap().avcc()[4..], nal);
    }
}

#[test]
fn stream_conformance_rejects_unsupported_reference_controls() {
    let mut config = GenerationConfig::new(1, 640, 352).unwrap();
    config
        .sample(0, stamp(1), &annex(&[SPS, PPS, IDR]), None)
        .unwrap();
    // Both alternatives have a complete header. Neither list reordering nor
    // adaptive reference marking is admitted by this producer subset.
    let reorder = header_nal(0x41, &[P_PREFIX, "0", "1", "11", "00100", "0", "1", "010"]);
    let adaptive = header_nal(0x41, &[P_PREFIX, "00", "1", "0101", "1", "1", "010"]);
    let too_many = header_nal(0x41, &[P_PREFIX, "1", &ue(32), "00", "1", "010"]);
    for nal in [&reorder, &adaptive, &too_many] {
        assert!(config.sample(1, stamp(2), &annex(&[nal]), None).is_err());
    }
    assert!(config.sample(1, stamp(2), &annex(&[P]), None).is_ok());
}

#[test]
fn stream_conformance_preserves_prefix_sei_only() {
    let sei = &[0x06, 3, 1, 0xff, 0x80]; // filler payload, opaque to this parser
    let mut config = GenerationConfig::new(1, 640, 352).unwrap();
    assert!(
        config
            .sample(0, stamp(1), &annex(&[SPS, PPS, IDR, sei]), None)
            .is_err()
    );
    let Produced::Bootstrap { first, .. } = config
        .sample(0, stamp(1), &annex(&[SPS, PPS, sei, IDR]), None)
        .unwrap()
    else {
        panic!("lost bootstrap")
    };
    assert_eq!(&first.record().unwrap().avcc()[4..9], sei);
}
