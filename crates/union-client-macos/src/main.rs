use std::{
    ffi::{OsStr, OsString},
    io::Read,
    net::{Ipv4Addr, SocketAddrV4},
    path::{Path, PathBuf},
    process::ExitCode,
};
use union_client_macos::h264::MAX_FILE;
#[cfg(target_os = "macos")]
use union_client_macos::native;
use union_core::{clipboard::Directions, geometry::ScreenHalf};
#[cfg(target_os = "macos")]
mod audio;
#[cfg(target_os = "macos")]
mod connect_view;
#[cfg(target_os = "macos")]
mod focus_probe;
#[cfg(target_os = "macos")]
mod loopback;
#[cfg(target_os = "macos")]
mod window_probe;

struct Options {
    fixture: PathBuf,
    seconds: u32,
    headless: bool,
    json: bool,
    source: String,
}
enum Mode {
    Decode(Options),
    StreamLoopback,
    StreamWindow { json: bool },
    InputWindow,
    FocusWindow { hover: bool },
    ConnectView(ViewOptions),
    PairExport(PathBuf),
    ShiftTap(TapOptions),
    PrepareTap(PathBuf),
}

const STREAM_WINDOW: &str = "--probe-stream-window";
const INPUT_WINDOW: &str = "--probe-input-window";
const FOCUS_WINDOW: &str = "--probe-focus-window";
const FOCUS_USAGE: &str = "union-client-macos --probe-focus-window [--hover]";
const CONNECT_VIEW: &str = "--connect-view";
const CONNECT_CONTROL: &str = "--connect-control";
const PAIR_EXPORT: &str = "--pair-export";
const SHIFT_TAP: &str = "--connect-isolated-shift-tap";
const SHIFT_TAP_BUTTON: &str = "--connect-isolated-shift-tap-button";
const PREPARE_TAP: &str = "--prepare-isolated-shift-tap-identity";
const TAP_USAGE: &str = "union-client-macos --connect-isolated-shift-tap <MAC_IPV4:PORT> <GUEST_IPV4:PORT> <HOST_PUBLIC_CERT> <HOST_SHA256>";
const VIEW_USAGE: &str = "union-client-macos --connect-view <LOCAL_IPV4> <HOST_IPV4:PORT> <HOST_PUBLIC_CERT> <HOST_SHA256> [--placement left-half|right-half] [--json]";
const CONTROL_USAGE: &str = "union-client-macos --connect-control <LOCAL_IPV4> <HOST_IPV4:PORT> <HOST_PUBLIC_CERT> <HOST_SHA256> [--placement left-half|right-half] [--clipboard to-mac|to-windows|both] [--file-clipboard to-mac|to-windows|both] [--image-clipboard to-mac|to-windows|both] [--playback-audio [--audio-volume 0..100] [--audio-muted]] [--json]";
const EXPORT_USAGE: &str = "union-client-macos --pair-export <NEW_PUBLIC_CERT>";

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConnectMode {
    View,
    Control,
}

