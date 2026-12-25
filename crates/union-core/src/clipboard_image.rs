//! Bounded, metadata-free PNG for the optional image clipboard.
use flate2::{Decompress, FlushDecompress, Status};
use std::io::{self, Cursor, Write};

pub const MAX_BYTES: usize = 512 * 1024;
pub const MAX_SIDE: u32 = 4096;
pub const MAX_PIXELS: u32 = 4 * 1024 * 1024;
const DECODE_BUDGET: usize = 24 * 1024 * 1024;
const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

// No Debug implementation on clipboard data.
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub fn pixel_count(width: u32, height: u32) -> Option<usize> {
    if !(1..=MAX_SIDE).contains(&width) || !(1..=MAX_SIDE).contains(&height) {
        return None;
    }
    let count = width * height;
    (count <= MAX_PIXELS).then_some(count as usize)
}

/// Decode only our wire profile. Disallow ancillary metadata, alternate
/// frames, interlacing, concatenated files and bytes beyond IEND.
pub fn decode(png: &[u8]) -> Option<Pixels> {
    let body = png.strip_prefix(SIGNATURE)?;
    if png.len() > MAX_BYTES {
        return None;
    }
    let mut iter = chunks(body);
    let (b"IHDR", header) = iter.next()?? else {
        return None;
    };
    let [w0, w1, w2, w3, h0, h1, h2, h3, 8, 6, 0, 0, 0] = *header else {
        return None;
    };
    let height = u32::from_be_bytes([h0, h1, h2, h3]);
    let count = pixel_count(u32::from_be_bytes([w0, w1, w2, w3]), height)?;
    // The PNG decoder follows libpng and accepts excess deflate data. Require
    // the exact RGBA raster plus one filter byte per row before publishing
    // the encoded input to native apps with different PNG decoders.
    let expected = (count * 4 + height as usize) as u64;
    let mut zlib = Decompress::new(true);
    let mut scratch = [0; 8192];
    let mut ended = false;
    loop {
        match iter.next()?? {
            (b"IDAT", []) => (),
            (b"IDAT", chunk) if !ended => {
                ended = inflate(&mut zlib, chunk, &mut scratch, expected, false)?
            }
            (b"IEND", []) if iter.next().is_none() => {
                if !ended && !inflate(&mut zlib, &[], &mut scratch, expected, true)? {
                    return None;
                }
                break;
            }
            _ => return None,
        }
    }
    decode_rgba(png)
}

fn inflate(
    zlib: &mut Decompress,
    mut bytes: &[u8],
    scratch: &mut [u8],
    expected: u64,
    finishing: bool,
) -> Option<bool> {
    while finishing || !bytes.is_empty() {
        let (read, written) = (zlib.total_in(), zlib.total_out());
        // Allow one extra byte only to detect expansion beyond the raster.
        let limit = scratch.len().min((expected - written + 1) as usize);
        let status = zlib
            .decompress(bytes, &mut scratch[..limit], FlushDecompress::None)
            .ok()?;
        let consumed = (zlib.total_in() - read) as usize;
        bytes = bytes.get(consumed..)?;
        let total = zlib.total_out();
        if total > expected {
            return None;
        }
        if status == Status::StreamEnd {
            return (bytes.is_empty() && total == expected).then_some(true);
        }
        if consumed == 0 && total == written {
            return None;
        }
    }
    Some(false)
}

/// Local platform PNG only; never forward its optional metadata. Wire input
/// must go through `decode` instead. Accept ordinary RGB, palette and grayscale.
pub fn decode_local_png(bytes: &[u8]) -> Option<Pixels> {
    if bytes.len() > MAX_BYTES || !bytes.starts_with(SIGNATURE) {
        return None;
    }
    decode_rgba(bytes)
}

fn decode_rgba(bytes: &[u8]) -> Option<Pixels> {
    let mut decoder = png::Decoder::new_with_limits(
        Cursor::new(bytes),
        png::Limits {
            bytes: DECODE_BUDGET,
        },
    );
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_transformations(
        png::Transformations::normalize_to_color8() | png::Transformations::ALPHA,
    );
    // read_header_info validates IHDR without consuming or allocating for IDAT.
    let info = decoder.read_header_info().ok()?;
    let (width, height) = (info.width, info.height);
    let count = pixel_count(width, height)?;
    let mut reader = decoder.read_info().ok()?;
    if reader.info().animation_control.is_some() {
        return None;
    }
    let mut rgba = vec![0; count * 4];
    let frame = reader.next_frame(&mut rgba).ok()?;
    reader.finish().ok()?;
    match frame.color_type {
        png::ColorType::Rgba if frame.buffer_size() == count * 4 => (),
        png::ColorType::GrayscaleAlpha if frame.buffer_size() == count * 2 => {
            for i in (0..count).rev() {
                let (gray, alpha) = (rgba[2 * i], rgba[2 * i + 1]);
                rgba[4 * i..4 * i + 4].copy_from_slice(&[gray, gray, gray, alpha]);
            }
        }
        _ => return None,
    }
    Some(Pixels {
        width,
        height,
        rgba,
    })
}

fn chunks(mut bytes: &[u8]) -> impl Iterator<Item = Option<(&[u8; 4], &[u8])>> {
    std::iter::from_fn(move || {
        if bytes.is_empty() {
            return None;
        }
        let chunk = (|| {
            let length = u32::from_be_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
            let end = length.checked_add(12)?;
            let (chunk, tail) = bytes.split_at_checked(end)?;
            bytes = tail;
            Some((chunk[4..8].try_into().ok()?, &chunk[8..end - 4]))
        })();
        if chunk.is_none() {
            bytes = &[];
        }
        Some(chunk)
    })
}

pub fn encode(image: &Pixels) -> Option<Vec<u8>> {
    encode_rgba(image.width, image.height, &image.rgba)
}

pub fn encode_rgba(width: u32, height: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    if pixel_count(width, height)? * 4 != rgba.len() {
        return None;
    }
    struct Bounded(Vec<u8>);
    impl Write for Bounded {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > MAX_BYTES - self.0.len() {
                return Err(io::Error::other("clipboard PNG exceeds limit"));
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut output = Bounded(Vec::new());
    let mut encoder = png::Encoder::new(&mut output, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().ok()?;
    {
        let mut stream = writer.stream_writer().ok()?;
        stream.write_all(rgba).ok()?;
        stream.finish().ok()?;
    }
    writer.finish().ok()?;
    Some(output.0)
}
