use union_core::clipboard_image::{MAX_BYTES, MAX_SIDE, Pixels, decode, encode, pixel_count};

#[test]
fn rgba_round_trip_rejects_truncation_crc_and_trailing_bytes() {
    let original = Pixels {
        width: 2,
        height: 1,
        rgba: vec![255, 1, 2, 255, 4, 5, 6, 48],
    };
    let mut png = encode(&original).unwrap();
    let decoded = decode(&png).unwrap();
    assert_eq!(
        (decoded.width, decoded.height, decoded.rgba),
        (2, 1, original.rgba)
    );
    for length in 0..png.len() {
        assert!(decode(&png[..length]).is_none(), "truncated at {length}");
    }
    png.push(0);
    assert!(decode(&png).is_none());
    png.pop();
    png[44] ^= 1;
    assert!(decode(&png).is_none());
}

#[test]
fn image_dimensions_and_compressed_budget_have_independent_limits() {
    assert_eq!(pixel_count(2496, 1664), Some(2496 * 1664));
    for (width, height) in [
        (0, 1),
        (1, MAX_SIDE + 1),
        (MAX_SIDE, MAX_SIDE),
        (u32::MAX, u32::MAX),
    ] {
        assert!(pixel_count(width, height).is_none());
    }
    assert!(decode(&vec![0; MAX_BYTES + 1]).is_none());
    // A full-sized pixel plane of deterministic noise exceeds the encoded cap.
    let mut state = 0x5d3a_66c9u32;
    let rgba = (0..512 * 512 * 4)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect();
    assert!(
        encode(&Pixels {
            width: 512,
            height: 512,
            rgba
        })
        .is_none()
    );
}

#[test]
fn largest_allowed_raster_survives_chunked_inflate() {
    let pixels = Pixels {
        width: MAX_SIDE,
        height: 1024,
        rgba: vec![30; MAX_SIDE as usize * 1024 * 4],
    };
    let png = encode(&pixels).unwrap();
    assert!(png.len() <= MAX_BYTES);
    let decoded = decode(&png).unwrap();
    assert_eq!(
        (decoded.width, decoded.height, decoded.rgba),
        (pixels.width, pixels.height, pixels.rgba)
    );
}

#[test]
fn wire_requires_exact_zlib_end_and_raster_size() {
    use std::io::Write;
    fn zlib(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }
    fn file(idats: &[&[u8]]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
        encoder.set_color(png::ColorType::Rgba);
        let mut writer = encoder.write_header().unwrap();
        for data in idats {
            writer.write_chunk(png::chunk::IDAT, data).unwrap();
        }
        writer.finish().unwrap();
        bytes
    }
    let stream = zlib(&[0, 1, 2, 3, 255]);
    for split in 1..stream.len() {
        assert_eq!(
            decode(&file(&[&stream[..split], &stream[split..]]))
                .unwrap()
                .rgba,
            [1, 2, 3, 255]
        );
    }
    assert!(decode(&file(&[&stream[..stream.len() - 4]])).is_none());
    assert!(decode(&file(&[&stream, b"extra bytes after checksum"])).is_none());
    assert!(decode(&file(&[&zlib(&vec![0; 128 * 1024])])).is_none());
    assert!(decode(&file(&[&zlib(&[0, 1, 2, 3])])).is_none());
    let mut invalid_checksum = stream;
    *invalid_checksum.last_mut().unwrap() ^= 0x10;
    assert!(decode(&file(&[&invalid_checksum])).is_none());
}

#[test]
fn wire_excludes_ancillary_chunks_even_if_a_local_decoder_accepts_them() {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
    encoder.set_color(png::ColorType::Rgba);
    encoder
        .add_text_chunk("Description".into(), "synthetic".into())
        .unwrap();
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(&[1, 2, 3, 4]).unwrap();
    writer.finish().unwrap();
    assert!(union_core::clipboard_image::decode_local_png(&bytes).is_some());
    assert!(decode(&bytes).is_none());
}
