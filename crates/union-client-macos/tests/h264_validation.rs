use union_client_macos::h264::{
    MAX_NAL, MAX_PARAMETER_SET, Parameters, StreamParameters, avcc, split_annex_b,
};
use union_core::video::{AccessUnit, AuMeta, CodecConfig, ColorMatrix, ColorRange, ConfigMeta};

// Parser-only RBSP builders, NOT compressed decoder fixtures.
fn ue(bits: &mut Vec<bool>, value: u32) {
    let n = u64::from(value) + 1;
    let width = 64 - n.leading_zeros();
    bits.extend(std::iter::repeat_n(false, (width - 1) as usize));
    for i in (0..width).rev() {
        bits.push((n >> i) & 1 != 0);
    }
}
fn pack(header: &[u8], mut bits: Vec<bool>) -> Vec<u8> {
    bits.push(true);
    while !bits.len().is_multiple_of(8) {
        bits.push(false);
    }
    let mut out = header.to_vec();
    for chunk in bits.chunks(8) {
        out.push(chunk.iter().fold(0, |acc, &b| (acc << 1) | u8::from(b)));
    }
    out
}
fn sps(width_mbs: u32, height_mbs: u32) -> Vec<u8> {
    sps_color(width_mbs, height_mbs, None)
}
fn sps_color(width_mbs: u32, height_mbs: u32, color: Option<(bool, [u8; 3])>) -> Vec<u8> {
    let mut bits = vec![];
    ue(&mut bits, 0); // SPS id
    ue(&mut bits, 0); // log2_max_frame_num_minus4
    ue(&mut bits, 0);
    ue(&mut bits, 0); // POC type and width
    ue(&mut bits, 1);
    bits.push(false); // refs and gaps
    ue(&mut bits, width_mbs - 1);
    ue(&mut bits, height_mbs - 1);
    bits.extend([true, true, false, color.is_some()]); // progressive, direct, crop, VUI
    if let Some((full, codes)) = color {
        bits.extend([false, false, true, true, false, true, full, true]);
        for value in codes {
            bits.extend((0..8).rev().map(|bit| (value >> bit) & 1 != 0));
        }
        bits.extend([false; 6]); // no chroma location, timing, HRD, pic_struct or restriction
    }
    pack(&[0x67, 66, 0, 31], bits)
}
fn pps() -> Vec<u8> {
    pps_with_intra(false)
}
fn pps_with_intra(intra: bool) -> Vec<u8> {
    let mut bits = vec![];
    ue(&mut bits, 0);
    ue(&mut bits, 0);
    bits.extend([false, false]); // entropy / pic order
    ue(&mut bits, 0); // no slice groups
    ue(&mut bits, 0);
    ue(&mut bits, 0);
    bits.extend([false, false, false]); // weighted flags
    ue(&mut bits, 0);
    ue(&mut bits, 0);
    ue(&mut bits, 0); // signed zeros
    bits.extend([true, intra, false]);
    pack(&[0x68], bits)
}
#[test]
fn annex_b_accepts_mixed_prefixes_and_trailing_zeros() {
    assert_eq!(
        split_annex_b(&[0, 0, 0, 1, 0x65, 0x80, 0, 0, 1, 0x41, 0x80, 0, 0]).unwrap(),
        vec![&[0x65, 0x80][..], &[0x41, 0x80][..]]
    );
}
#[test]
fn annex_b_rejects_empty_truncated_and_junk() {
    for bytes in [
        &[][..],
        &[0, 0, 1][..],
        &[9, 0, 0, 1, 0x65, 1][..],
        &[0, 0, 1, 0x65, 1, 0, 0, 1][..],
        &[0, 0, 1, 0x80, 1][..],
    ] {
        assert!(split_annex_b(bytes).is_err(), "{bytes:?}");
    }
}
#[test]
fn avcc_uses_checked_big_endian_lengths() {
    assert_eq!(
        avcc(&[&[0x65, 1, 2], &[0x41, 3]]).unwrap(),
        [0, 0, 0, 3, 0x65, 1, 2, 0, 0, 0, 2, 0x41, 3]
    );
    assert!(avcc(&[]).is_err());
    assert!(avcc(&[&[]]).is_err());
    assert!(avcc(&[&vec![0x65; MAX_NAL + 1]]).is_err());
}
#[test]
fn parameter_sets_are_bounded_and_truncation_is_rejected() {
    let s = sps(40, 23);
    let p = pps();
    assert!(Parameters::default().update(&s, &p).is_ok());
    for end in 0..s.len() - 1 {
        assert!(
            Parameters::default().update(&s[..end], &p).is_err(),
            "SPS {end}"
        );
    }
    assert!(Parameters::default().update(&s, &[0x68]).is_err());
    assert!(
        Parameters::default()
            .update(&vec![0x67; MAX_PARAMETER_SET + 1], &p)
            .is_err()
    );
    assert!(Parameters::default().update(&sps(500, 500), &p).is_err());
    assert!(Parameters::default().update(&p, &s).is_err());
}
#[test]
fn generation_changes_only_when_parameter_bytes_change() {
    let mut params = Parameters::default();
    let p = pps();
    assert_eq!(params.update(&sps(40, 23), &p).unwrap(), 1);
    assert_eq!(params.update(&sps(40, 23), &p).unwrap(), 1);
    assert_eq!(params.update(&sps(80, 45), &p).unwrap(), 2);
    let changed_pps = pps_with_intra(true);
    assert_eq!(params.update(&sps(80, 45), &changed_pps).unwrap(), 3);
    assert!(params.update(&[], &p).is_err());
    assert_eq!(params.update(&sps(80, 45), &changed_pps).unwrap(), 3);
}
#[test]
fn complete_parameter_rbsp_and_trailing_bits_are_required() {
    let (s, p) = (sps(40, 23), pps());
    for end in 0..s.len() {
        assert!(Parameters::default().update(&s[..end], &p).is_err());
    }
    for end in 0..p.len() {
        assert!(Parameters::default().update(&s, &p[..end]).is_err());
    }
    let mut invalid_s = s.clone();
    invalid_s.push(0x80);
    assert!(Parameters::default().update(&invalid_s, &p).is_err());
    let mut invalid_p = p.clone();
    invalid_p.push(0x80);
    assert!(Parameters::default().update(&s, &invalid_p).is_err());
}
fn slice(idr: bool, first_mb: u32, kind: u32, pps_id: u32) -> Vec<u8> {
    let mut bits = vec![];
    ue(&mut bits, first_mb);
    ue(&mut bits, kind);
    ue(&mut bits, pps_id);
    pack(&[if idr { 0x65 } else { 0x41 }], bits)
}
fn stream(nals: &[Vec<u8>]) -> Vec<u8> {
    let mut out = vec![];
    for nal in nals {
        out.extend([0, 0, 0, 1]);
        out.extend(nal);
    }
    out
}
#[test]
fn access_units_track_format_epochs_and_combine_multiple_slices() {
    use union_client_macos::h264::access_units;
    let bytes = stream(&[
        sps(40, 23),
        pps(),
        slice(true, 0, 2, 0),
        slice(true, 20, 2, 0),
        slice(false, 0, 0, 0),
        sps(80, 45),
        pps(),
        slice(true, 0, 2, 0),
    ]);
    let units = access_units(&bytes).unwrap();
    assert_eq!(units.len(), 3);
    assert_eq!(units[0].parameters.generation, 1);
    assert_eq!(units[1].parameters.generation, 1);
    assert_eq!(units[2].parameters.generation, 2);
    assert_eq!(
        units[0].avcc,
        avcc(&[&slice(true, 0, 2, 0), &slice(true, 20, 2, 0)]).unwrap()
    );
}
#[test]
fn access_units_reject_missing_idr_b_frames_wrong_pps_and_partial_picture() {
    use union_client_macos::h264::access_units;
    for picture in [
        slice(false, 0, 0, 0),
        slice(true, 0, 1, 0),
        slice(true, 0, 2, 1),
        slice(true, 1, 2, 0),
    ] {
        assert!(access_units(&stream(&[sps(40, 23), pps(), picture])).is_err());
    }
    assert!(
        access_units(&stream(&[
            sps(40, 23),
            pps(),
            slice(true, 0, 2, 0),
            sps(80, 45),
            pps(),
            slice(false, 0, 0, 0)
        ]))
        .is_err()
    );
}

