use std::io::Read;
use std::path::PathBuf;
use union_client_macos::h264::{MAX_FILE, access_units};
#[cfg(target_os = "macos")]
mod native;

struct Options {
    fixture: PathBuf,
    seconds: u32,
    headless: bool,
    json: bool,
    source: String,
}
fn options() -> Result<Options, String> {
    let mut args = std::env::args_os().skip(1);
    let mut fixture = None;
    let mut seconds = 3;
    let mut headless = false;
    let mut json = false;
    let mut source = "UNSPECIFIED".to_owned();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--probe-decode") if fixture.is_none() => fixture = Some(PathBuf::from(args.next().ok_or("missing fixture path")?)),
            Some("--seconds") => { seconds = args.next().and_then(|s| s.to_str().and_then(|s| s.parse().ok())).ok_or("invalid seconds")?; }
            Some("--headless") => headless = true,
            Some("--json") => json = true,
            Some("--source") => {
                source = args.next().and_then(|s| s.into_string().ok()).ok_or("missing source label")?;
                if !["UNSPECIFIED", "LOCAL_MAC_SYNTHETIC", "WINDOWS_HOST_FIXTURE"].contains(&source.as_str()) { return Err("unsupported source label".into()); }
            }
            Some("--help") | Some("-h") => return Err("usage: union-client-macos --probe-decode <AnnexB.h264> [--seconds 1..30] [--headless] [--json] [--source LOCAL_MAC_SYNTHETIC|WINDOWS_HOST_FIXTURE|UNSPECIFIED]; fixed 30fps; progressive 8-bit 4:2:0; no B pictures".into()),
            _ => return Err("unknown or duplicate argument".into()),
        }
    }
    if !(1..=30).contains(&seconds) {
        return Err("seconds must be 1..30".into());
    }
    Ok(Options {
        fixture: fixture.ok_or("--probe-decode is required")?,
        seconds,
        headless,
        json,
        source,
    })
}
fn quote(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < ' ' => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
fn run(o: &Options) -> Result<String, String> {
    if !std::fs::symlink_metadata(&o.fixture)
        .map_err(|e| format!("fixture metadata: {e}"))?
        .is_file()
    {
        return Err("fixture must be a regular, non-symlink file".into());
    }
    let mut open = std::fs::OpenOptions::new();
    open.read(true);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // SDK sys/fcntl.h: O_NONBLOCK=4, O_NOFOLLOW=0x100. Avoid a blocking
        // FIFO/symlink substitution between the metadata check and open.
        open.custom_flags(0x0000_0004 | 0x0000_0100);
    }
    let file = open
        .open(&o.fixture)
        .map_err(|e| format!("fixture open: {e}"))?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("fixture must be a regular file".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("fixture read: {e}"))?;
    let units = access_units(&bytes)?;
    #[cfg(not(target_os = "macos"))]
    {
        let _ = units;
        Err("native acceptance requires macOS 14.4 or newer".into())
    }
    #[cfg(target_os = "macos")]
    {
        let r = native::run(&units, o.seconds, o.headless)?;
        let first = &units[0].parameters;
        Ok(format!(
            concat!(
                "{{\"ok\":true,\"source\":{},\"fixture\":{},\"fixture_bytes\":{},\"mode\":{},\"seconds\":{},\"fps\":30,\"input_access_units\":{},\"width\":{},\"height\":{},",
                "\"hardware_required\":true,\"hardware_verified\":{},\"submitted\":{},\"decoded\":{},\"callbacks\":{},\"asynchronous_callbacks\":{},\"enqueued\":{},",
                "\"renderer_backpressure\":{},\"renderer_status\":{},\"renderer_consumed_frames\":null,\"displayed_image_observations\":{},\"photons_verified\":false,",
                "\"sessions\":{},\"retained_images\":{},\"released_images\":{},\"callback_errors\":{},\"callback_panics\":{},\"queue_overflow\":{},\"callback_after_shutdown\":{},\"shutdown_errors\":{},\"shutdown_quiescent\":{},",
                "\"bindings\":\"OFFLINE_SDK_BRIDGE_NOT_OBJC2\",\"windows_interoperability_verified\":false}}"
            ),
            quote(&o.source),
            quote(&o.fixture.to_string_lossy()),
            bytes.len(),
            quote(if o.headless { "headless" } else { "own_window" }),
            o.seconds,
            units.len(),
            first.width,
            first.height,
            r.hardware_verified,
            r.submitted,
            r.decoded,
            r.callbacks,
            r.asynchronous_callbacks,
            r.enqueued,
            r.renderer_backpressure,
            r.renderer_status,
            r.displayed_image_observations,
            r.sessions,
            r.retained,
            r.released,
            r.callback_errors,
            r.callback_panics,
            r.queue_overflow,
            r.callback_after_shutdown,
            r.shutdown_errors,
            r.shutdown_quiescent
        ))
    }
}
fn main() -> std::process::ExitCode {
    let json_requested = std::env::args_os().any(|a| a == "--json");
    let result = options().and_then(|o| {
        let output = run(&o)?;
        if o.json {
            println!("{output}");
        } else {
            println!("Union native probe result (enqueued is not proof of photons):\n{output}");
        }
        Ok(())
    });
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            if json_requested {
                println!(
                    "{{\"ok\":false,\"error\":{},\"software_fallback\":false}}",
                    quote(&error)
                );
            } else {
                eprintln!("{error}");
            }
            std::process::ExitCode::FAILURE
        }
    }
}
#[cfg(test)]
mod tests {
    #[test]
    fn error_strings_are_validly_json_escaped() {
        assert_eq!(super::quote("a\n\"\\\u{1}"), "\"a\\n\\\"\\\\\\u0001\"");
    }
}