struct ViewOptions {
    mode: ConnectMode,
    local: Ipv4Addr,
    host: SocketAddrV4,
    cert: PathBuf,
    pin: String,
    placement: ScreenHalf,
    clipboard: Directions,
    files: Directions,
    images: Directions,
    playback: Option<(u8, bool)>,
    json: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TapSource {
    Physical,
    Button,
}

struct TapOptions {
    source: TapSource,
    local: SocketAddrV4,
    host: SocketAddrV4,
    cert: PathBuf,
    pin: String,
}

fn tap_options(args: &[OsString], source: TapSource) -> Result<TapOptions, String> {
    let usage = || {
        if source == TapSource::Button {
            TAP_USAGE.replace(SHIFT_TAP, SHIFT_TAP_BUTTON)
        } else {
            TAP_USAGE.to_owned()
        }
    };
    let [local, host, cert, pin] = args else {
        return Err(format!("usage: {}", usage()));
    };
    let socket = |arg: &OsStr| {
        arg.to_str()
            .and_then(|s| s.parse::<SocketAddrV4>().ok())
            .filter(|s| s.ip().is_private() && s.port() != 0)
            .ok_or("expected explicit private IPv4:nonzero-port")
    };
    let local = socket(local)?;
    let host = socket(host)?;
    if local.ip() == host.ip() || !is_path_arg(cert) {
        return Err(format!("usage: {}", usage()));
    }
    let pin = pin
        .to_str()
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("HOST_SHA256 must be exactly 64 hexadecimal digits")?;
    Ok(TapOptions {
        source,
        local,
        host,
        cert: cert.into(),
        pin: pin.into(),
    })
}

fn is_path_arg(value: &OsStr) -> bool {
    !value.is_empty() && !value.as_encoded_bytes().starts_with(b"-")
}

fn view_options(args: &[OsString], mode: ConnectMode) -> Result<ViewOptions, String> {
    let usage = match mode {
        ConnectMode::View => VIEW_USAGE,
        ConnectMode::Control => CONTROL_USAGE,
    };
    let [local, host, cert, pin, flags @ ..] = args else {
        return Err(format!("usage: {usage}"));
    };
    let mut flags = flags.iter();
    let mut placement = None;
    let mut clipboard = Directions::default();
    let mut files = Directions::default();
    let mut images = Directions::default();
    let mut playback = false;
    let mut volume = None;
    let mut mute = false;
    let mut json = false;
    while let Some(flag) = flags.next() {
        match flag.to_str() {
            Some("--json") if !json => json = true,
            Some("--clipboard") if mode == ConnectMode::Control && !clipboard.enabled() => {
                clipboard = flags
                    .next()
                    .and_then(|v| Directions::parse(v.to_str()?, false))
                    .ok_or("--clipboard requires to-mac, to-windows or both")?;
            }
            Some("--file-clipboard") if mode == ConnectMode::Control && !files.enabled() => {
                files = flags
                    .next()
                    .and_then(|v| Directions::parse(v.to_str()?, false))
                    .ok_or("--file-clipboard requires to-mac, to-windows or both")?;
            }
            Some("--image-clipboard") if mode == ConnectMode::Control && !images.enabled() => {
                images = flags
                    .next()
                    .and_then(|v| Directions::parse(v.to_str()?, false))
                    .ok_or("--image-clipboard requires to-mac, to-windows or both")?;
            }
            Some("--playback-audio") if mode == ConnectMode::Control && !playback => {
                playback = true
            }
            Some("--audio-volume") if mode == ConnectMode::Control && volume.is_none() => {
                volume = Some(
                    flags
                        .next()
                        .and_then(|v| v.to_str()?.parse::<u8>().ok())
                        .filter(|&v| v <= 100)
                        .ok_or("--audio-volume requires 0 through 100")?,
                );
            }
            Some("--audio-muted") if mode == ConnectMode::Control && !mute => mute = true,
            Some("--placement") if placement.is_none() => {
                placement = Some(match flags.next().and_then(|v| v.to_str()) {
                    Some("left-half") => ScreenHalf::Left,
                    Some("right-half") => ScreenHalf::Right,
                    _ => return Err("--placement requires left-half or right-half".into()),
                });
            }
            _ => return Err(format!("usage: {usage}")),
        }
    }
    let local = local
        .to_str()
        .and_then(|s| s.parse::<Ipv4Addr>().ok())
        .filter(Ipv4Addr::is_private)
        .ok_or("LOCAL_IPV4 must be an explicit private IPv4 address")?;
    let host = host
        .to_str()
        .and_then(|s| s.parse::<SocketAddrV4>().ok())
        .filter(|addr| addr.ip().is_private() && addr.port() != 0)
        .ok_or("HOST_IPV4:PORT must be an explicit private IPv4 address and nonzero port")?;
    if *host.ip() == local {
        return Err("LOCAL_IPV4 and HOST_IPV4 must be distinct".into());
    }
    if !is_path_arg(cert) {
        return Err("HOST_PUBLIC_CERT must be a path, not an option".into());
    }
    // Keep argument validation independent of the macOS-only net dependency;
    // the native path constructs the actual Fingerprint before any I/O.
    let pin = pin
        .to_str()
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("HOST_SHA256 must be exactly 64 hexadecimal digits")?;
    if !playback && (volume.is_some() || mute) {
        return Err("volume and mute require --playback-audio".into());
    }
    Ok(ViewOptions {
        mode,
        local,
        host,
        cert: cert.into(),
        pin: pin.into(),
        placement: placement.unwrap_or_default(),
        clipboard,
        files,
        images,
        playback: playback.then_some((volume.unwrap_or(100), mute)),
        json,
    })
}

fn mode(args: &[OsString]) -> Result<Mode, String> {
    if args.iter().any(|a| a == INPUT_WINDOW) {
        return match args {
            [_] => Ok(Mode::InputWindow),
            _ => Err("usage: union-client-macos --probe-input-window".into()),
        };
    }
    if let Some((first, rest)) = args.split_first() {
        if first == FOCUS_WINDOW {
            return match rest {
                [] => Ok(Mode::FocusWindow { hover: false }),
                [flag] if flag == "--hover" => Ok(Mode::FocusWindow { hover: true }),
                _ => Err(format!("usage: {FOCUS_USAGE}")),
            };
        }
        if rest.iter().any(|arg| arg == FOCUS_WINDOW) {
            return Err(format!("usage: {FOCUS_USAGE}"));
        }
        if first == CONNECT_VIEW {
            return view_options(rest, ConnectMode::View).map(Mode::ConnectView);
        }
        if first == CONNECT_CONTROL {
            return view_options(rest, ConnectMode::Control).map(Mode::ConnectView);
        }
        if first == SHIFT_TAP {
            return tap_options(rest, TapSource::Physical).map(Mode::ShiftTap);
        }
        if first == SHIFT_TAP_BUTTON {
            return tap_options(rest, TapSource::Button).map(Mode::ShiftTap);
        }
        if first == PREPARE_TAP {
            return match rest {
                [path] if is_path_arg(path) => Ok(Mode::PrepareTap(path.into())),
                _ => Err(
                    "expected --prepare-isolated-shift-tap-identity <NEW_PUBLIC_CERT> only".into(),
                ),
            };
        }
        if first == PAIR_EXPORT {
            return match rest {
                [path] if is_path_arg(path) => Ok(Mode::PairExport(path.into())),
                _ => Err(format!("usage: {EXPORT_USAGE}")),
            };
        }
    }
    if let Some((first, rest)) = args.split_first()
        && first == "--probe-stream-loopback"
    {
        return match rest {
            [] => Ok(Mode::StreamLoopback),
            [flag] if flag == "--json" => Ok(Mode::StreamLoopback),
            _ => Err("usage: union-client-macos --probe-stream-loopback [--json]".into()),
        };
    }
    if let Some((first, rest)) = args.split_first()
        && first == STREAM_WINDOW
    {
        return match rest {
            [] => Ok(Mode::StreamWindow { json: false }),
            [flag] if flag == "--json" => Ok(Mode::StreamWindow { json: true }),
            _ => Err("usage: union-client-macos --probe-stream-window [--json]".into()),
        };
    }
    options(args.iter().cloned()).map(Mode::Decode)
}

fn options(mut args: impl Iterator<Item = OsString>) -> Result<Options, String> {
    let mut fixture = None;
    let mut seconds = 3;
    let mut headless = false;
    let mut json = false;
    let mut source = "UNSPECIFIED".to_owned();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--probe-decode") if fixture.is_none() => {
                let path = args.next().ok_or("missing fixture path")?;
                if path == "--probe-decode"
                    || path == "--probe-stream-loopback"
                    || path == STREAM_WINDOW
                    || path == CONNECT_VIEW
                    || path == CONNECT_CONTROL
                    || path == PAIR_EXPORT
                    || path == SHIFT_TAP
                    || path == SHIFT_TAP_BUTTON
                    || path == PREPARE_TAP
                {
                    return Err("a probe mode cannot be used as a fixture path".into());
                }
                fixture = Some(PathBuf::from(path));
            }
            Some("--seconds") => {
                seconds = args
                    .next()
                    .and_then(|s| s.to_str().and_then(|s| s.parse().ok()))
                    .ok_or("invalid seconds")?;
            }
            Some("--headless") => headless = true,
            Some("--json") => json = true,
            Some("--source") => {
                source = args
                    .next()
                    .and_then(|s| s.into_string().ok())
                    .ok_or("missing source label")?;
                if !["UNSPECIFIED", "LOCAL_MAC_SYNTHETIC", "WINDOWS_HOST_FIXTURE"]
                    .contains(&source.as_str())
                {
                    return Err("unsupported source label".into());
                }
            }
            Some("--help") | Some("-h") => {
                return Err(format!(
                    "usage: union-client-macos --probe-decode <AnnexB.h264> [--seconds 1..30] [--headless] [--json] [--source LOCAL_MAC_SYNTHETIC|WINDOWS_HOST_FIXTURE|UNSPECIFIED]; fixed 30fps; progressive 8-bit 4:2:0; no B pictures\n  or: union-client-macos --probe-stream-loopback [--json] (known synthetic fixture, headless, from repo root)\n  or: union-client-macos --probe-stream-window [--json] (opens a window for the same pinned fixture, from repo root)\n  or: {FOCUS_USAGE}\n  or: {VIEW_USAGE}\n  or: {CONTROL_USAGE}\n  or: {EXPORT_USAGE}\n  or: {TAP_USAGE}\n  or: union-client-macos {PREPARE_TAP} <NEW_PUBLIC_CERT>"
                ));
            }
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
fn read_fixture(path: &Path, max_bytes: usize) -> Result<Vec<u8>, String> {
    if !std::fs::symlink_metadata(path)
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
    let file = open.open(path).map_err(|e| format!("fixture open: {e}"))?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("fixture must be a regular file".into());
    }
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("fixture read: {e}"))?;
    if bytes.len() > max_bytes {
        return Err("oversized fixture".into());
    }
    Ok(bytes)
}
fn run(o: &Options) -> Result<String, String> {
    let bytes = read_fixture(&o.fixture, MAX_FILE)?;
    #[cfg(not(target_os = "macos"))]
    {
        union_client_macos::h264::access_units(&bytes)?;
        Err("native acceptance requires macOS 14.4 or newer".into())
    }
    #[cfg(target_os = "macos")]
    {
        let r = native::run_fixture_probe(&bytes, o.seconds, o.headless)?;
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
            r.input_access_units,
            r.width,
            r.height,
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
fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let json_requested = args.iter().any(|a| a == "--json");
    let result = mode(&args).and_then(|mode| match mode {
        Mode::StreamLoopback => {
            #[cfg(target_os = "macos")]
            {
                loopback::run().map(|output| {
                    println!("{output}");
                    ExitCode::SUCCESS
                })
            }
            #[cfg(not(target_os = "macos"))]
            {
                Err("native acceptance requires macOS 14.4 or newer".into())
            }
        }
        Mode::StreamWindow { json } => run_stream_window(json).map(|()| ExitCode::SUCCESS),
        Mode::InputWindow => {
            #[cfg(target_os = "macos")]
            {
                window_probe::run_input().map(|output| {
                    println!("{output}");
                    ExitCode::SUCCESS
                })
            }
            #[cfg(not(target_os = "macos"))]
            {
                Err("native input lab requires macOS 14.4 or newer".into())
            }
        }
        Mode::FocusWindow { hover } => run_focus_window(hover).map(|()| ExitCode::SUCCESS),
        Mode::ConnectView(o) => run_connect_view(o),
        Mode::PairExport(path) => run_pair_export(&path).map(|()| ExitCode::SUCCESS),
        Mode::ShiftTap(tap) => run_shift_tap(tap).map(|()| ExitCode::SUCCESS),
        Mode::PrepareTap(path) => prepare_shift_tap(&path).map(|()| ExitCode::SUCCESS),
        Mode::Decode(o) => {
            let output = run(&o)?;
            if o.json {
                println!("{output}");
            } else {
                println!("Union native probe result (enqueued is not proof of photons):\n{output}");
            }
            Ok(ExitCode::SUCCESS)
        }
    });
    match result {
        Ok(exit) => exit,
        Err(error) => {
            if json_requested {
                let mode = if args.first().is_some_and(|arg| arg == CONNECT_CONTROL) {
                    "\"mode\":\"connect_control\","
                } else {
                    ""
                };
                println!(
                    "{{\"ok\":false,{mode}\"error\":{},\"software_fallback\":false}}",
                    quote(&error)
                );
            } else {
                eprintln!("{error}");
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "macos")]
fn run_stream_window(json: bool) -> Result<(), String> {
    let output = window_probe::run()?;
    if !json {
        println!(
            "Union typed loopback (renderer observations are not proof of distinct displayed frames):"
        );
    }
    println!("{output}");
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn run_stream_window(_: bool) -> Result<(), String> {
    Err("native acceptance requires macOS 14.4 or newer".into())
}

#[cfg(target_os = "macos")]
fn run_focus_window(hover: bool) -> Result<(), String> {
    focus_probe::run(hover)
}

#[cfg(not(target_os = "macos"))]
fn run_focus_window(_: bool) -> Result<(), String> {
    Err("native focus probe requires macOS 14.4 or newer".into())
}

#[cfg(target_os = "macos")]
fn run_connect_view(view: ViewOptions) -> Result<ExitCode, String> {
    connect_view::run(view)
}

#[cfg(not(target_os = "macos"))]
fn run_connect_view(view: ViewOptions) -> Result<ExitCode, String> {
    let _ = (
        view.mode,
        view.local,
        view.host,
        view.cert,
        view.pin,
        view.placement,
        view.clipboard,
        view.files,
        view.images,
        view.playback,
        view.json,
    );
    Err("native viewing requires macOS 14.4 or newer".into())
}

#[cfg(target_os = "macos")]
fn run_pair_export(path: &Path) -> Result<(), String> {
    connect_view::pair_export(path)
}

#[cfg(not(target_os = "macos"))]
fn run_pair_export(_: &Path) -> Result<(), String> {
    Err("Mac identity export requires macOS".into())
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn run_shift_tap(tap: TapOptions) -> Result<(), String> {
    use union_net::{Role, ShiftTapIdentityStore, ShiftTapPair, view_only::load_peer};
    let pair = ShiftTapPair::new(tap.host, tap.local).map_err(|error| error.to_string())?;
    let pin = tap.pin.parse().map_err(|_| "invalid full host pin")?;
    let host = load_peer(Role::Host, &tap.cert, pin).map_err(|error| error.to_string())?;
    let local = ShiftTapIdentityStore::load(Role::Client).map_err(|error| error.to_string())?;
    let receipt = match tap.source {
        TapSource::Physical => {
            native::run_shift_tap(pair, &local, &host)?;
            "shift_tap"
        }
        TapSource::Button => {
            native::run_shift_tap_button(pair, &local, &host)?;
            "shift_tap_button"
        }
    };
    println!(
        "{receipt} down_locally_accepted=true normal_peer_close=true window_shutdown=true endpoint_idle=true guest_delivery=unverified_by_client"
    );
    Ok(())
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn run_shift_tap(tap: TapOptions) -> Result<(), String> {
    let _ = (tap.source, tap.local, tap.host, tap.cert, tap.pin);
    Err("isolated Shift tap requires native Apple Silicon macOS".into())
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn prepare_shift_tap(path: &Path) -> Result<(), String> {
    let pin = union_net::view_only::provision_shift_tap_identity(union_net::Role::Client, path)
        .map_err(|error| error.to_string())?;
    println!("shift_tap_mac_public_sha256={pin}");
    Ok(())
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn prepare_shift_tap(_: &Path) -> Result<(), String> {
    Err("isolated Shift tap requires native Apple Silicon macOS".into())
}

#[cfg(test)]
mod tests {
    use super::{CONNECT_CONTROL, CONNECT_VIEW, ConnectMode, Mode, ScreenHalf, mode, view_options};
    use std::{
        ffi::OsString,
        path::{Path, PathBuf},
    };

    fn parse(args: &[&str]) -> Result<Mode, String> {
        mode(&args.iter().map(OsString::from).collect::<Vec<_>>())
    }

    #[test]
    fn shift_tap_cli_requires_separate_strict_opt_in() {
        let pin = "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF";
        let mut args = vec![
            super::SHIFT_TAP,
            "192.168.3.2:4001",
            "192.168.3.3:4002",
            "guest.cert",
            pin,
        ];
        assert!(matches!(parse(&args), Ok(Mode::ShiftTap(_))));
        args.push("--json");
        assert!(parse(&args).is_err());
        assert!(parse(&["--probe-decode", super::SHIFT_TAP]).is_err());
        assert!(matches!(
            parse(&[super::PREPARE_TAP, "mac.cert"]),
            Ok(Mode::PrepareTap(_))
        ));
    }

    #[test]
    fn button_tap_cli_requires_its_own_exact_literal_and_pins() {
        let pin = "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF";
        let args = [
            "--connect-isolated-shift-tap-button",
            "192.168.3.2:4001",
            "192.168.3.3:4002",
            "guest.cert",
            pin,
        ];
        assert!(
            matches!(parse(&args), Ok(Mode::ShiftTap(_))),
            "the exact button opt-in must reach the isolated tap parser"
        );
        for i in 1..args.len() {
            let mut missing = args.to_vec();
            missing.remove(i);
            assert!(parse(&missing).is_err());
        }
        for (i, bad) in [
            (0, "--connect-isolated-shift-tap-button=1"),
            (1, "127.0.0.1:4001"),
            (2, "192.168.3.2:4002"),
            (3, "--connect-isolated-shift-tap"),
            (4, "AB"),
        ] {
            let mut invalid = args;
            invalid[i] = bad;
            assert!(parse(&invalid).is_err());
        }
        assert!(parse(&["--probe-decode", args[0]]).is_err());
        let mut mixed = args.to_vec();
        mixed.push("--connect-isolated-shift-tap");
        assert!(parse(&mixed).is_err());
    }

    #[test]
    fn tap_literals_select_distinct_sources_with_same_identity_pins() {
        let pin = "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF";
        for (literal, source) in [
            (super::SHIFT_TAP, super::TapSource::Physical),
            (super::SHIFT_TAP_BUTTON, super::TapSource::Button),
        ] {
            let Mode::ShiftTap(tap) = parse(&[
                literal,
                "192.168.3.2:4001",
                "192.168.3.3:4002",
                "guest.cert",
                pin,
            ])
            .unwrap() else {
                panic!("expected isolated tap")
            };
            assert_eq!(tap.source, source);
            assert_eq!(tap.local.to_string(), "192.168.3.2:4001");
            assert_eq!(tap.host.to_string(), "192.168.3.3:4002");
            assert_eq!(tap.cert, PathBuf::from("guest.cert"));
            assert_eq!(tap.pin, pin);
        }
    }

    #[test]
    fn connect_view_requires_exact_private_ipv4_pin_and_positionals() {
        let pin = "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF";
        let args = [
            "--connect-view",
            "192.168.1.7",
            "192.168.1.8:4433",
            "host.union-peer",
            pin,
        ];
        let Mode::ConnectView(view) = parse(&args).unwrap() else {
            panic!("expected connect-view")
        };
        assert_eq!(view.local.to_string(), args[1]);
        assert_eq!(view.host.to_string(), args[2]);
        assert_eq!(view.cert, PathBuf::from(args[3]));
        assert_eq!(view.pin, pin);
        assert_eq!(view.placement, ScreenHalf::Right);
        assert!(!view.json);
        let mut with_json = args.to_vec();
        with_json.push("--json");
        assert!(matches!(parse(&with_json), Ok(Mode::ConnectView(view)) if view.json));
        with_json.push("--json");
        assert!(parse(&with_json).is_err());
        for i in 1..args.len() {
            let mut missing = args.to_vec();
            missing.remove(i);
            assert!(parse(&missing).is_err(), "accepted {missing:?}");
        }
        for (i, invalid) in [
            (1, "0.0.0.0"),
            (1, "::1"),
            (1, "127.0.0.1"),
            (1, "192.168.1.7:1111"),
            (2, "192.168.1.8:0"),
            (2, "192.168.1.7:4433"),
            (2, "192.168.1.8"),
            (2, "[::1]:4433"),
            (2, "8.8.8.8:4433"),
            (3, "--json"),
            (3, ""),
            (4, &pin[..63]),
            (4, "z"),
        ] {
            let mut invalid_args = args;
            invalid_args[i] = invalid;
            assert!(parse(&invalid_args).is_err(), "accepted {invalid_args:?}");
        }
    }

    #[test]
    fn file_clipboard_consent_is_separate_directional_and_off_in_view() {
        let mut args: Vec<OsString> = ["10.1.2.3", "10.1.2.4:5", "peer.der", &"0".repeat(64)]
            .into_iter()
            .map(Into::into)
            .collect();
        assert!(
            !view_options(&args, ConnectMode::Control)
                .unwrap()
                .files
                .enabled()
        );
        args.extend(["--file-clipboard".into(), "to-windows".into()]);
        let control = view_options(&args, ConnectMode::Control).unwrap();
        assert!(control.files.send && !control.files.receive && !control.clipboard.enabled());
        assert!(view_options(&args, ConnectMode::View).is_err());
        args.extend(["--file-clipboard".into(), "both".into()]);
        assert!(view_options(&args, ConnectMode::Control).is_err());
    }

    #[test]
    fn playback_audio_consent_and_gain_are_control_only() {
        let mut args = vec![
            CONNECT_CONTROL,
            "192.168.1.7",
            "192.168.1.8:4433",
            "host.union-peer",
            "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF",
        ];
        assert!(matches!(parse(&args), Ok(Mode::ConnectView(view)) if view.playback.is_none()));
        args.extend(["--audio-volume", "42", "--audio-muted"]);
        assert!(parse(&args).is_err());
        args.push("--playback-audio");
        assert!(
            matches!(parse(&args), Ok(Mode::ConnectView(view)) if view.playback == Some((42, true)))
        );
        args[6] = "101";
        assert!(parse(&args).is_err());
        args[6] = "0";
        assert!(
            matches!(parse(&args), Ok(Mode::ConnectView(view)) if view.playback == Some((0, true)))
        );
        args[0] = CONNECT_VIEW;
        assert!(parse(&args).is_err());
    }

    #[test]
    fn mixed_clipboard_and_playback_flags_keep_independent_directions() {
        let args = [
            CONNECT_CONTROL,
            "10.1.2.3",
            "10.1.2.4:5",
            "peer.der",
            &"a".repeat(64),
            "--image-clipboard",
            "to-windows",
            "--playback-audio",
            "--clipboard",
            "to-mac",
            "--file-clipboard",
            "both",
            "--json",
        ];
        let Mode::ConnectView(view) = parse(&args).unwrap() else {
            panic!("expected control")
        };
        assert!(!view.clipboard.send && view.clipboard.receive);
        assert!(view.images.send && !view.images.receive);
        assert!(view.files.send && view.files.receive);
        assert_eq!(view.playback, Some((100, false)));
    }

    #[test]
    fn clipboard_consent_is_explicit_directional_and_control_only() {
        let mut args = vec![
            CONNECT_CONTROL,
            "192.168.1.7",
            "192.168.1.8:4433",
            "host.union-peer",
            "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF",
            "--placement",
            "right-half",
            "--clipboard",
            "both",
            "--json",
        ];
        for (name, send, receive) in [
            ("both", true, true),
            ("to-mac", false, true),
            ("to-windows", true, false),
        ] {
            args[8] = name;
            assert!(matches!(parse(&args), Ok(Mode::ConnectView(v))
                if v.json && v.clipboard.send == send && v.clipboard.receive == receive));
        }
        args[0] = CONNECT_VIEW;
        assert!(parse(&args).is_err());
        args[0] = CONNECT_CONTROL;
        for invalid in ["", "files", "bidirectional", "--json"] {
            args[8] = invalid;
            assert!(parse(&args).is_err());
        }
        args[8] = "to-mac";
        args.extend(["--clipboard", "to-windows"]);
        assert!(parse(&args).is_err());
    }

    #[test]
    fn image_clipboard_is_independent_directional_and_control_only() {
        let mut args = vec![
            CONNECT_CONTROL,
            "192.168.1.7",
            "192.168.1.8:4433",
            "host.union-peer",
            "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF",
            "--image-clipboard",
            "to-mac",
            "--json",
        ];
        assert!(matches!(parse(&args), Ok(Mode::ConnectView(v))
            if v.images.receive && !v.images.send && !v.clipboard.enabled()));
        args.extend(["--clipboard", "to-windows"]);
        assert!(matches!(parse(&args), Ok(Mode::ConnectView(v))
            if v.images.receive && !v.images.send && v.clipboard.send && !v.clipboard.receive));
        args[0] = CONNECT_VIEW;
        assert!(parse(&args).is_err());
        args[0] = CONNECT_CONTROL;
        args[6] = "png";
        assert!(parse(&args).is_err());
        args[6] = "both";
        args.extend(["--image-clipboard", "to-windows"]);
        assert!(parse(&args).is_err());
    }

    #[test]
    fn control_is_explicit_and_never_a_view_modifier_or_fixture() {
        let mut args = [
            "--connect-control",
            "192.168.1.7",
            "192.168.1.8:4433",
            "host.union-peer",
            "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF",
            "--json",
            "--placement",
            "left-half",
        ];
        assert!(matches!(parse(&args), Ok(Mode::ConnectView(v))
            if v.mode == ConnectMode::Control && v.json && v.placement == ScreenHalf::Left && !v.clipboard.enabled()));
        assert!(parse(&["--probe-decode", "--connect-control"]).is_err());
        assert!(parse(&["--pair-export", "--connect-control"]).is_err());
        args[0] = "--connect-view";
        assert!(matches!(parse(&args), Ok(Mode::ConnectView(v)) if v.mode == ConnectMode::View));
        args[5] = "--connect-control";
        assert!(parse(&args).is_err());
        args[0] = "--connect-control";
        args[5] = "--connect-view";
        assert!(parse(&args).is_err());
        args[5] = "--json";
        args[2] = "8.8.8.8:4433";
        assert!(parse(&args).is_err());
    }

    #[test]
    fn connect_view_accepts_left_or_right_half_with_optional_json() {
        let pin = "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF";
        let args = [
            "--connect-view",
            "192.168.1.7",
            "192.168.1.8:4433",
            "host.union-peer",
            pin,
        ];
        for (flags, half, json) in [
            (&["--placement", "left-half"][..], ScreenHalf::Left, false),
            (
                &["--placement", "right-half", "--json"][..],
                ScreenHalf::Right,
                true,
            ),
            (
                &["--json", "--placement", "left-half"][..],
                ScreenHalf::Left,
                true,
            ),
        ] {
            let mut invocation = args.to_vec();
            invocation.extend_from_slice(flags);
            assert!(
                matches!(parse(&invocation), Ok(Mode::ConnectView(view)) if view.json == json && view.placement == half),
                "wrong mode or options for {flags:?}"
            );
        }
    }

    #[test]
    fn connect_view_rejects_missing_unknown_or_duplicate_placement() {
        let pin = "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF";
        let args = [
            "--connect-view",
            "192.168.1.7",
            "192.168.1.8:4433",
            "host.union-peer",
            pin,
        ];
        for flags in [
            &["--placement"][..],
            &["--placement", "full-screen"],
            &["--placement", "--json"],
            &["--placement", "left-half", "--placement", "right-half"],
        ] {
            let mut invocation = args.to_vec();
            invocation.extend_from_slice(flags);
            assert!(parse(&invocation).is_err(), "accepted {flags:?}");
        }
        assert!(parse(&["--probe-stream-window", "--placement", "left-half"]).is_err());
    }

    #[test]
    fn pair_export_is_an_explicit_separate_mode() {
        assert!(
            matches!(parse(&["--pair-export", "new.union-peer"]), Ok(Mode::PairExport(path)) if path == Path::new("new.union-peer"))
        );
        for args in [
            &["--pair-export"][..],
            &["--pair-export", ""],
            &["--pair-export", "--connect-view"],
            &["--pair-export", "new.union-peer", "--json"],
            &["--probe-decode", "--pair-export"],
            &["--probe-decode", "--connect-view"],
        ] {
            assert!(parse(args).is_err(), "accepted {args:?}");
        }
    }

    #[test]
    fn mixed_or_misplaced_probe_modes_are_rejected_by_parser() {
        for args in [
            &["--probe-decode", "--probe-stream-loopback", "--json"][..],
            &["--probe-decode", "--probe-decode"],
            &["--probe-decode", "local.h264", "--probe-decode"],
            &["--probe-decode", "local.h264", "--probe-stream-loopback"],
            &["--probe-stream-loopback", "--probe-decode", "local.h264"],
            &["--probe-stream-loopback", "--probe-stream-loopback"],
            &["--json", "--probe-stream-loopback"],
            &["--probe-stream-loopback", "--json", "--json"],
            &["--probe-stream-loopback", "--headless"],
            &["--probe-stream-loopback", "local.h264"],
        ] {
            assert!(parse(args).is_err(), "accepted {args:?}");
        }
    }

    #[test]
    fn probe_modes_preserve_exact_stream_forms_and_legacy_decode_options() {
        for args in [
            &["--probe-stream-loopback"][..],
            &["--probe-stream-loopback", "--json"],
        ] {
            assert!(matches!(parse(args), Ok(Mode::StreamLoopback)));
        }
        let Mode::Decode(options) = parse(&[
            "--headless",
            "--probe-decode",
            "local.h264",
            "--json",
            "--seconds",
            "1",
            "--source",
            "WINDOWS_HOST_FIXTURE",
        ])
        .unwrap() else {
            panic!("expected the legacy decode mode");
        };
        assert_eq!(options.fixture, PathBuf::from("local.h264"));
        assert!(options.headless && options.json);
        assert_eq!(options.seconds, 1);
        assert_eq!(options.source, "WINDOWS_HOST_FIXTURE");
    }

    #[test]
    fn input_window_is_local_only_and_requires_its_exact_opt_in() {
        assert!(matches!(
            parse(&["--probe-input-window"]),
            Ok(Mode::InputWindow)
        ));
        for args in [
            &["--probe-input-window", "--connect-view"][..],
            &["--probe-input-window", "--peer", "10.0.0.1"],
            &["--probe-input-window", "fixture.h264"],
            &["--probe-stream-window", "--probe-input-window"],
            &["--probe-input-window", "--probe-input-window"],
            &["--json", "--probe-input-window"],
        ] {
            assert!(parse(args).is_err(), "accepted {args:?}");
        }
    }

    #[test]
    fn window_mode_is_exact_and_cannot_take_a_path_or_peer() {
        assert!(matches!(
            parse(&["--probe-stream-window"]),
            Ok(Mode::StreamWindow { json: false })
        ));
        assert!(matches!(
            parse(&["--probe-stream-window", "--json"]),
            Ok(Mode::StreamWindow { json: true })
        ));
        for args in [
            &["--probe-stream-window", "--json", "--json"][..],
            &["--probe-stream-window", "--headless"],
            &["--probe-stream-window", "--fixture", "local.h264"],
            &["--probe-stream-window", "local.h264"],
            &["--probe-stream-window", "--peer", "127.0.0.1"],
            &["--probe-stream-window", "--probe-decode", "local.h264"],
            &["--probe-stream-window", "--probe-stream-loopback"],
            &["--probe-stream-window", "--probe-stream-window"],
            &["--probe-stream-loopback", "--probe-stream-window"],
            &["--probe-decode", "--probe-stream-window"],
            &["--probe-decode", "local.h264", "--probe-stream-window"],
            &["--json", "--probe-stream-window"],
            &["--probe-stream-window=local.h264"],
        ] {
            assert!(parse(args).is_err(), "accepted {args:?}");
        }
    }

    #[test]
    fn focus_window_takes_only_its_exact_optional_hover_flag() {
        assert!(matches!(
            parse(&["--probe-focus-window"]),
            Ok(Mode::FocusWindow { hover: false })
        ));
        assert!(matches!(
            parse(&["--probe-focus-window", "--hover"]),
            Ok(Mode::FocusWindow { hover: true })
        ));
        for args in [
            &["--probe-focus-window", "--hover", "--hover"][..],
            &["--probe-focus-window", "--json"],
            &["--probe-focus-window", "127.0.0.1"],
            &["--probe-focus-window", "--placement", "right-half"],
            &["--probe-focus-window", "file"],
            &["--probe-focus-window", "--connect-view"],
            &["--probe-focus-window", "--probe-stream-window"],
            &["--probe-stream-loopback", "--probe-focus-window"],
            &["--pair-export", "--probe-focus-window"],
            &["--probe-decode", "--probe-focus-window"],
            &["--hover", "--probe-focus-window"],
            &["--probe-focus-window=--hover"],
        ] {
            assert!(parse(args).is_err(), "accepted {args:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn legacy_decode_fixture_path_preserves_non_utf8_bytes() {
        use std::os::unix::ffi::OsStringExt;
        let path = OsString::from_vec(b"local-\xff.h264".to_vec());
        let Mode::Decode(options) = mode(&["--probe-decode".into(), path.clone()]).unwrap() else {
            panic!("expected the legacy decode mode");
        };
        assert_eq!(options.fixture.into_os_string(), path);
    }

    #[test]
    fn error_strings_are_validly_json_escaped() {
        assert_eq!(super::quote("a\n\"\\\u{1}"), "\"a\\n\\\"\\\\\\u0001\"");
    }
}