fn stream_config() -> ConfigMeta {
    ConfigMeta {
        generation: 1,
        config_id: 1,
        width: 640,
        height: 368,
        range: ColorRange::Limited,
        matrix: ColorMatrix::Bt709,
    }
}

#[test]
fn typed_avc_entry_points_reject_hevc_before_parsing_avc_syntax() {
    let hevc = CodecConfig::hevc(
        stream_config(),
        &[0x40, 1, 0x80],
        &[0x42, 1, 0x80],
        &[0x44, 1, 0x80],
    )
    .unwrap();
    assert_eq!(
        StreamParameters::validate(hevc).err().as_deref(),
        Some("expected H.264 configuration")
    );
    let avc = StreamParameters::validate(
        CodecConfig::new(stream_config(), &sps(40, 23), &pps()).unwrap(),
    )
    .unwrap();
    let trail = AccessUnit::hevc(
        AuMeta {
            generation: 1,
            config_id: 1,
            sequence: 1,
            capture_us: 33333,
            duration_us: 33333,
            keyframe: false,
        },
        &[0, 0, 0, 3, 0x02, 1, 0xd0],
    )
    .unwrap();
    assert_eq!(
        avc.check_picture(trail).unwrap_err(),
        "expected H.264 access unit"
    );
}

#[test]
fn typed_config_requires_supported_profile_color_and_exact_dimensions() {
    let s = sps(40, 23);
    let p = pps();
    let meta = stream_config();
    let validate =
        |m, s: &[u8], p: &[u8]| StreamParameters::validate(CodecConfig::new(m, s, p).unwrap());
    assert!(validate(meta, &s, &p).is_ok());
    assert!(
        validate(
            ConfigMeta {
                height: 360,
                ..meta
            },
            &s,
            &p
        )
        .is_err()
    );
    assert!(
        validate(
            ConfigMeta {
                range: ColorRange::Full,
                ..meta
            },
            &s,
            &p
        )
        .is_err()
    );
    assert!(
        validate(
            ConfigMeta {
                matrix: ColorMatrix::Bt601,
                ..meta
            },
            &s,
            &p
        )
        .is_err()
    );
    let mut main = s.clone();
    main[1] = 77;
    assert!(validate(meta, &main, &p).is_err());
    assert!(validate(meta, &s, &p[..p.len() - 1]).is_err());
}

