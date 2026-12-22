use serde_json::{Value, json};
use union_core::codec_bench::{Case, FPS, GRADIENT_Y, HEIGHT, Sample, TEXT_HEIGHT, WIDTH, scene};

#[derive(Clone, Copy, Default)]
struct Error {
    sum: u64,
    count: u64,
}
impl Error {
    fn push(&mut self, d: i32) {
        self.sum += (d * d) as u64;
        self.count += 1;
    }
    fn rmse(self) -> Option<f64> {
        (self.count > 0).then(|| (self.sum as f64 / self.count as f64).sqrt() / 4.0)
    }
}

#[derive(Default, Clone, Copy)]
pub(super) struct Measurement {
    prepare: u64,
    encode: u64,
    decode: u64,
    bytes: u64,
    key: bool,
    text: Error,
    edges: Error,
    gradient: Error,
    other: Error,
}

// BT.709 full-range R'G'B' to nominal video Y' 64..940. Compare both
// decoded depths on the same 10-bit scale; report errors in 8-bit steps.
fn reference(p: &[u8]) -> i32 {
    let full = 722 * i32::from(p[0]) + 7152 * i32::from(p[1]) + 2126 * i32::from(p[2]);
    64 + ((i64::from(full) * 876 + 1_275_000) / 2_550_000) as i32
}

impl Measurement {
    pub(super) fn new(
        sample: &Sample<'_>,
        decode: u64,
        key: bool,
        source: &[u8],
        luma: &[u16],
    ) -> Self {
        let mut m = Self {
            prepare: sample.prepare_us,
            encode: sample.encode_us,
            decode,
            bytes: sample.data.len() as u64,
            key,
            ..Self::default()
        };
        let mut prev_row = [0i32; WIDTH];
        for (y, (rgb, decoded)) in source
            .chunks_exact(WIDTH * 4)
            .zip(luma.chunks_exact(WIDTH))
            .enumerate()
        {
            let mut left = 0;
            for (x, (p, &v)) in rgb.chunks_exact(4).zip(decoded).enumerate() {
                let target = reference(p);
                let error = target - i32::from(v);
                if y < TEXT_HEIGHT {
                    m.text.push(error);
                    if (x > 0 && x != WIDTH / 2 && (target - left).abs() > 128)
                        || (y > 0 && (target - prev_row[x]).abs() > 128)
                    {
                        m.edges.push(error);
                    }
                    left = target;
                    prev_row[x] = target;
                } else if y < GRADIENT_Y + 64 {
                    m.gradient.push(error);
                } else {
                    m.other.push(error);
                }
            }
        }
        m
    }
}

fn stats(values: impl Iterator<Item = u64>) -> Value {
    let mut v: Vec<_> = values.collect();
    if v.is_empty() {
        return Value::Null;
    }
    v.sort_unstable();
    let quantile = |p: usize| v[(v.len() * p).div_ceil(100) - 1];
    json!({"mean":v.iter().sum::<u64>() as f64/v.len() as f64,"p50":quantile(50usize),"p95":quantile(95),"p99":quantile(99),"max":v.last()})
}

fn analyze(frames: &[Measurement]) -> Value {
    let rmse = |field: fn(&Measurement) -> Error| {
        frames
            .iter()
            .map(field)
            .fold(Error::default(), |a, b| Error {
                sum: a.sum + b.sum,
                count: a.count + b.count,
            })
            .rmse()
    };
    // Active codec time only. Does not include test-pattern generation, file
    // access, fidelity analysis, network, display or the actual capture cadence.
    let capacity = |field: fn(&Measurement) -> u64| {
        let micros = frames.iter().map(field).sum::<u64>();
        (micros > 0).then(|| frames.len() as f64 * 1e6 / micros as f64)
    };
    let n = frames.len();
    json!({"frames":n,"encoded_bytes":stats(frames.iter().map(|m|m.bytes)),
        "payload_mbps_at_60hz":frames.iter().map(|m|m.bytes).sum::<u64>() as f64*8.0*FPS as f64/(n as f64*1e6),
        "keyframes":frames.iter().filter(|m|m.key).count(),
        "keyframe_bytes":stats(frames.iter().filter(|m|m.key).map(|m|m.bytes)),
        "prepare_us":stats(frames.iter().map(|m|m.prepare)),"encode_us":stats(frames.iter().map(|m|m.encode)),
        "decode_us":stats(frames.iter().map(|m|m.decode)),
        "serial_codec_sum_us":stats(frames.iter().map(|m|m.prepare+m.encode+m.decode)),
        "host_over_frame_budget":frames.iter().filter(|m|(m.prepare+m.encode)*FPS as u64>1_000_000).count(),
        "decode_over_frame_budget":frames.iter().filter(|m|m.decode*FPS as u64>1_000_000).count(),
        "active_time_fps":{"prepare_encode":capacity(|m|m.prepare+m.encode),"decode":capacity(|m|m.decode)},
        "luma_rmse_8bit":{"text":rmse(|m|m.text),"text_edges":rmse(|m|m.edges),"gradient":rmse(|m|m.gradient),"scene":rmse(|m|m.other)}})
}

pub(super) fn summary(case: Case, encoder: &str, frames: &[Measurement]) -> Value {
    let mut by_scene = json!({});
    let mut i = 0;
    while i < frames.len() {
        let name = scene(i);
        let start = i;
        while i < frames.len() && scene(i) == name {
            i += 1;
        }
        by_scene[name] = analyze(&frames[start..i]);
    }
    json!({"case":case.name(),"encoder":encoder,"hardware_decode":true,"width":WIDTH,"height":HEIGHT,"fps":FPS,"target_mbps":case.mbps,
        "first_keyframe_bytes":frames[0].bytes,"first_encode_us":frames[0].encode,"first_decode_us":frames[0].decode,
        "all":analyze(frames),"after_first":analyze(&frames[1..]),"scenes":by_scene})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compares_equal_luma_across_depths_and_detects_lost_edges() {
        let mut source = vec![0; WIDTH * 4];
        source[4..7].fill(255);
        let mut decoded = vec![64; WIDTH];
        decoded[1] = 940;
        let sample = Sample {
            prepare_us: 1000,
            encode_us: 16000,
            data: &[0; 4],
        };
        let exact = Measurement::new(&sample, 900, true, &source, &decoded);
        assert_eq!(exact.edges.rmse(), Some(0.0));
        decoded[1] = 64;
        let lost = Measurement::new(&sample, 900, false, &source, &decoded);
        assert!(lost.edges.rmse().unwrap() > 150.0);
        assert!(lost.edges.rmse() > lost.text.rmse());
        let row = analyze(&[exact, lost]);
        assert_eq!(row["host_over_frame_budget"], 2);
        assert_eq!(row["decode_over_frame_budget"], 0);
        assert_eq!(row["keyframes"], 1);
        assert!(analyze(&[lost])["keyframe_bytes"].is_null());
    }
    #[test]
    fn nearest_rank_keeps_a_single_spike_out_of_the_p95_but_not_max() {
        let row = stats((1..=19).chain([9000]));
        assert_eq!(row["p95"], 19);
        assert_eq!(row["max"], 9000);
    }
}
