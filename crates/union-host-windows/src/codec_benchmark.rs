//! Each driver trial has its own process and deadline. No work on the live
//! capture, transport, input, clipboard or identity paths.
use std::process::ExitCode;

pub(super) const FLAG: &str = "--codec-benchmark";
pub(super) const GOP_FLAG: &str = "--h264-gop-benchmark";

#[cfg(any(test, all(windows, target_arch = "aarch64")))]
#[path = "gop_benchmark.rs"]
mod gop;

#[cfg(any(test, all(windows, target_arch = "aarch64")))]
use union_core::codec_bench::{Case, Codec};

#[cfg(any(test, all(windows, target_arch = "aarch64")))]
#[derive(Clone, Copy)]
pub(crate) enum Trial {
    Dxgi(Case),
    MemoryCheck(Case),
    Gop(Option<u32>),
}

#[cfg(any(test, all(windows, target_arch = "aarch64")))]
impl Trial {
    fn control(case: Case) -> Option<Self> {
        (case.mbps == 16 && case.codec != Codec::H264).then_some(Self::MemoryCheck(case))
    }

    #[cfg(all(windows, target_arch = "aarch64"))]
    fn name(self) -> String {
        match self {
            Self::Dxgi(case) => case.name(),
            Self::MemoryCheck(case) => format!("memory-{}", case.name()),
            Self::Gop(None) => "default".into(),
            Self::Gop(Some(size)) => size.to_string(),
        }
    }

    pub(crate) fn case(self) -> Case {
        match self {
            Self::Dxgi(case) | Self::MemoryCheck(case) => case,
            Self::Gop(_) => Case {
                codec: Codec::H264,
                mbps: 24,
            },
        }
    }
}

#[cfg(any(test, all(windows, target_arch = "aarch64")))]
pub(crate) fn sample_size(bytes: usize, remaining: usize) -> Result<(), String> {
    let limit = remaining.min(union_core::codec_bench::MAX_FRAME);
    match bytes {
        0 => Err("zero-byte output after matched timestamp and duration".into()),
        n if n > limit => Err(format!(
            "encoded output {n} bytes exceeds {limit}-byte limit"
        )),
        _ => Ok(()),
    }
}

#[cfg(any(test, all(windows, target_arch = "aarch64")))]
pub(crate) fn check_packed_layout(
    stride: u32,
    length: Option<u32>,
    expected_stride: u32,
    expected_length: u32,
) -> Result<(), String> {
    if stride != expected_stride || length.is_some_and(|n| n != expected_length) {
        return Err(format!(
            "system memory requires packed stride {expected_stride} and size {expected_length}; negotiated stride {stride}, size {length:?}"
        ));
    }
    Ok(())
}

// One diagnostic frame, same BT.709 input as frame zero. P010 stores each
// video-range component in the high ten bits of a little-endian word. Expand
// the eight-bit source in place; this is a delivery test, not a fidelity score.
#[cfg(any(test, all(windows, target_arch = "aarch64")))]
pub(crate) fn expand_p010(data: &mut Vec<u8>) {
    let n = data.len();
    data.resize(n * 2, 0);
    for i in (0..n).rev() {
        data[2 * i + 1] = data[i];
        data[2 * i] = 0;
    }
}

#[cfg(any(test, all(windows, target_arch = "aarch64")))]
#[derive(serde::Serialize, serde::Deserialize)]
struct MemoryReceipt {
    encoder: String,
    output_bytes: usize,
}

#[cfg(not(all(windows, target_arch = "aarch64")))]
pub(super) fn run(args: &[String]) -> ExitCode {
    let flag = if args.iter().any(|s| s == GOP_FLAG) {
        GOP_FLAG
    } else {
        FLAG
    };
    eprintln!("{flag} requires native Windows ARM64");
    ExitCode::from(2)
}

