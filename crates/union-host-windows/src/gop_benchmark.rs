//! Analyze the matched encoder outputs after teardown, outside all timings.
//! A GOP request is a ceiling, not proof of an IDR cadence.
use super::Trial;
use crate::codec::{parse_config, parse_h264};
use serde_json::{Value, json};
use union_core::codec_bench::{Encoded, FPS, Frame, HEIGHT, WIDTH};

#[derive(Default)]
struct Pictures {
    bytes: usize,
    largest: usize,
    encode_us: Vec<u64>,
}

impl Pictures {
    fn push(&mut self, frame: &Frame) {
        self.bytes += frame.data.len();
        self.largest = self.largest.max(frame.data.len());
        self.encode_us.push(frame.encode_us);
    }

    fn report(mut self) -> Value {
        self.encode_us.sort_unstable();
        let count = self.encode_us.len();
        let total = self.encode_us.iter().sum::<u64>();
        let p95 = (count != 0).then(|| self.encode_us[(count * 95).div_ceil(100) - 1]);
        json!({
            "pictures": count, "payload_bytes": self.bytes, "max_picture_bytes": self.largest,
            "encode_mean_us": total.checked_div(count as u64), "encode_p95_us": p95,
            "encode_max_us": self.encode_us.last(),
            "encode_over_frame_period": self.encode_us.iter().filter(|&&us| us > 1_000_000 / FPS as u64).count(),
        })
    }
}

pub(super) fn summary(trial: Trial, recording: &Encoded) -> Result<Value, String> {
    let Trial::Gop(requested) = trial else {
        return Err("expected GOP trial".into());
    };
    let length_size = if recording.header.is_empty() {
        None
    } else {
        parse_config(&recording.header)?.length_size
    };
    let mut idrs = Vec::new();
    let mut recurring = Pictures::default();
    let mut non_idr = Pictures::default();
    let mut steady = Pictures::default();
    for (index, frame) in recording.frames.iter().enumerate() {
        let parsed = parse_h264(&frame.data, length_size)
            .map_err(|e| format!("H.264 picture {index}: {e}"))?;
        let idr = parsed.first_idr.is_some();
        if idr == parsed.nal_types.contains(&1)
            || parsed
                .nal_types
                .iter()
                .any(|n| matches!(n, 2..=4 | 19..=21))
        {
            return Err(format!("missing or mixed H.264 slices at picture {index}"));
        }
        if idr {
            idrs.push(index);
        }
        if index != 0 {
            steady.push(frame);
            if idr {
                recurring.push(frame);
            } else {
                non_idr.push(frame);
            }
        }
    }
    if idrs.first() != Some(&0) {
        return Err("missing initial H.264 IDR".into());
    }
    let first = &recording.frames[0];
    Ok(json!({
        "case": trial.case().name(), "encoder": recording.encoder,
        "width": WIDTH, "height": HEIGHT, "fps": FPS, "requested_gop": requested,
        "pictures": recording.frames.len(), "payload_bytes": first.data.len() + steady.bytes,
        "idr_indices": idrs, "initial_idr": {"payload_bytes": first.data.len(), "encode_us": first.encode_us},
        "after_first": steady.report(), "recurring_idr": recurring.report(), "non_idr": non_idr.report(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(data: &[u8], encode_us: u64) -> Frame {
        Frame {
            data: data.to_vec(),
            encode_us,
            prepare_us: 0,
        }
    }

    #[test]
    fn counts_pictures_not_slices_and_excludes_startup_from_tail_cost() {
        let recording = Encoded {
            encoder: "test".into(),
            header: vec![],
            frames: vec![
                frame(&[0, 0, 1, 0x65, 1], 60_000),
                frame(&[0, 0, 1, 0x41, 2], 16_666),
                frame(&[0, 0, 1, 0x65, 3, 0, 0, 1, 0x65, 4], 16_667),
            ],
        };
        let row = summary(Trial::Gop(Some(120)), &recording).unwrap();
        assert_eq!(row["idr_indices"], json!([0, 2]));
        assert_eq!(row["payload_bytes"], 20);
        assert_eq!(row["recurring_idr"]["payload_bytes"], 10);
        assert_eq!(row["after_first"]["encode_over_frame_period"], 1);
        assert_eq!(row["after_first"]["encode_p95_us"], 16_667);
        assert_eq!(row["non_idr"]["encode_max_us"], 16_666);
    }

    #[test]
    fn avcc_uses_declared_lengths_and_does_not_invent_recurring_idrs() {
        let mut recording = Encoded {
            encoder: "test".into(),
            header: vec![
                1, 66, 0, 30, 0xfc, 0xe1, 0, 4, 0x67, 66, 0, 30, 1, 0, 2, 0x68, 1,
            ],
            frames: vec![frame(&[2, 0x65, 1], 100), frame(&[2, 0x41, 2], 200)],
        };
        let row = summary(Trial::Gop(None), &recording).unwrap();
        assert_eq!(row["idr_indices"], json!([0]));
        assert_eq!(row["recurring_idr"]["pictures"], 0);
        assert!(row["recurring_idr"]["encode_mean_us"].is_null());
        for data in [vec![2, 6, 1], vec![2, 0x41, 1, 2, 0x65, 1], vec![2, 0x65]] {
            recording.frames[1].data = data;
            assert!(summary(Trial::Gop(None), &recording).is_err());
        }
    }
}
