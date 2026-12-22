//! Serial, hardware-only VideoToolbox measurements. No streaming or display state.
use std::ffi::c_void;
use std::ptr::NonNull;
use union_core::codec_bench::{Codec, FPS, HEIGHT, WIDTH};

#[repr(C)]
struct BenchError {
    text: *mut u8,
    capacity: usize,
}

#[link(name = "union_codec_bench", kind = "static")]
#[link(name = "Foundation", kind = "framework")]
#[link(name = "objc")]
unsafe extern "C" {
    fn union_bench_create(
        count: usize,
        sets: *const *const u8,
        sizes: *const usize,
        main10: bool,
        width: usize,
        height: usize,
        fps: i32,
        error: BenchError,
    ) -> *mut c_void;
    fn union_bench_decode(
        decoder: *mut c_void,
        frame: usize,
        bytes: *const u8,
        length: usize,
        luma: *mut u16,
        elapsed: *mut u64,
        error: BenchError,
    ) -> bool;
    fn union_bench_destroy(decoder: *mut c_void, error: BenchError) -> bool;
}

fn checked<T>(call: impl FnOnce(BenchError) -> Option<T>) -> Result<T, String> {
    let mut text = [0; 256];
    call(BenchError {
        text: text.as_mut_ptr(),
        capacity: text.len(),
    })
    .ok_or_else(|| {
        let end = text.iter().position(|&b| b == 0).unwrap_or(text.len());
        String::from_utf8_lossy(&text[..end]).into_owned()
    })
}

pub struct Decoder(Option<NonNull<c_void>>);

impl Decoder {
    pub fn new(codec: Codec, sets: &[Vec<u8>]) -> Result<Self, String> {
        let count = if codec == Codec::H264 { 2 } else { 3 };
        if sets.len() != count || sets.iter().any(Vec::is_empty) {
            return Err(format!(
                "expected {count} nonempty {codec:?} parameter sets"
            ));
        }
        let mut pointers = [std::ptr::null(); 3];
        let mut sizes = [0; 3];
        for (index, set) in sets.iter().enumerate() {
            pointers[index] = set.as_ptr();
            sizes[index] = set.len();
        }
        checked(|error| {
            // SAFETY: The count entries and their data live through format creation.
            // CoreMedia owns the resulting description; the bridge borrows no slices.
            let raw = unsafe {
                union_bench_create(
                    count,
                    pointers.as_ptr(),
                    sizes.as_ptr(),
                    codec == Codec::Main10,
                    WIDTH,
                    HEIGHT,
                    FPS as i32,
                    error,
                )
            };
            NonNull::new(raw).map(|handle| Self(Some(handle)))
        })
    }

    pub fn decode(&mut self, frame: usize, avcc: &[u8], luma: &mut [u16]) -> Result<u64, String> {
        if avcc.is_empty() || luma.len() != WIDTH * HEIGHT {
            return Err("expected a coded sample and one full luma plane".into());
        }
        let decoder = self.0.expect("only finish and drop take the decoder");
        checked(|error| {
            let mut elapsed = 0;
            // SAFETY: Exclusive live handle. The bridge copies compressed input and
            // writes only the configured WIDTH * HEIGHT samples, synchronously.
            let ok = unsafe {
                union_bench_decode(
                    decoder.as_ptr(),
                    frame,
                    avcc.as_ptr(),
                    avcc.len(),
                    luma.as_mut_ptr(),
                    &mut elapsed,
                    error,
                )
            };
            ok.then_some(elapsed)
        })
    }

    fn close(&mut self) -> Result<(), String> {
        let Some(decoder) = self.0.take() else {
            return Ok(());
        };
        checked(|error| {
            // SAFETY: Taking the handle transfers sole ownership to the bridge,
            // which drains, invalidates and frees it even on an error.
            unsafe { union_bench_destroy(decoder.as_ptr(), error) }.then_some(())
        })
    }

