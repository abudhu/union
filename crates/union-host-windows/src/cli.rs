use crate::fixture::FixturePath;
use serde::{Deserialize, Serialize};
use std::{
    net::{Ipv4Addr, SocketAddrV4},
    path::PathBuf,
};
use union_core::{clipboard::Directions, session::ViewRate, video::VideoCodec};
use union_net::{Fingerprint, ShiftTapPair};

pub const HELP: &str = "union-host --inventory-only [--json]
union-host --video-capabilities --json
union-host --codec-benchmark NEW_DIRECTORY
union-host --h264-gop-benchmark
union-host --probe [--seconds 10] [--monitor-index N] [--json]
union-host --synthetic-fixture <new-path.h264> --json
union-host --synthetic-stream --json
union-host --synthetic-video-loopback --json
union-host --pair-export <NEW_PUBLIC_CERT>
union-host --check-host-lock
union-host --check-host-desktop
union-host --serve-view <BIND_IPV4:PORT> <MAC_IPV4> <MAC_PUBLIC_CERT> <MAC_SHA256> --monitor-index N [--seconds 60] --json
union-host --serve-control <BIND_IPV4:PORT> <MAC_IPV4> <MAC_PUBLIC_CERT> <MAC_SHA256> --monitor-index N [--gpu-input [--codec h264|hevc] [--fps 30|60] [--mbps 8|12|16|24|40]] [--local-cursor] [--clipboard to-mac|to-windows|both] [--file-clipboard to-mac|to-windows|both] [--image-clipboard to-mac|to-windows|both] [--playback-audio] [--administrator-windows] [--seconds N|--until-disconnect] --json

No mode: no capture and exit 2. --probe explicitly consents to capture the
selected monitor (default: primary). Monitor indices are zero-based in the
EnumDisplayMonitors order reported by the probe. --probe and --serve-view:
1–60 seconds. --serve-control: 1–720 seconds, with 120 seconds for admission.
Both live modes default to 60 seconds; shorter runs are not full trials.
--gpu-input requires hardware D3D11 BGRA to NV12 conversion and DXGI encoder
input. No staging fallback; omit to use the measured CPU conversion path.
The capture ceiling defaults to 30 fps. --fps 60 requires --gpu-input.
--codec defaults to h264. HEVC Main requires GPU input and an updated Mac.
--mbps sets the encoder target (8 by default). Higher targets require GPU input.
--local-cursor leaves the pointer out of captured video. Use the matching Mac viewer.
--playback-audio permits Windows playback on the Mac only with Mac opt-in.
--clipboard permits new plain-text copies (up to 32 KiB UTF-8) in the named
directions for this control session only. Off by default. The paired Mac must
also opt in and may request only permitted directions.
--administrator-windows also controls windows that already run as administrator,
through the separately installed UnionConsent service. Off by default. It does
not answer permission prompts and needs UAC to dim the screen, as by default.
--image-clipboard independently permits new image copies in those directions.
It requires separate opt-in from the Mac. Not available in view-only mode.
--until-disconnect permits a single desktop session until the paired Mac
disconnects or you press Ctrl+C. It is not a timed trial or a background service.
--codec-benchmark writes nine independent synthetic hardware trials to a new
directory. No display capture, network session, pairing or input.
--h264-gop-benchmark compares H.264 keyframe intervals with synthetic
GPU input only. No display capture, files, network session or input control.
--video-capabilities --json inspects local video capabilities without capture,
input, network, or access to the paired identities.
No file transfer, desktop recording or software codec fallback.
One-frame hardware H.264 probe; native Windows execution NOT VERIFIED.
--probe --seconds bounds capture wait; encoder/drain has a further 5-second budget.
PROBE ONLY: captured BGRA pixels are CPU-read back and converted to NV12 in RAM.
--inventory-only initializes COM/MF and enumerates hardware H.264/NV12 MFTs,
without activating an encoder or capturing a desktop. --help does no probing.
--synthetic-fixture encodes only a built-in 1920x1080 SDR text card, never a
display or input file. Requires a new .h264 file on a fixed local drive and
exports only a single original Annex B sample with in-band SPS/PPS and IDR.
--synthetic-stream encodes three in-memory NV12 frames per generation, then
repeats once after retirement. No network, capture or media publication.
--synthetic-video-loopback sends one three-frame hardware generation through
locally paired QUIC with disposable in-memory certificates. No capture, file
output, credential-store access, decoder or presentation.
--pair-export explicitly prepares a local identity and exports only its public
certificate to a new file, printing the full SHA-256 pin. No capture or network.
--check-host-lock runs one Windows ARM64 localhost session without capture or
input. It takes no options. Use supervised local stdout; lock manually after
READY, then require the final JSON and exit status under an external deadline.
--serve-view sends the selected display to one explicitly pinned private IPv4
viewer. Requires a stored host identity and an active nonsensitive display
with changing content. Bounds capture separately from accept and cleanup.
--serve-control additionally authorizes that Mac to send keyboard and mouse
input to the active Windows desktop. Use only with a trusted --connect-control
viewer and a supervised, nonsensitive foreground app. --serve-view never accepts input.