#[test]
fn typed_config_rejects_conflicting_sps_color_even_with_supported_wire_metadata() {
    let check = |full, codes| {
        let s = sps_color(40, 23, Some((full, codes)));
        StreamParameters::validate(CodecConfig::new(stream_config(), &s, &pps()).unwrap())
    };
    assert!(check(false, [1, 1, 1]).is_ok());
    assert!(check(false, [2, 2, 2]).is_ok());
    assert!(check(true, [1, 1, 1]).is_err());
    assert!(check(false, [1, 1, 6]).is_err());
    assert!(check(false, [9, 16, 1]).is_err());
}

fn typed_slice(first: u32, kind: u32, pps: u32, frame: u8, poc: u8) -> Vec<u8> {
    let mut bits = vec![];
    ue(&mut bits, first);
    ue(&mut bits, kind);
    ue(&mut bits, pps);
    for value in [frame, poc] {
        bits.extend((0..4).rev().map(|bit| (value >> bit) & 1 != 0));
    }
    pack(&[0x41], bits)
}

fn check_typed_picture(nals: &[&[u8]]) -> Result<bool, String> {
    let p = StreamParameters::validate(
        CodecConfig::new(stream_config(), &sps(40, 23), &pps()).unwrap(),
    )
    .unwrap();
    let payload = avcc(nals).unwrap();
    p.check_picture(
        AccessUnit::new(
            AuMeta {
                generation: 1,
                config_id: 1,
                sequence: 1,
                capture_us: 33333,
                duration_us: 33333,
                keyframe: false,
            },
            &payload,
        )
        .unwrap(),
    )
}

#[test]
fn typed_avcc_checks_no_b_pictures_and_one_coherent_picture() {
    let first = typed_slice(0, 0, 0, 1, 2);
    assert!(check_typed_picture(&[&first, &typed_slice(20, 0, 0, 1, 2)]).is_ok());
    for picture in [
        vec![typed_slice(0, 1, 0, 1, 2)],                      // B picture
        vec![typed_slice(0, 0, 1, 1, 2)],                      // wrong PPS
        vec![typed_slice(20, 0, 0, 1, 2)],                     // missing first slice
        vec![first.clone(), first.clone()],                    // repeated start
        vec![first.clone(), typed_slice(20, 0, 0, 2, 2)],      // frame number
        vec![first.clone(), typed_slice(20, 0, 0, 1, 4)],      // picture order count
        vec![first.clone(), typed_slice(40 * 23, 0, 0, 1, 2)], // outside picture
    ] {
        let nals: Vec<_> = picture.iter().map(Vec::as_slice).collect();
        assert!(check_typed_picture(&nals).is_err(), "{picture:?}");
    }
}

#[test]
fn typed_avcc_sei_must_precede_the_first_slice() {
    let sei = &[0x06, 0x03, 0x01, 0xff, 0x80]; // filler payload, parser only
    let first = &typed_slice(0, 0, 0, 1, 2);
    let second = &typed_slice(20, 0, 0, 1, 2);
    assert_eq!(check_typed_picture(&[sei, first, second]), Ok(true));
    assert!(check_typed_picture(&[first, second, sei]).is_err());
    assert!(check_typed_picture(&[first, sei, second]).is_err());
}
