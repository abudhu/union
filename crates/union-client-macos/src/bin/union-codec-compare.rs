//! Offline comparison only. Does not open Union's viewer, transport or input.
#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
#[path = "bench/bitstream.rs"]
mod bitstream;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[path = "bench/decoder.rs"]
mod decoder;
#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
#[path = "bench/metrics.rs"]
mod metrics;

use std::process::ExitCode;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn compare(
    dir: &std::path::Path,
    case: union_core::codec_bench::Case,
) -> Result<serde_json::Value, String> {
    use std::{fs::File, io::Read};
    use union_core::codec_bench::{HEIGHT, MAX_CASE, MAX_FRAME, Recording, WIDTH, render};
    let path = dir.join(format!("{}.ucb", case.name()));
    let meta = path.symlink_metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > MAX_CASE as u64 {
        return Err("expected a bounded regular recording".into());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    File::open(path)
        .and_then(|file| file.take(MAX_CASE as u64 + 1).read_to_end(&mut bytes))
        .map_err(|e| e.to_string())?;
    let input = Recording::parse(&bytes, case)?;
    let mut stream = bitstream::Stream::new(case.codec, input.header)?;
    let mut au = Vec::with_capacity(input.frames[0].data.len().min(MAX_FRAME));
    let mut reference = vec![0; WIDTH * HEIGHT * 4];
    let mut luma = vec![0; WIDTH * HEIGHT];
    let mut timings = Vec::with_capacity(input.frames.len());
    let mut video = None;
    for (index, sample) in input.frames.iter().enumerate() {
        let key = stream
            .picture(sample.data, &mut au)
            .map_err(|e| format!("picture {index}: {e}"))?;
        let session = match video.as_mut() {
            Some(s) => s,
            None => video.insert(decoder::Decoder::new(case.codec, &stream.sets)?),
        };
        let decode = session
            .decode(index, &au, &mut luma)
            .map_err(|e| format!("decode {index}: {e}"))?;
        render(index, &mut reference);
        timings.push(metrics::Measurement::new(
            sample, decode, key, &reference, &luma,
        ));
    }
    video.ok_or("no pictures")?.finish()?;
    Ok(metrics::summary(case, input.encoder, &timings))
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() -> ExitCode {
    use serde_json::json;
    use std::io::Write;
    let mut args = std::env::args_os().skip(1);
    let Some(dir) = args
        .next()
        .map(std::path::PathBuf::from)
        .filter(|d| d.is_dir() && args.next().is_none())
    else {
        eprintln!("usage: union-codec-compare RESULTS_DIRECTORY");
        return ExitCode::from(2);
    };
    let mut ok = true;
    for case in union_core::codec_bench::matrix() {
        let row = compare(&dir, case).unwrap_or_else(|e| {
            ok = false;
            json!({"case":case.name(),"error":e})
        });
        if writeln!(std::io::stdout().lock(), "{row}").is_err() {
            return ExitCode::FAILURE;
        }
    }
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn main() -> ExitCode {
    eprintln!("Apple Silicon macOS required; no software fallback");
    ExitCode::from(2)
}
