//! Self-authored opaque BGRA8 test card. All pixels are generated from constants.
use crate::codec::{self, BgraLayout};
use crate::fixture::{HEIGHT, WIDTH};
use union_core::codec_bench::glyph;

type Rgb = [u8; 3];
const BLACK: Rgb = [0; 3];
const WHITE: Rgb = [255; 3];
const DARK: Rgb = [17, 22, 32];
const LIGHT: Rgb = [235, 239, 248];
const RGB: [Rgb; 6] = [
    [255, 0, 0],
    [0, 255, 0],
    [0, 0, 255],
    [0, 255, 255],
    [255, 0, 255],
    [255, 255, 0],
];

fn rect(card: &mut [u8], x: usize, y: usize, width: usize, height: usize, [r, g, b]: Rgb) {
    assert!(x + width <= WIDTH as usize && y + height <= HEIGHT as usize);
    for row in y..y + height {
        let at = (row * WIDTH as usize + x) * 4;
        for p in card[at..at + 4 * width].chunks_exact_mut(4) {
            p.copy_from_slice(&[b, g, r, 255]);
        }
    }
}

fn text(card: &mut [u8], x: usize, y: usize, scale: usize, runs: &[(&str, Rgb)]) {
    let mut x = x;
    for &(string, ink) in runs {
        for ch in string.bytes() {
            for (row, bits) in glyph(ch).into_iter().enumerate() {
                for col in 0..5 {
                    if bits & (1 << (4 - col)) != 0 {
                        rect(card, x + col * scale, y + row * scale, scale, scale, ink);
                    }
                }
            }
            x += 6 * scale;
        }
    }
}

fn bgra_card() -> Vec<u8> {
    let mut card = vec![0; WIDTH as usize * HEIGHT as usize * 4];
    rect(&mut card, 0, 0, WIDTH as usize, HEIGHT as usize, DARK);
    text(&mut card, 48, 48, 6, &[("UNION SDR TEXT CARD", WHITE)]);
    text(
        &mut card,
        48,
        114,
        3,
        &[("1920X1080 / NV12 / 4 2 0", [128, 196, 255])],
    );
    rect(&mut card, 48, 172, 900, 590, BLACK);
    rect(&mut card, 972, 172, 900, 590, LIGHT);

    for (x, ink, keyword, number, note) in [
        (72, WHITE, [64, 224, 255], [255, 128, 208], [144, 226, 105]),
        (996, BLACK, [0, 64, 180], [150, 0, 105], [18, 100, 18]),
    ] {
        text(&mut card, x, 198, 4, &[("MONO / COLOR", ink)]);
        for (row, scale) in (1..=5).enumerate() {
            let y = 256 + row * 96;
            text(
                &mut card,
                x,
                y,
                scale,
                &[("LET X = 128 + 16;  01O 1IL", ink)],
            );
            text(
                &mut card,
                x,
                y + 41,
                scale,
                &[
                    ("IF", keyword),
                    (" (X == ", ink),
                    ("144", number),
                    (") {", ink),
                    (" // SDR", note),
                ],
            );
        }
    }

    for gray in 0..16 {
        rect(
            &mut card,
            48 + gray * 114,
            790,
            114,
            84,
            [(gray * 17) as u8; 3],
        );
    }
    for (index, color) in RGB.into_iter().enumerate() {
        rect(&mut card, 48 + index * 304, 896, 304, 76, color);
    }
    // High-contrast fine edges at 1, 2, 3, and 4 source pixels per stripe.
    for step in 1..=4 {
        for col in 0..448 {
            let ink = if col / step % 2 == 0 { BLACK } else { WHITE };
            rect(&mut card, 48 + (step - 1) * 456 + col, 996, 1, 36, ink);
        }
    }
    card
}

pub fn nv12_card() -> Result<Vec<u8>, &'static str> {
    let bgra = bgra_card();
    let layout = BgraLayout::packed(WIDTH, HEIGHT)?;
    codec::bgra_rows_to_nv12(layout, |index| bgra.get(layout.active_row(index)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glyph_and_sdr_edges_are_deterministic_and_opaque() {
        let card = bgra_card();
        assert_eq!(card, bgra_card());
        assert_eq!(card.len(), 1920 * 1080 * 4);
        assert!(card.chunks_exact(4).all(|p| p[3] == 255));
        let at = |x: usize, y: usize| &card[(y * 1920 + x) * 4..][..4];
        // L's first stroke and top-row gap, a colored I, and inverse contrast.
        assert_eq!(at(72, 256), [255, 255, 255, 255]);
        assert_eq!(at(73, 256), [0, 0, 0, 255]);
        assert_eq!(at(73, 297), [255, 224, 64, 255]);
        assert_eq!(at(996, 256), [0, 0, 0, 255]);
        assert_eq!(at(997, 256), [248, 239, 235, 255]);
        assert_eq!(at(161, 800), [0, 0, 0, 255]);
        assert_eq!(at(162, 800), [17, 17, 17, 255]);
        assert_eq!(at(351, 900), [0, 0, 255, 255]);
        assert_eq!(at(352, 900), [0, 255, 0, 255]);
    }

    #[test]
    fn text_card_enters_the_shared_bt709_nv12_converter() {
        let nv12 = nv12_card().unwrap();
        assert_eq!(nv12.len(), 1920 * 1080 * 3 / 2);
        let y = |x: usize, y: usize| nv12[y * 1920 + x];
        assert_eq!(y(72, 256), 235);
        assert_eq!(y(73, 256), 16);
        assert_eq!(y(49, 900), 63);
        let uv = 1920 * 1080 + (900 / 2) * 1920 + 48;
        assert_eq!(&nv12[uv..uv + 2], &[102, 240]);
    }
}