--prepare-isolated-shift-tap-identity <NEW_PUBLIC_CERT> provisions only the dedicated tap role.
--serve-isolated-shift-tap <GUEST_IPV4:PORT> <MAC_IPV4:PORT> <MAC_PUBLIC_CERT> <MAC_SHA256>
Windows ARM64 only; one explicit, independently isolated clean interactive guest. One Left Shift
Down/Up insertion attempt in an owned recipient, no capture or general input. Never retry an uncertain trial.";
pub const EXPLICIT_MODE: &str = "explicit --probe or --inventory-only or --synthetic-fixture or --synthetic-stream or --synthetic-video-loopback or --serve-view or --serve-control or --pair-export or --check-host-lock or --check-host-desktop is required";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    InventoryOnly,
    Probe,
    SyntheticFixture,
    SyntheticStream,
    SyntheticVideoLoopback,
    ServeView,
    ServeControl,
}

impl Mode {
    pub fn live(self) -> bool {
        matches!(self, Self::ServeView | Self::ServeControl)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    View,
    Control,
}

impl Access {
    pub fn flag(self) -> &'static str {
        match self {
            Self::View => "--serve-view",
            Self::Control => "--serve-control",
        }
    }

    #[cfg(any(windows, test))]
    pub fn capabilities(self) -> u32 {
        use union_core::wire::{CAP_INPUT, CAP_VIDEO};
        match self {
            Self::View => CAP_VIDEO,
            Self::Control => CAP_VIDEO | CAP_INPUT,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Invocation {
    InventoryOnly,
    Probe(CaptureArgs),
    SyntheticFixture(FixturePath),
    SyntheticStream,
    SyntheticVideoLoopback,
    ServeView(ViewArgs),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CaptureArgs {
    pub seconds: u64,
    pub monitor_index: Option<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct Bitrate(u32);

impl Default for Bitrate {
    fn default() -> Self {
        Self::BASELINE
    }
}

impl Bitrate {
    pub const BASELINE: Self = Self(8);

    pub(crate) fn bits_per_second(self) -> u32 {
        self.0 * 1_000_000
    }
}

impl From<Bitrate> for u32 {
    fn from(value: Bitrate) -> Self {
        value.0
    }
}

impl TryFrom<u32> for Bitrate {
    type Error = &'static str;
    fn try_from(mbps: u32) -> Result<Self, Self::Error> {
        match mbps {
            8 | 12 | 16 | 24 | 40 => Ok(Self(mbps)),
            _ => Err("--mbps must be 8, 12, 16, 24 or 40"),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ViewArgs {
    pub access: Access,
    pub bind: SocketAddrV4,
    pub client_ip: Ipv4Addr,
    pub client_cert: PathBuf,
    pub client_pin: Fingerprint,
    pub monitor_index: usize,
    pub gpu_input: bool,
    pub codec: VideoCodec,
    pub rate: ViewRate,
    pub bitrate: Bitrate,
    pub local_cursor: bool,
    pub clipboard: Directions,
    pub administrator_windows: bool,
    pub files: Directions,
    pub images: Directions,
    pub playback_audio: bool,
    pub seconds: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Args {
    pub invocation: Invocation,
    pub json: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub struct TapArgs {
    pub pair: ShiftTapPair,
    pub cert: PathBuf,
    pub pin: Fingerprint,
}

#[derive(Debug, Eq, PartialEq)]
pub enum ParseResult {
    Help,
    PairExport(PathBuf),
    CheckHostLock,
    PrepareTap(PathBuf),
    ServeTap(TapArgs),
    CheckHostDesktop,
    Run(Args),
}

impl Args {
    pub fn mode(&self) -> Mode {
        match &self.invocation {
            Invocation::InventoryOnly => Mode::InventoryOnly,
            Invocation::Probe(_) => Mode::Probe,
            Invocation::SyntheticFixture(_) => Mode::SyntheticFixture,
            Invocation::SyntheticStream => Mode::SyntheticStream,
            Invocation::SyntheticVideoLoopback => Mode::SyntheticVideoLoopback,
            Invocation::ServeView(view) => match view.access {
                Access::View => Mode::ServeView,
                Access::Control => Mode::ServeControl,
            },
        }
    }

    pub fn parse(arguments: impl IntoIterator<Item = String>) -> Result<ParseResult, String> {
        let values: Vec<String> = arguments.into_iter().collect();
        if values == ["--help"] || values == ["-h"] {
            return Ok(ParseResult::Help);
        }
        if values.iter().any(|value| value == "--check-host-lock") {
            return if values == ["--check-host-lock"] {
                Ok(ParseResult::CheckHostLock)
            } else {
                Err("expected --check-host-lock as the sole argument".into())
            };
        }
        if values.iter().any(|value| value == "--check-host-desktop") {
            return if values == ["--check-host-desktop"] {
                Ok(ParseResult::CheckHostDesktop)
            } else {
                Err("expected --check-host-desktop as the sole argument".into())
            };
        }
        if let [flag, rest @ ..] = values.as_slice() {
            match flag.as_str() {
                "--prepare-isolated-shift-tap-identity" => {
                    let [path] = rest else {
                        return Err("expected one new public certificate path".into());
                    };
                    return Ok(ParseResult::PrepareTap(cert_path(path)?));
                }
                "--serve-isolated-shift-tap" => {
                    let [host, mac, cert, pin] = rest else {
                        return Err("expected exact guest and Mac sockets, public certificate and independent pin".into());
                    };
                    let host = host
                        .parse()
                        .map_err(|_| "expected explicit guest IPv4:port")?;
                    let mac = mac.parse().map_err(|_| "expected explicit Mac IPv4:port")?;
                    return Ok(ParseResult::ServeTap(TapArgs {
                        pair: ShiftTapPair::new(host, mac).map_err(|error| error.to_string())?,
                        cert: cert_path(cert)?,
                        pin: pin.parse().map_err(|_| "expected full Mac SHA-256 pin")?,
                    }));
                }
                _ => (),
            }
        }
        if values.first().is_some_and(|s| s == "--pair-export") {
            let [_, path] = values.as_slice() else {
                return Err("expected --pair-export <NEW_PUBLIC_CERT> only".into());
            };
            return Ok(ParseResult::PairExport(cert_path(path)?));
        }
        if let Some(access) = [Access::View, Access::Control]
            .into_iter()
            .find(|access| values.first().is_some_and(|s| s == access.flag()))
        {
            return Ok(ParseResult::Run(Self {
                invocation: Invocation::ServeView(ViewArgs::parse(access, &values[1..])?),
                json: true,
            }));
        }
        let mut iter = values.into_iter();
        let mut invocation = None;
        let mut seconds = None;
        let mut monitor_index = None;
        let mut json = false;
        while let Some(value) = iter.next() {
            match value.as_str() {
                "--probe"
                | "--inventory-only"
                | "--synthetic-fixture"
                | "--synthetic-stream"
                | "--synthetic-video-loopback" => {
                    if invocation.is_some() {
                        return Err("specify exactly one mode, once".into());
                    }
                    invocation = Some(match value.as_str() {
                        "--probe" => Invocation::Probe(CaptureArgs {
                            seconds: 10,
                            monitor_index: None,
                        }),
                        "--inventory-only" => Invocation::InventoryOnly,
                        "--synthetic-stream" => Invocation::SyntheticStream,
                        "--synthetic-video-loopback" => Invocation::SyntheticVideoLoopback,
                        _ => {
                            let path = iter
                                .next()
                                .ok_or("--synthetic-fixture needs a new path.h264")?;
                            Invocation::SyntheticFixture(FixturePath::parse(&path)?)
                        }
                    });
                }
                "--seconds" if seconds.is_none() => {
                    let value = iter.next().ok_or("--seconds needs a value")?;
                    if !value.bytes().all(|c| c.is_ascii_digit()) || value.is_empty() {
                        return Err("--seconds must be a decimal integer from 1 through 60".into());
                    }
                    let value: u64 = value.parse().map_err(|_| "invalid --seconds")?;
                    if !(1..=60).contains(&value) {
                        return Err("--seconds must be from 1 through 60".into());
                    }
                    seconds = Some(value);
                }
                "--monitor-index" if monitor_index.is_none() => {
                    let value = iter.next().ok_or("--monitor-index needs a value")?;
                    if !value.bytes().all(|c| c.is_ascii_digit()) || value.is_empty() {
                        return Err("--monitor-index must be a nonnegative decimal integer".into());
                    }
                    monitor_index = Some(value.parse().map_err(|_| "invalid --monitor-index")?);
                }
                "--json" if !json => json = true,
                _ => return Err(format!("unknown, duplicate or misplaced argument: {value}")),
            }
        }
        let mut invocation = invocation.ok_or(EXPLICIT_MODE)?;
        match &mut invocation {
            Invocation::Probe(capture) => {
                capture.seconds = seconds.unwrap_or(10);
                capture.monitor_index = monitor_index;
            }
            _ if seconds.is_some() || monitor_index.is_some() => {
                return Err("--seconds and --monitor-index require --probe".into());
            }
            Invocation::SyntheticFixture(_) if !json => {
                return Err("--synthetic-fixture requires --json".into());
            }
            Invocation::SyntheticStream if !json => {
                return Err("--synthetic-stream requires --json".into());
            }
            Invocation::SyntheticVideoLoopback if !json => {
                return Err("--synthetic-video-loopback requires --json".into());
            }
            _ => {}
        }
        Ok(ParseResult::Run(Self { invocation, json }))
    }
}

fn cert_path(value: &str) -> Result<PathBuf, String> {
    if value.is_empty() || value.starts_with('-') || value.contains('\0') {
        return Err("an explicit public certificate path is required".into());
    }
    Ok(PathBuf::from(value))
}

impl ViewArgs {
    pub(crate) fn clipboard_argument(&self) -> Option<&'static str> {
        Self::direction_argument(self.clipboard)
    }

    pub(crate) fn files_argument(&self) -> Option<&'static str> {
        Self::direction_argument(self.files)
    }

    pub(crate) fn image_clipboard_argument(&self) -> Option<&'static str> {
        Self::direction_argument(self.images)
    }

    fn direction_argument(dir: Directions) -> Option<&'static str> {
        match (dir.send, dir.receive) {
            (false, false) => None,
            (true, false) => Some("to-mac"),
            (false, true) => Some("to-windows"),
            (true, true) => Some("both"),
        }
    }

    fn parse(access: Access, values: &[String]) -> Result<Self, String> {
        let [
            bind,
            client_ip,
            client_cert,
            client_pin,
            monitor,
            index,
            tail @ ..,
        ] = values
        else {
            return Err(format!(
                "{} requires bind, peer address, public certificate, pin, explicit monitor and --json",
                access.flag()
            ));
        };
        let bind: SocketAddrV4 = bind.parse().map_err(|_| "invalid bind IPv4:port")?;
        let client_ip: Ipv4Addr = client_ip.parse().map_err(|_| "invalid Mac IPv4")?;
        if bind.port() == 0
            || !bind.ip().is_private()
            || !client_ip.is_private()
            || *bind.ip() == client_ip
        {
            return Err(
                "bind and viewer must be distinct private IPv4 addresses with a nonzero bind port"
                    .into(),
            );
        }
        if monitor != "--monitor-index"
            || index.is_empty()
            || !index.bytes().all(|c| c.is_ascii_digit())
        {
            return Err(format!(
                "{} requires --monitor-index N (nonnegative decimal index)",
                access.flag()
            ));
        }
        let monitor_index = index.parse().map_err(|_| "invalid --monitor-index")?;
        use union_core::wire::{FULL_VIEW_SECONDS, MAX_CONTROL_SECONDS};
        let maximum = match access {
            Access::View => FULL_VIEW_SECONDS,
            Access::Control => MAX_CONTROL_SECONDS,
        };
        let (gpu_input, tail) = match tail {
            [flag, rest @ ..] if flag == "--gpu-input" && access == Access::Control => (true, rest),
            _ => (false, tail),
        };
        let (codec, tail) = match tail {
            [flag, value, rest @ ..] if flag == "--codec" && gpu_input => {
                let codec = match value.as_str() {
                    "h264" => VideoCodec::H264,
                    "hevc" => VideoCodec::Hevc,
                    _ => return Err("--codec must be h264 or hevc".into()),
                };
                (codec, rest)
            }
            [flag, ..] if flag == "--codec" => {
                return Err("--codec requires --gpu-input and a codec name".into());
            }
            _ => (VideoCodec::H264, tail),
        };
        let (rate, tail) = match tail {
            [flag, value, rest @ ..] if flag == "--fps" && gpu_input => {
                let rate = match value.as_str() {
                    "30" => ViewRate::Hz30,
                    "60" => ViewRate::Hz60,
                    _ => return Err("--fps must be 30 or 60".into()),
                };
                (rate, rest)
            }
            [flag, ..] if flag == "--fps" => {
                return Err("expected --gpu-input --fps 30 or 60 in control mode".into());
            }
            _ => (ViewRate::Hz30, tail),
        };
        let (bitrate, tail) = match tail {
            [flag, value, rest @ ..] if flag == "--mbps" && gpu_input => {
                let mbps = value.parse::<u32>().map_err(|_| "invalid --mbps")?;
                if mbps.to_string() != *value {
                    return Err("expected an unsigned decimal Mbps profile".into());
                }
                (Bitrate::try_from(mbps)?, rest)
            }
            [flag, ..] if flag == "--mbps" => return Err("--mbps requires --gpu-input".into()),
            _ => (Bitrate::BASELINE, tail),
        };
        let (local_cursor, tail) = match tail {
            [flag, rest @ ..] if flag == "--local-cursor" && access == Access::Control => {
                (true, rest)
            }
            _ => (false, tail),
        };
        let mut tail = tail;
        let mut clipboard = Directions::default();
        let mut files = Directions::default();
        let mut images = Directions::default();
        let mut playback_audio = false;
        while let [flag, rest @ ..] = tail {
            let directions = match flag.as_str() {
                "--clipboard" => &mut clipboard,
                "--file-clipboard" => &mut files,
                "--image-clipboard" => &mut images,
                "--playback-audio" if access == Access::Control && !playback_audio => {
                    playback_audio = true;
                    tail = rest;
                    continue;
                }
                "--playback-audio" => {
                    return Err(
                        "--playback-audio requires control mode and may occur only once".into(),
                    );
                }
                _ => break,
            };
            if access != Access::Control || directions.enabled() {
                return Err(format!(
                    "{flag} requires control mode and may occur only once"
                ));
            }
            let [value, rest @ ..] = rest else {
                return Err(format!("{flag} requires to-mac, to-windows or both"));
            };
            *directions = Directions::parse(value, true)
                .ok_or_else(|| format!("{flag} requires to-mac, to-windows or both"))?;
            tail = rest;
        }
        let (administrator_windows, tail) = match tail {
            [flag, rest @ ..] if flag == "--administrator-windows" && access == Access::Control => {
                (true, rest)
            }
            _ => (false, tail),
        };
        let seconds = match tail {
            [json] if json == "--json" => Some(FULL_VIEW_SECONDS),
            [flag, json]
                if flag == "--until-disconnect"
                    && json == "--json"
                    && access == Access::Control =>
            {
                None
            }
            [flag, seconds, json] if flag == "--seconds" && json == "--json" => {
                if seconds.is_empty() || !seconds.bytes().all(|c| c.is_ascii_digit()) {
                    return Err(format!(
                        "--seconds must be a decimal integer from 1 through {maximum}"
                    ));
                }
                Some(
                    seconds
                        .parse::<u64>()
                        .ok()
                        .filter(|s| (1..=maximum).contains(s))
                        .ok_or_else(|| format!("--seconds must be from 1 through {maximum}"))?,
                )
            }
            _ => return Err("expected [--seconds 60] --json with no other options".into()),
        };
        Ok(Self {
            access,
            bind,
            client_ip,
            monitor_index,
            gpu_input,
            codec,
            rate,
            bitrate,
            local_cursor,
            clipboard,
            administrator_windows,
            files,
            images,
            playback_audio,
            seconds,
            client_cert: cert_path(client_cert)?,
            client_pin: client_pin
                .parse()
                .map_err(|_| "Mac SHA-256 must be 64 unseparated hexadecimal digits")?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(values: &[&str]) -> Result<ParseResult, String> {
        Args::parse(values.iter().map(|value| (*value).to_owned()))
    }

    #[test]
    fn file_clipboard_consent_is_separate_directional_and_off_in_view() {
        let base = [
            "--serve-control",
            "192.168.1.10:4433",
            "192.168.1.11",
            "mac.der",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "--monitor-index",
            "0",
        ];
        let parse_mode = |args: &[&str]| match parse(args).unwrap() {
            ParseResult::Run(Args {
                invocation: Invocation::ServeView(v),
                ..
            }) => v,
            _ => panic!("expected live session"),
        };
        assert!(
            !parse_mode(&[&base[..], &["--json"]].concat())
                .files
                .enabled()
        );
        let mut direction = [&base[..], &["--file-clipboard", "to-mac", "--json"]].concat();
        let v = parse_mode(&direction);
        assert!(v.files.send && !v.files.receive && !v.clipboard.enabled());
        direction[0] = "--serve-view";
        assert!(parse(&direction).is_err());
        direction[0] = "--serve-control";
        direction.splice(9..9, ["--file-clipboard", "both"]);
        assert!(parse(&direction).is_err());
    }

    #[test]
    fn desktop_cli_rejects_all_options_and_mixed_modes() {
        assert!(parse(&["--check-host-desktop"]).is_ok());
        for args in [
            &["--check-host-desktop", "--check-host-desktop"][..],
            &["--check-host-desktop", "--check-host-lock"],
            &["--help", "--check-host-desktop"],
            &["--check-host-desktop", "--seconds", "1"],
            &["--check-host-desktop", "--json"],
            &["--check-host-desktop", "--serve-view"],
            &["--pair-export", "--check-host-desktop"],
            &["--check-host-desktop", "127.0.0.1:44"],
            &["--check-host-desktop=1"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn host_lock_check_is_one_exact_argument() {
        assert_eq!(
            parse(&["--check-host-lock"]),
            Ok(ParseResult::CheckHostLock)
        );
        for args in [
            &["--check-host-lock", "--check-host-lock"][..],
            &["--check-host-lock", "--json"],
            &["--help", "--check-host-lock"],
            &["--check-host-lock", "--inventory-only"],
            &["--check-host-lock=1"],
            &["--serve-view", "--check-host-lock"],
            &["--pair-export", "--check-host-lock"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
        assert!(HELP.contains("union-host --check-host-lock\n"));
    }

    #[test]
    fn launch_requires_explicit_consent_mode() {
        assert!(parse(&[]).is_err());
        assert!(parse(&["--json"]).is_err());
        assert_eq!(parse(&["--help"]), Ok(ParseResult::Help));
    }

    #[test]
    fn probe_default_is_primary_for_ten_seconds() {
        assert_eq!(
            parse(&["--probe", "--json"]),
            Ok(ParseResult::Run(Args {
                invocation: Invocation::Probe(CaptureArgs {
                    seconds: 10,
                    monitor_index: None
                }),
                json: true,
            }))
        );
    }

    #[test]
    fn explicit_monitor_and_duration() {
        assert_eq!(
            parse(&["--probe", "--monitor-index", "0", "--seconds", "1"]),
            Ok(ParseResult::Run(Args {
                invocation: Invocation::Probe(CaptureArgs {
                    seconds: 1,
                    monitor_index: Some(0)
                }),
                json: false,
            }))
        );
        assert!(parse(&["--probe", "--seconds", "60"]).is_ok());
    }

    #[test]
    fn rejects_bad_missing_duplicate_and_conflicting_arguments() {
        for values in [
            vec!["--probe", "--inventory-only"],
            vec!["--probe", "--probe"],
            vec!["--probe", "--seconds"],
            vec!["--probe", "--seconds", "0"],
            vec!["--probe", "--seconds", "61"],
            vec!["--probe", "--seconds", "-1"],
            vec!["--probe", "--seconds", "1.5"],
            vec!["--probe", "--seconds", "+1"],
            vec!["--probe", "--seconds", "18446744073709551616"],
            vec!["--probe", "--monitor-index", "-1"],
            vec!["--probe", "--monitor-index"],
            vec!["--inventory-only", "--seconds", "1"],
            vec!["--inventory-only", "--monitor-index", "0"],
            vec!["--probe", "--seconds", "1", "--seconds", "2"],
            vec!["--probe", "--json", "--json"],
            vec!["--synthetic-fixture", "new.h264"],
            vec![
                "--synthetic-fixture",
                "new.h264",
                "--synthetic-fixture",
                "other.h264",
                "--json",
            ],
            vec!["--unknown"],
            vec!["--help", "--probe"],
        ] {
            assert!(parse(&values).is_err(), "accepted {values:?}");
        }
    }

    #[test]
    fn inventory_has_no_capture_consent() {
        assert_eq!(
            parse(&["--inventory-only"]),
            Ok(ParseResult::Run(Args {
                invocation: Invocation::InventoryOnly,
                json: false,
            }))
        );
    }

    #[test]
    fn mixed_clipboard_and_playback_flags_keep_independent_directions() {
        let values = [
            "--serve-control",
            "192.168.1.10:4433",
            "192.168.1.11",
            "mac.der",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "--monitor-index",
            "0",
            "--image-clipboard",
            "to-windows",
            "--playback-audio",
            "--clipboard",
            "to-mac",
            "--file-clipboard",
            "both",
            "--json",
        ];
        let ParseResult::Run(Args {
            invocation: Invocation::ServeView(v),
            ..
        }) = parse(&values).unwrap()
        else {
            panic!("expected control")
        };
        assert_eq!(v.clipboard_argument(), Some("to-mac"));
        assert_eq!(v.image_clipboard_argument(), Some("to-windows"));
        assert_eq!(v.files_argument(), Some("both"));
        assert!(v.playback_audio);
        assert!(v.clipboard.send && !v.images.send && v.images.receive);
    }

    #[test]
    fn playback_audio_requires_explicit_control_opt_in() {
        let mut args = vec![
            "--serve-control",
            "192.168.1.10:4433",
            "192.168.1.11",
            "mac.der",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "--monitor-index",
            "0",
            "--json",
        ];
        assert!(matches!(
            parse(&args),
            Ok(ParseResult::Run(Args {
                invocation: Invocation::ServeView(ViewArgs {
                    playback_audio: false,
                    ..
                }),
                ..
            }))
        ));
        args.insert(7, "--playback-audio");
        assert!(matches!(
            parse(&args),
            Ok(ParseResult::Run(Args {
                invocation: Invocation::ServeView(ViewArgs {
                    playback_audio: true,
                    ..
                }),
                ..
            }))
        ));
        args[0] = "--serve-view";
        assert!(parse(&args).is_err());
        args[0] = "--serve-control";
        args.insert(7, "--playback-audio");
        assert!(parse(&args).is_err());
    }

    #[test]
    fn clipboard_requires_one_explicit_control_bound_and_preserves_it_for_the_worker() {
        let base = [
            "--serve-control",
            "192.168.1.10:4433",
            "192.168.1.11",
            "mac public.der",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "--monitor-index",
            "0",
        ];
        let run = |mode, tail: &[&str]| {
            let mut args = base.to_vec();
            args[0] = mode;
            args.extend_from_slice(tail);
            args.push("--json");
            parse(&args)
        };
        for (flag, send, receive) in [
            (None, false, false),
            (Some("to-mac"), true, false),
            (Some("to-windows"), false, true),
            (Some("both"), true, true),
        ] {
            let mut tail = vec!["--gpu-input", "--local-cursor"];
            if let Some(value) = flag {
                tail.extend(["--clipboard", value]);
            }
            tail.push("--until-disconnect");
            let Ok(ParseResult::Run(Args {
                invocation: Invocation::ServeView(view),
                ..
            })) = run("--serve-control", &tail)
            else {
                panic!("rejected {tail:?}");
            };
            assert_eq!(view.clipboard, Directions { send, receive });
            assert_eq!(view.clipboard_argument(), flag);
        }
        assert!(
            run(
                "--serve-control",
                &["--clipboard", "both", "--seconds", "1"]
            )
            .is_ok()
        );
        assert!(run("--serve-view", &["--clipboard", "both"]).is_err());
        assert!(parse(&["--probe", "--clipboard", "both"]).is_err());
        for invalid in [
            &["--clipboard"][..],
            &["--clipboard", "off"],
            &["--clipboard", "BOTH"],
            &["--clipboard", "to-mac "],
            &["--clipboard", "to-mac", "--clipboard", "to-windows"],
            &["--seconds", "1", "--clipboard", "both"],
        ] {
            assert!(run("--serve-control", invalid).is_err());
        }
    }

    #[test]
    fn administrator_windows_need_one_explicit_switch_in_control_mode() {
        let pin = "a1".repeat(32);
        let run = |mode, tail: &[&str]| {
            let base = [
                mode,
                "192.168.1.10:4433",
                "192.168.1.11",
                "mac public.der",
                &pin,
                "--monitor-index",
                "0",
            ];
            match parse(&[base.as_slice(), tail, &["--json"]].concat()) {
                Ok(ParseResult::Run(Args {
                    invocation: Invocation::ServeView(view),
                    ..
                })) => Some(view.administrator_windows),
                _ => None,
            }
        };
        let flag = "--administrator-windows";
        assert_eq!(run("--serve-control", &["--until-disconnect"]), Some(false));
        assert_eq!(run("--serve-control", &[flag]), Some(true));
        assert_eq!(
            run(
                "--serve-control",
                &["--clipboard", "both", flag, "--until-disconnect"]
            ),
            Some(true)
        );
        assert_eq!(run("--serve-control", &[flag, flag]), None);
        assert_eq!(run("--serve-view", &[flag]), None);
        assert!(parse(&["--probe", flag]).is_err());
    }

    #[test]
    fn explicit_codec_is_gpu_control_only_and_survives_all_desktop_profiles() {
        let pin = "a1".repeat(32);
        let base = [
            "--serve-control",
            "192.168.1.3:4444",
            "192.168.1.4",
            "mac.union-peer",
            &pin,
            "--monitor-index",
            "0",
        ];
        let run = |opts: &[&str]| parse(&[base.as_slice(), opts, &["--json"]].concat());
        for codec in [VideoCodec::H264, VideoCodec::Hevc] {
            for fps in ["30", "60"] {
                for rate in ["12", "16", "24"] {
                    let Ok(ParseResult::Run(Args {
                        invocation: Invocation::ServeView(view),
                        ..
                    })) = run(&[
                        "--gpu-input",
                        "--codec",
                        codec.name(),
                        "--fps",
                        fps,
                        "--mbps",
                        rate,
                        "--local-cursor",
                        "--clipboard",
                        "both",
                        "--until-disconnect",
                    ])
                    else {
                        panic!("missing desktop profile")
                    };
                    assert_eq!(view.codec, codec);
                    assert_eq!(u32::from(view.rate).to_string(), fps);
                    assert_eq!(u32::from(view.bitrate).to_string(), rate);
                    assert!(
                        view.clipboard.enabled() && view.local_cursor && view.seconds.is_none()
                    );
                }
            }
        }
        for opts in [
            &["--codec", "hevc"][..],
            &["--gpu-input", "--codec", "main10"],
            &["--gpu-input", "--codec", "hevc", "--codec", "h264"],
        ] {
            assert!(run(opts).is_err());
        }
        assert!(matches!(
            run(&["--gpu-input"]),
            Ok(ParseResult::Run(Args {
                invocation: Invocation::ServeView(ViewArgs {
                    codec: VideoCodec::H264,
                    ..
                }),
                ..
            }))
        ));
    }

    #[test]
    fn image_clipboard_is_independent_directional_and_control_only() {
        let run = |mode, tail: &[&str]| {
            let mut args = vec![
                mode,
                "192.168.1.10:4433",
                "192.168.1.11",
                "mac.der",
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "--monitor-index",
                "0",
            ];
            args.extend_from_slice(tail);
            args.push("--json");
            parse(&args)
        };
        for (value, send, receive) in [
            ("to-mac", true, false),
            ("to-windows", false, true),
            ("both", true, true),
        ] {
            let Ok(ParseResult::Run(Args {
                invocation: Invocation::ServeView(view),
                ..
            })) = run("--serve-control", &["--image-clipboard", value])
            else {
                panic!("missing image consent")
            };
            assert_eq!(view.images, Directions { send, receive });
            assert_eq!(view.image_clipboard_argument(), Some(value));
            assert!(!view.clipboard.enabled());
        }
        assert!(
            matches!(run("--serve-control", &["--clipboard", "to-mac", "--image-clipboard", "to-windows"]),
            Ok(ParseResult::Run(Args { invocation: Invocation::ServeView(view), .. })) if view.clipboard.send && view.images.receive)
        );
        assert!(run("--serve-view", &["--image-clipboard", "both"]).is_err());
        assert!(run("--serve-control", &["--image-clipboard", "png"]).is_err());
        assert!(
            run(
                "--serve-control",
                &["--image-clipboard", "both", "--image-clipboard", "to-mac"]
            )
            .is_err()
        );
    }

    #[test]
    fn live_cli_requires_exact_explicit_private_peer_monitor_and_pin() {
        const PIN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let valid = [
            "--serve-view",
            "192.168.1.10:4433",
            "192.168.1.11",
            "mac public.der",
            PIN,
            "--monitor-index",
            "0",
            "--json",
        ];
        let mut interactive = valid;
        interactive[0] = "--serve-control";
        let mut gpu = interactive[..7].to_vec();
        gpu.extend(["--gpu-input", "--seconds", "300", "--json"]);
        assert!(matches!(
            parse(&gpu),
            Ok(ParseResult::Run(Args {
                invocation: Invocation::ServeView(ViewArgs {
                    gpu_input: true,
                    seconds: Some(300),
                    rate: ViewRate::Hz30,
                    ..
                }),
                ..
            }))
        ));
        let mut desktop = gpu[..8].to_vec();
        desktop.extend(["--fps", "60", "--mbps", "8", "--until-disconnect", "--json"]);
        for value in ["8", "12", "16", "24", "40"] {
            desktop[11] = value;
            let Ok(ParseResult::Run(Args {
                invocation: Invocation::ServeView(view),
                ..
            })) = parse(&desktop)
            else {
                panic!("desktop profile rejected: {value}");
            };
            assert_eq!(view.seconds, None);
            assert_eq!(
                view.bitrate.bits_per_second(),
                value.parse::<u32>().unwrap() * 1_000_000
            );
        }
        for bad in ["0", "9", "80", "+8", "08", "4.5", "4294967296"] {
            desktop[11] = bad;
            assert!(parse(&desktop).is_err());
        }
        desktop[11] = "24";
        desktop.insert(12, "--local-cursor");
        assert!(matches!(
            parse(&desktop),
            Ok(ParseResult::Run(Args {
                invocation: Invocation::ServeView(ViewArgs {
                    local_cursor: true,
                    ..
                }),
                ..
            }))
        ));
        desktop.remove(12);
        desktop[11] = "16";
        desktop.splice(12..12, ["--seconds", "60"]);
        assert!(parse(&desktop).is_err());
        desktop.drain(7..14);
        desktop[0] = "--serve-view";
        assert!(parse(&desktop).is_err());
        desktop[0] = "--serve-control";
        desktop.splice(7..7, ["--mbps", "40"]);
        assert!(parse(&desktop).is_err());
        let mut fast = gpu.clone();
        fast.splice(8..8, ["--fps", "60"]);
        assert!(matches!(
            parse(&fast),
            Ok(ParseResult::Run(Args {
                invocation: Invocation::ServeView(ViewArgs {
                    rate: ViewRate::Hz60,
                    seconds: Some(300),
                    ..
                }),
                ..
            }))
        ));
        for bad in ["0", "59", "61", "120", "60.0", "+60", "060", ""] {
            fast[9] = bad;
            assert!(parse(&fast).is_err(), "accepted {bad:?}");
        }
        fast[9] = "30";
        assert!(parse(&fast).is_ok());
        fast[9] = "60";
        fast[0] = "--serve-view";
        fast[11] = "60";
        assert!(parse(&fast).is_err());
        fast[0] = "--serve-control";
        fast.splice(10..10, ["--fps", "30"]);
        assert!(parse(&fast).is_err());
        let mut cpu = interactive[..7].to_vec();
        cpu.extend(["--fps", "60", "--json"]);
        assert!(parse(&cpu).is_err(), "CPU path accepted a rate override");
        gpu[0] = "--serve-view";
        gpu[9] = "60";
        assert!(parse(&gpu).is_err());
        gpu[0] = "--serve-control";
        gpu.insert(7, "--gpu-input");
        assert!(parse(&gpu).is_err());
        for mut invocation in [valid, interactive] {
            assert!(matches!(
                parse(&invocation),
                Ok(ParseResult::Run(Args {
                    invocation: Invocation::ServeView(ViewArgs {
                        seconds: Some(60),
                        ..
                    }),
                    ..
                }))
            ));
            let mut mixed = invocation.to_vec();
            mixed.push(if invocation == valid {
                "--serve-control"
            } else {
                "--serve-view"
            });
            assert!(parse(&mixed).is_err());
            invocation[4] = "bad pin";
            assert!(parse(&invocation).is_err());
        }
        let mut timed = valid[..7].to_vec();
        timed.extend(["--seconds", "1", "--json"]);
        assert!(parse(&timed).is_ok());
        for (index, replacement) in [
            (1, "0.0.0.0:4433"),
            (1, "10.0.0.1:0"),
            (1, "[::1]:4433"),
            (1, "192.168.1.11:4433"),
            (1, "host:4433"),
            (1, "127.0.0.1:4433"),
            (2, "8.8.8.8"),
            (2, "192.168.1.11:4433"),
            (2, "peer.local"),
            (3, "--probe"),
            (3, ""),
            (4, "sha256"),
            (4, "00:11"),
            (5, "--seconds"),
            (6, "-1"),
            (6, "+1"),
            (7, "--probe"),
        ] {
            let mut invalid = valid;
            invalid[index] = replacement;
            assert!(parse(&invalid).is_err(), "accepted {invalid:?}");
        }
        for seconds in ["0", "61", "+1", "1.5"] {
            timed[8] = seconds;
            assert!(parse(&timed).is_err(), "accepted {timed:?}");
        }
        timed[0] = "--serve-control";
        for seconds in ["1", "59", "60", "61", "300", "600", "720"] {
            timed[8] = seconds;
            assert!(matches!(parse(&timed), Ok(ParseResult::Run(Args {
                invocation: Invocation::ServeView(ViewArgs { access: Access::Control, seconds: Some(actual), .. }), ..
            })) if actual.to_string() == seconds));
        }
        for seconds in ["0", "721", "+720"] {
            timed[8] = seconds;
            assert!(parse(&timed).is_err());
        }
        assert!(parse(&valid[..7]).is_err());
        let mut extra = valid.to_vec();
        extra.push("--json");
        assert!(parse(&extra).is_err());
    }

    #[test]
    fn tap_cli_accepts_only_explicit_private_socket_pair_with_a_full_public_pin() {
        let pin = "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF";
        let mut args = vec![
            "--serve-isolated-shift-tap",
            "192.168.3.2:4001",
            "192.168.3.3:4002",
            "mac.cert",
            pin,
        ];
        assert!(matches!(parse(&args), Ok(ParseResult::ServeTap(_))));
        args[2] = "192.168.3.3:0";
        assert!(parse(&args).is_err());
        args[2] = "192.168.3.2:4002";
        assert!(parse(&args).is_err());
        args[2] = "192.168.3.3:4002";
        args.push("--monitor-index");
        assert!(parse(&args).is_err());
        assert!(matches!(
            parse(&["--prepare-isolated-shift-tap-identity", "guest.cert"]),
            Ok(ParseResult::PrepareTap(_))
        ));
    }

    #[test]
    fn live_pair_export_is_a_separate_exact_mode() {
        assert!(parse(&["--pair-export", "new public.der"]).is_ok());
        for args in [
            &["--pair-export"][..],
            &["--pair-export", "--json"],
            &["--pair-export", "new public.der", "--json"],
            &["--probe", "--pair-export", "new public.der"],
        ] {
            assert!(parse(args).is_err(), "accepted {args:?}");
        }
    }
}