#[cfg(all(windows, target_arch = "aarch64"))]
pub(super) fn run(args: &[String]) -> ExitCode {
    let result = match args {
        [flag] if flag == GOP_FLAG => native::compare_gop(),
        [worker, flag, name] if worker == crate::supervisor::WORKER_FLAG && flag == GOP_FLAG => {
            native::gop_worker(name)
        }
        [flag, output] if flag == FLAG && !output.is_empty() && !output.starts_with('-') => {
            batch::run(output.as_ref(), native::collect)
        }
        [worker, flag, name] if worker == crate::supervisor::WORKER_FLAG && flag == FLAG => {
            native::worker(name)
        }
        _ => return ExitCode::from(2),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(all(windows, target_arch = "aarch64"))]
mod native {
    use super::{FLAG, GOP_FLAG, MemoryReceipt, Trial, gop};
    use crate::supervisor;
    use std::{
        io::{self, Write},
        process::Command,
        time::Duration,
    };
    use union_core::codec_bench::{MAX_CASE, matrix};

    pub(super) fn worker(name: &str) -> Result<(), String> {
        let trial = matrix()
            .flat_map(|case| std::iter::once(Trial::Dxgi(case)).chain(Trial::control(case)))
            .find(|t| t.name() == name)
            .ok_or("unknown benchmark case")?;
        supervisor::check_worker_handoff(crate::cli::Mode::SyntheticStream)?;
        let recording = crate::windows_probe::benchmark(trial)?;
        let mut pipe = io::BufWriter::new(io::stdout().lock());
        if let Trial::MemoryCheck(_) = trial {
            let [frame] = recording.frames.as_slice() else {
                return Err("expected one diagnostic frame".into());
            };
            let receipt = MemoryReceipt {
                encoder: recording.encoder,
                output_bytes: frame.data.len(),
            };
            serde_json::to_writer(&mut pipe, &receipt).map_err(|e| e.to_string())?;
            return pipe.flush().map_err(|e| e.to_string());
        }
        recording.emit(trial.case(), |bytes| {
            pipe.write_all(bytes).map_err(|_| "benchmark pipe closed")
        })?;
        pipe.flush().map_err(|e| e.to_string())
    }

    const GOP_TRIALS: [Trial; 2] = [Trial::Gop(None), Trial::Gop(Some(120))];

    pub(super) fn gop_worker(name: &str) -> Result<(), String> {
        let trial = GOP_TRIALS
            .into_iter()
            .find(|trial| trial.name() == name)
            .ok_or("unknown GOP trial")?;
        supervisor::check_worker_handoff(crate::cli::Mode::SyntheticStream)?;
        let recording = crate::windows_probe::benchmark(trial)?;
        let row = gop::summary(trial, &recording)?;
        writeln!(io::stdout().lock(), "{row}").map_err(|e| e.to_string())
    }

    pub(super) fn compare_gop() -> Result<(), String> {
        let mut encoder = None;
        for trial in GOP_TRIALS {
            let bytes = collect(trial).map_err(|e| format!("GOP {}: {e}", trial.name()))?;
            let row: serde_json::Value =
                serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            let id = row["encoder"].as_str().ok_or("missing hardware encoder")?;
            if encoder.get_or_insert_with(|| id.to_owned()).as_str() != id {
                return Err("GOP trials selected different hardware encoders".into());
            }
            writeln!(io::stdout().lock(), "{row}").map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub(super) fn collect(trial: Trial) -> Result<Vec<u8>, String> {
        let mut cmd = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
        let (flag, limit) = match trial {
            Trial::Dxgi(_) => (FLAG, MAX_CASE),
            Trial::MemoryCheck(_) => (FLAG, 1024),
            Trial::Gop(_) => (GOP_FLAG, 8192),
        };
        cmd.args([supervisor::WORKER_FLAG, flag, &trial.name()]);
        let (status, data, err) = supervisor::supervise(cmd, Duration::from_secs(45), limit)?;
        if !status.success() {
            return Err(format!(
                "{status}: {}",
                String::from_utf8_lossy(&err).trim()
            ));
        }
        Ok(data)
    }
}

#[cfg(any(test, all(windows, target_arch = "aarch64")))]
mod batch {
    use super::{MemoryReceipt, Trial};
    #[cfg(all(windows, target_arch = "aarch64"))]
    use crate::fixture::BenchmarkDir;
    use serde_json::{Value, json};
    use std::{io::Write, path::Path};

    #[cfg(not(all(windows, target_arch = "aarch64")))]
    use scratch::BenchmarkDir;

    // The portable test uses a fresh private scratch directory only.
    #[cfg(not(all(windows, target_arch = "aarch64")))]
    mod scratch {
        use std::{
            fs::{self, File},
            io::{self, Write},
            path::{Path, PathBuf},
        };
        pub(super) struct BenchmarkDir(PathBuf);
        impl BenchmarkDir {
            pub(super) fn create(dir: &Path) -> io::Result<Self> {
                fs::create_dir(dir)?;
                Ok(Self(dir.into()))
            }
            pub(super) fn create_file(&self, name: &str) -> io::Result<File> {
                File::create_new(self.0.join(name))
            }
            pub(super) fn publish(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
                self.create_file(name)?.write_all(bytes)
            }
        }
    }
    use union_core::codec_bench::{Case, FPS, FRAMES, HEIGHT, Recording, WIDTH, matrix};

    fn publish(dir: &BenchmarkDir, case: Case, bytes: &[u8]) -> Result<Value, String> {
        let data = Recording::parse(bytes, case)?;
        let name = format!("{}.ucb", case.name());
        dir.publish(&name, bytes).map_err(|e| e.to_string())?;
        let total: usize = data.frames.iter().map(|f| f.data.len()).sum();
        let mut delays: Vec<_> = data.frames.iter().map(|f| f.encode_us).collect();
        delays.sort_unstable();
        Ok(
            json!({"case":case.name(),"file":name,"encoder":data.encoder,"payload_bytes":total,
            "frames":data.frames.len(),"encode_p95_us":delays[(FRAMES*95).div_ceil(100)-1],
            "max_picture_bytes":data.frames.iter().map(|s|s.data.len()).max()}),
        )
    }

    pub(super) fn run(
        dir: &Path,
        mut collect: impl FnMut(Trial) -> Result<Vec<u8>, String>,
    ) -> Result<(), String> {
        let dir = BenchmarkDir::create(dir)
            .map_err(|e| format!("choose a new local results directory: {e}"))?;
        let mut results = dir
            .create_file("windows.jsonl")
            .map_err(|e| e.to_string())?;
        let mut failed = 0;
        for case in matrix() {
            eprintln!(
                "{}: {WIDTH}x{HEIGHT} at {FPS} Hz, synthetic input only",
                case.name()
            );
            let mut row = collect(Trial::Dxgi(case))
                .and_then(|bytes| publish(&dir, case, &bytes))
                .unwrap_or_else(|err| {
                    failed += 1;
                    json!({"case":case.name(),"error":err})
                });
            if let Some(control) = Trial::control(case) {
                // Never let a single memory sample rescue or invalidate a
                // DXGI trial. Both attempts use separate bounded workers.
                row["system_memory_check"] = match collect(control).and_then(|bytes| {
                    let receipt: MemoryReceipt =
                        serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
                    super::sample_size(receipt.output_bytes, union_core::codec_bench::MAX_FRAME)?;
                    Ok(receipt)
                }) {
                    Ok(receipt) => json!(receipt),
                    Err(e) => json!({"error":e}),
                };
            }
            writeln!(results, "{row}").map_err(|e| e.to_string())?;
            println!("{row}");
        }
        results.sync_all().map_err(|e| e.to_string())?;
        if failed != 0 {
            return Err(format!(
                "{failed} case(s) failed. Keep windows.jsonl and the successful recordings."
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Codec, Trial, batch};
    #[test]
    fn empty_and_oversized_output_are_distinct_failures() {
        assert!(super::sample_size(0, 99).unwrap_err().contains("zero-byte"));
        assert!(
            super::sample_size(100, 99)
                .unwrap_err()
                .contains("100 bytes")
        );
        assert!(super::sample_size(union_core::codec_bench::MAX_FRAME + 1, usize::MAX).is_err());
        assert!(super::sample_size(99, 99).is_ok());
    }

    #[test]
    fn memory_check_rejects_padding_and_conflicting_byte_counts_before_submission() {
        for stride in [2496, 4992] {
            let bytes = stride * 1664 * 3 / 2;
            for len in [None, Some(bytes)] {
                assert!(super::check_packed_layout(stride, len, stride, bytes).is_ok());
                assert!(super::check_packed_layout(stride + 64, len, stride, bytes).is_err());
            }
            for bad in [0, bytes - 1, bytes + 1] {
                assert!(super::check_packed_layout(stride, Some(bad), stride, bytes).is_err());
            }
        }
    }

    #[test]
    fn memory_check_preserves_video_range_and_interleaved_uv() {
        let mut packed = vec![16, 235, 32, 180, 128, 240];
        super::expand_p010(&mut packed);
        assert_eq!(packed, [0, 16, 0, 235, 0, 32, 0, 180, 0, 128, 0, 240]);
    }
    use union_core::codec_bench::{Encoded, FRAMES, Frame};
    #[test]
    fn a_bad_driver_or_partial_result_cannot_hide_later_trials_or_replace_existing_work() {
        let dir = std::env::temp_dir().join(format!("union-cases-{}", std::process::id()));
        let encoded = Encoded {
            encoder: "test".into(),
            header: vec![],
            frames: (0..FRAMES)
                .map(|_| Frame {
                    data: vec![2],
                    prepare_us: 1,
                    encode_us: 3000,
                })
                .collect(),
        };
        let result = batch::run(&dir, |trial| {
            let case = trial.case();
            if matches!(trial, Trial::MemoryCheck(_)) {
                assert_eq!(case.mbps, 16);
                assert_ne!(case.codec, Codec::H264);
                return Ok(br#"{"encoder":"test","output_bytes":412}"#.to_vec());
            }
            if case.mbps == 12 {
                return Err("unsupported".into());
            }
            if case.mbps == 16 {
                return Ok(vec![1]);
            }
            let mut bytes = Vec::new();
            encoded.emit(case, |chunk| {
                bytes.extend_from_slice(chunk);
                Ok(())
            })?;
            Ok(bytes)
        });
        assert!(result.is_err());
        assert!(batch::run(&dir, |_| panic!("must refuse existing directory")).is_err());
        let rows = std::fs::read_to_string(dir.join("windows.jsonl")).unwrap();
        assert_eq!(rows.lines().count(), 9);
        let rows: Vec<serde_json::Value> = rows
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let controls: Vec<_> = rows
            .iter()
            .filter(|r| r.get("system_memory_check").is_some())
            .collect();
        assert_eq!(controls.len(), 2);
        for row in controls {
            assert_eq!(row["system_memory_check"]["output_bytes"], 412);
            assert!(row.get("error").is_some() && row.get("file").is_none());
        }
        for codec in ["h264", "hevc", "hevc-main10"] {
            for rate in [12, 16, 24] {
                assert_eq!(dir.join(format!("{codec}-{rate}.ucb")).exists(), rate == 24);
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