    pub fn finish(mut self) -> Result<(), String> {
        self.close()
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::process::Command;

    // The test executable writes a length before each raw parameter set and AU.
    fn record(input: &mut &[u8]) -> Vec<u8> {
        let mut size = [0; 4];
        input.read_exact(&mut size).unwrap();
        let mut data = vec![0; u32::from_be_bytes(size) as usize];
        input.read_exact(&mut data).unwrap();
        data
    }

    #[test]
    #[ignore = "requires Apple hardware H.264, HEVC Main and Main10 encode/decode"]
    fn synthetic_hardware_round_trip() {
        let temp = std::env::temp_dir().join(format!("union-codec-{}", std::process::id()));
        std::fs::create_dir(&temp).unwrap();
        let generator = temp.join("encode");
        let status = Command::new("xcrun")
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args([
                "clang",
                "tests/codec_bench.m",
                "-fobjc-arc",
                "-fblocks",
                "-O2",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-mmacosx-version-min=14.4",
            ])
            .arg(format!("-DBENCH_WIDTH={WIDTH}"))
            .arg(format!("-DBENCH_HEIGHT={HEIGHT}"))
            .arg(format!("-DBENCH_FPS={FPS}"))
            .args(["-framework", "Foundation", "-framework", "CoreFoundation"])
            .args(["-framework", "CoreMedia", "-framework", "CoreVideo"])
            .args(["-framework", "VideoToolbox", "-o"])
            .arg(&generator)
            .status()
            .unwrap();
        assert!(status.success(), "compiling test encoder");
        let output = Command::new(&generator).output().unwrap();
        std::fs::remove_file(generator).unwrap();
        std::fs::remove_dir(temp).unwrap();
        assert!(
            output.status.success(),
            "hardware encoder failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut input = output.stdout.as_slice();
        let mut luma = vec![0; WIDTH * HEIGHT];
        for codec in [Codec::H264, Codec::Hevc, Codec::Main10] {
            let count = if codec == Codec::H264 { 2 } else { 3 };
            let sets: Vec<_> = (0..count).map(|_| record(&mut input)).collect();
            let mut header = Vec::new();
            for nal in &sets {
                header.extend_from_slice(&[0, 0, 0, 1]);
                header.extend_from_slice(nal);
            }
            let mut stream = crate::bitstream::Stream::new(codec, &header).unwrap();
            let mut decoder = Decoder::new(codec, &sets).unwrap();
            for frame in 0..2 {
                // Exercise the Windows Annex B normalization with native coded
                // samples, not just the SDK's convenient length-prefixed form.
                let bytes = record(&mut input);
                let mut src = bytes.as_slice();
                let mut annex = Vec::new();
                while !src.is_empty() {
                    annex.extend_from_slice(&[0, 0, 1]);
                    annex.extend_from_slice(&record(&mut src));
                }
                let mut sample = Vec::new();
                let key = stream.picture(&annex, &mut sample).unwrap();
                assert!(frame > 0 || key);
                assert_eq!(stream.sets, sets);
                if frame == 0 && codec != Codec::H264 {
                    let wrong = if codec == Codec::Hevc {
                        Codec::Main10
                    } else {
                        Codec::Hevc
                    };
                    // A VT output-format request is not evidence of source depth.
                    let mut mislabeled = crate::bitstream::Stream::new(wrong, &header).unwrap();
                    assert!(mislabeled.picture(&annex, &mut Vec::new()).is_err());
                }
                let elapsed = decoder.decode(frame, &sample, &mut luma).unwrap();
                eprintln!(
                    "{codec:?} synthetic Mac frame {frame}: {elapsed} us, {} bytes",
                    sample.len()
                );
                // Center of each independently colored quadrant, in 10-bit units.
                for (quadrant, expected) in [192, 384, 576, 768].into_iter().enumerate() {
                    let x = WIDTH / 4 + (quadrant % 2) * (WIDTH / 2);
                    let y = HEIGHT / 4 + (quadrant / 2) * (HEIGHT / 2);
                    let expected = if frame == 0 { expected } else { 960 - expected };
                    let actual = luma[y * WIDTH + x];
                    assert!(
                        actual.abs_diff(expected) <= 8,
                        "{codec:?} frame {frame} quadrant {quadrant}: {actual} vs {expected}"
                    );
                }
            }
            decoder.finish().unwrap();
        }
        assert!(input.is_empty());
    }
}
