//! Each driver trial has its own process and deadline. No work on the live
//! capture, transport, input, clipboard or identity paths.
use std::process::ExitCode;

pub(super) const FLAG: &str = "--codec-benchmark";

#[cfg(not(all(windows, target_arch = "aarch64")))]
pub(super) fn run(_: &[String]) -> ExitCode {
    eprintln!("--codec-benchmark requires native Windows ARM64");
    ExitCode::from(2)
}

#[cfg(all(windows, target_arch = "aarch64"))]
pub(super) fn run(args: &[String]) -> ExitCode {
    let result = match args {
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
    use super::FLAG;
    use crate::supervisor;
    use std::{
        io::{self, Write},
        process::Command,
        time::Duration,
    };
    use union_core::codec_bench::{Case, MAX_CASE, matrix};

    pub(super) fn worker(name: &str) -> Result<(), String> {
        let case = matrix()
            .find(|c| c.name() == name)
            .ok_or("unknown benchmark case")?;
        supervisor::check_worker_handoff(crate::cli::Mode::SyntheticStream)?;
        let recording = crate::windows_probe::benchmark(case.codec, case.mbps)?;
        let mut pipe = io::BufWriter::new(io::stdout().lock());
        recording.emit(case, |bytes| {
            pipe.write_all(bytes).map_err(|_| "benchmark pipe closed")
        })?;
        pipe.flush().map_err(|e| e.to_string())
    }

    pub(super) fn collect(case: Case) -> Result<Vec<u8>, String> {
        let mut cmd = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
        cmd.args([supervisor::WORKER_FLAG, FLAG, &case.name()]);
        let (status, data, err) = supervisor::supervise(cmd, Duration::from_secs(45), MAX_CASE)?;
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
        mut collect: impl FnMut(Case) -> Result<Vec<u8>, String>,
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
            let row = collect(case)
                .and_then(|bytes| publish(&dir, case, &bytes))
                .unwrap_or_else(|err| {
                    failed += 1;
                    json!({"case":case.name(),"error":err})
                });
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
    use super::batch;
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
        let result = batch::run(&dir, |case| {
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
        for codec in ["h264", "hevc", "hevc-main10"] {
            for rate in [12, 16, 24] {
                assert_eq!(dir.join(format!("{codec}-{rate}.ucb")).exists(), rate == 24);
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
