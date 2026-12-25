//! Clipboard BI_RGB/BI_BITFIELDS DIBs with one bounded RGB plane. No file
//! headers, palettes, embedded JPEG/PNG, linked profiles or RLE are accepted.
use union_core::clipboard_image::{Pixels, pixel_count};

const INFO: usize = 40;
const V5: usize = 124;
const MASKS: [u32; 4] = [0x00ff0000, 0x0000ff00, 0x000000ff, 0xff000000];

pub(super) const MAX_BYTES: usize = V5 + 4 * union_core::clipboard_image::MAX_PIXELS as usize;

pub(super) fn decode(bytes: &[u8]) -> Option<Pixels> {
    let word = |i| Some(u16::from_le_bytes(bytes.get(i..i + 2)?.try_into().ok()?));
    let dword = |i| Some(u32::from_le_bytes(bytes.get(i..i + 4)?.try_into().ok()?));
    let header = dword(0)? as usize;
    if !matches!(header, INFO | V5) || bytes.len() > MAX_BYTES || bytes.len() < header {
        return None;
    }
    let width = u32::try_from(dword(4)? as i32).ok()?;
    let vertical = dword(8)? as i32;
    let height = vertical.unsigned_abs();
    let count = pixel_count(width, height)?;
    let bpp = word(14)?;
    if word(12)? != 1 || !matches!(bpp, 24 | 32) || dword(32)? != 0 {
        return None;
    }
    // No profiles (including file-backed profiles) and no palette offset.
    if header == V5 && (dword(112)? != 0 || dword(116)? != 0) {
        return None;
    }
    let (offset, alpha) = match dword(16)? {
        0 => (header, false), // BI_RGB has no defined alpha byte
        3 if bpp == 32 && [dword(40)?, dword(44)?, dword(48)?] == MASKS[..3] => {
            if header == V5 {
                let alpha = dword(52)?;
                if alpha != 0 && alpha != MASKS[3] {
                    return None;
                }
                (header, alpha != 0)
            } else {
                (header + 12, false)
            }
        }
        _ => return None,
    };
    let channels = usize::from(bpp / 8);
    let row_bytes = width as usize * channels;
    let stride = row_bytes.next_multiple_of(4);
    let data = bytes.get(offset..offset + stride * height as usize)?;
    let mut rgba = Vec::with_capacity(count * 4);
    for index in 0..height as usize {
        let row = if vertical < 0 {
            index
        } else {
            height as usize - 1 - index
        };
        for pixel in data[row * stride..][..row_bytes].chunks_exact(channels) {
            rgba.extend([
                pixel[2],
                pixel[1],
                pixel[0],
                if alpha { pixel[3] } else { 255 },
            ]);
        }
    }
    Some(Pixels {
        width,
        height,
        rgba,
    })
}

pub(super) fn write(image: &Pixels, dst: &mut [u8]) {
    fn store(dst: &mut [u8], offset: usize, value: u32) {
        dst[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    // Native GDIs use little-endian BGR(A). Negative height is top-down.
    store(dst, 0, V5 as u32);
    store(dst, 4, image.width);
    store(dst, 8, (-(image.height as i32)) as u32);
    store(dst, 12, 1 | 32 << 16);
    store(dst, 16, 3); // BI_BITFIELDS
    store(dst, 20, image.rgba.len() as u32);
    for (index, mask) in MASKS.into_iter().enumerate() {
        store(dst, 40 + index * 4, mask);
    }
    store(dst, 56, 0x73524742); // LCS_sRGB
    store(dst, 108, 4); // LCS_GM_IMAGES
    for (src, dst) in image
        .rgba
        .chunks_exact(4)
        .zip(dst[V5..].chunks_exact_mut(4))
    {
        dst.copy_from_slice(&[src[2], src[1], src[0], src[3]]);
    }
}

pub(super) fn buffer_size(image: &Pixels) -> usize {
    V5 + image.rgba.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_dib_v5_preserves_top_down_rows_and_straight_alpha() {
        let pixels = Pixels {
            width: 1,
            height: 2,
            rgba: vec![20, 30, 100, 50, 200, 190, 180, 255],
        };
        let mut bytes = vec![0; buffer_size(&pixels)];
        write(&pixels, &mut bytes);
        assert_eq!(&bytes[V5..], &[100, 30, 20, 50, 180, 190, 200, 255]);
        assert_eq!(decode(&bytes).unwrap().rgba, pixels.rgba);
        assert!(decode(&bytes[..bytes.len() - 1]).is_none());
        bytes[112] = 1;
        assert!(decode(&bytes).is_none());
        bytes[112] = 0;
        bytes[52] = 1;
        assert!(decode(&bytes).is_none());
    }

    #[test]
    fn image_dib_24bit_padding_and_bottom_up_rows_do_not_change_pixels() {
        let mut bytes = [0; INFO + 8];
        bytes[..4].copy_from_slice(&(INFO as u32).to_le_bytes());
        bytes[4..8].copy_from_slice(&1u32.to_le_bytes());
        bytes[8..12].copy_from_slice(&2u32.to_le_bytes());
        bytes[12..16].copy_from_slice(&[1, 0, 24, 0]);
        bytes[INFO..].copy_from_slice(&[3, 2, 1, 99, 6, 5, 4, 77]);
        assert_eq!(decode(&bytes).unwrap().rgba, [4, 5, 6, 255, 1, 2, 3, 255]);
        bytes[8..12].copy_from_slice(&i32::MIN.to_le_bytes());
        assert!(decode(&bytes).is_none());
    }
}
