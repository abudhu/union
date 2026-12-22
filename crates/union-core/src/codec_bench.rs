//! Fixed offline experiment. Not a new network codec or wire format.
mod artifact;
pub use artifact::{Recording, Sample};
mod glyph;
pub use glyph::glyph;

pub const WIDTH: usize = 2496;
pub const HEIGHT: usize = 1664;
pub const FPS: usize = 60;
pub const FRAMES: usize = 180;
pub const RATES: [u32; 3] = [12, 16, 24];
pub const CODECS: [Codec; 3] = [Codec::H264, Codec::Hevc, Codec::Main10];
pub const MAX_FRAME: usize = 8 << 20;
pub const MAX_CASE: usize = 96 << 20;
pub const MAX_HEADER: usize = 64 << 10;
pub const MAGIC: &[u8; 8] = b"UNIONCB1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Codec {
    H264 = 1,
    Hevc = 2,
    Main10 = 3,
}
impl Codec {
    pub const fn name(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
            Self::Main10 => "hevc-main10",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Case {
    pub codec: Codec,
    pub mbps: u32,
}
impl Case {
    pub fn name(self) -> String {
        format!("{}-{}", self.codec.name(), self.mbps)
    }
}

/// Rotate which encoder runs first for each rate to spread cold-start effects.
pub fn matrix() -> impl Iterator<Item = Case> {
    RATES.into_iter().enumerate().flat_map(|(i, mbps)| {
        (0..CODECS.len()).map(move |j| Case {
            codec: CODECS[(i + j) % CODECS.len()],
            mbps,
        })
    })
}

pub struct Encoded {
    pub encoder: String,
    pub header: Vec<u8>,
    pub frames: Vec<Frame>,
}
pub struct Frame {
    pub prepare_us: u64,
    pub encode_us: u64,
    pub data: Vec<u8>,
}

pub fn scene(frame: usize) -> &'static str {
    match frame {
        0..30 => "text",
        30..60 => "scroll",
        60..90 => "move",
        90..150 => "motion",
        _ => "cut_to_idle",
    }
}

// Packed opaque BGRA, no OS fonts or random state. Fixed upper band for
// edge comparisons, including during motion. Lower area changes independently.
pub const TEXT_HEIGHT: usize = 256;
pub const GRADIENT_Y: usize = 256;
const STRIDE: usize = WIDTH * 4;
const DARK: [u8; 4] = [18, 18, 18, 255];
const LIGHT: [u8; 4] = [244, 244, 244, 255];

fn fill(row: &mut [u8], color: [u8; 4]) {
    for p in row.chunks_exact_mut(4) {
        p.copy_from_slice(&color);
    }
}

fn line(row: &mut [u8], y: usize, seed: usize, scale: usize, ink: [u8; 4]) {
    const TEXT: &[u8] = b" UNION 01O 1IL  IF (X == 144) { LET X = 128 + 16; } // SDR TEXT  ";
    for (i, cell) in row.chunks_exact_mut(6 * scale * 4).enumerate() {
        let bits = glyph(TEXT[(i + seed) % TEXT.len()])[y];
        for col in 0..5 {
            if bits & (16 >> col) != 0 {
                fill(&mut cell[col * scale * 4..(col + 1) * scale * 4], ink);
            }
        }
    }
}

/// Render the same nominal 60 Hz sequence on both endpoints. Generation and
/// reference comparison must stay outside encoder and decoder timing windows.
pub fn render(frame: usize, bgra: &mut [u8]) {
    assert_eq!(bgra.len(), STRIDE * HEIGHT);
    assert!(frame < FRAMES);
    let shift = frame.saturating_sub(29).min(30) * 7;
    for (y, row) in bgra.chunks_exact_mut(STRIDE).enumerate() {
        if (GRADIENT_Y..GRADIENT_Y + 64).contains(&y) {
            for (x, p) in row.chunks_exact_mut(4).enumerate() {
                let v = (255 * x / (WIDTH - 1)) as u8;
                p.copy_from_slice(&[v, v, v, 255]);
            }
            continue;
        }
        let doc_y = if y < TEXT_HEIGHT { y } else { y + shift };
        let scale = if y < TEXT_HEIGHT { 1 + (y / 64) % 3 } else { 2 };
        let height = scale * 12;
        let gy = (doc_y % height) / scale;
        for (side, half) in row.chunks_exact_mut(STRIDE / 2).enumerate() {
            let dark = (side == 0) ^ (frame >= 150);
            let (bg, fg) = if dark { (DARK, LIGHT) } else { (LIGHT, DARK) };
            fill(half, bg);
            if gy < 7 {
                let ink = if y >= TEXT_HEIGHT && (doc_y / height).is_multiple_of(4) {
                    if dark {
                        [255, 210, 80, 255]
                    } else {
                        [168, 72, 32, 255]
                    }
                } else {
                    fg
                };
                line(&mut half[48..], gy, doc_y / height, scale, ink);
            }
        }
        if (60..90).contains(&frame) && (384..1152).contains(&y) {
            let x = 4 * (32 + (frame - 60) * 46);
            let panel = &mut row[x..x + 4096];
            fill(
                panel,
                if y < 428 {
                    [160, 102, 8, 255]
                } else {
                    [46, 48, 51, 255]
                },
            );
            if y > 444 && gy < 7 {
                line(&mut panel[56..], gy, y / height, scale, LIGHT);
            }
        }
        if (90..150).contains(&frame) && y >= 320 {
            // Pan across a deterministic textured scene with independent
            // moving foreground. Not uncompressible per-frame random noise.
            let t = frame - 90;
            for (x, p) in row.chunks_exact_mut(4).enumerate() {
                let u = x + t * 9;
                let v = y + t * 3;
                let texture = ((u / 4 * 17) ^ (v / 4 * 31) ^ ((u * v) >> 8)) & 31;
                let dx = x as i32 - (450 + t * 26) as i32;
                let dy = y as i32 - 950;
                let pixel = if dx * dx + dy * dy < 270 * 270 {
                    [60 + texture as u8, (x / 3) as u8, 220, 255]
                } else {
                    [
                        (u / 6 + texture) as u8,
                        (v / 4 + texture) as u8,
                        ((u + v) / 8 + texture) as u8,
                        255,
                    ]
                };
                p.copy_from_slice(&pixel);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn synthetic_sequence_holds_then_scrolls_and_cuts_without_residual_pixels() {
        let mut a = vec![0; STRIDE * HEIGHT];
        let mut b = vec![255; STRIDE * HEIGHT];
        render(0, &mut a);
        render(29, &mut b);
        assert!(a == b);
        for i in [30, 67, 128] {
            render(i, &mut b);
            assert!(a[..STRIDE * 320] == b[..STRIDE * 320]);
            assert!(a[STRIDE * 320..] != b[STRIDE * 320..]);
        }
        render(59, &mut a);
        render(60, &mut b);
        assert!(a[STRIDE * 1200..] == b[STRIDE * 1200..]);
        render(150, &mut b);
        assert_ne!(a[0], b[0]);
        render(FRAMES - 1, &mut a);
        assert!(a == b);
    }
}
