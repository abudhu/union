use super::wire;
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    fs::{self, File},
    io::{self, BufRead, Read, Write},
    net::{Ipv4Addr, SocketAddrV4},
    path::Path,
    process::Command,
};
#[cfg(windows)]
use std::{
    process::Stdio,
    sync::mpsc::{self, Receiver},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};
use union_core::video::VideoCodec;
use union_net::{Fingerprint, Role, view_only};

#[cfg(windows)]
use std::path::PathBuf;

pub const LIMIT: u8 = 8;
const MAX_REPORT: u64 = 1_048_576 + 2;

pub const CODECS: [VideoCodec; 2] = [VideoCodec::H264, VideoCodec::Hevc];
pub const QUALITY: [&str; 3] = ["12", "16", "24"];
pub const FRAME_RATE: [&str; 2] = ["30", "60"];
pub const DEFAULT_VIDEO: [usize; 3] = [0, 2, 1];

pub fn codec_label(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => "H.264",
        VideoCodec::Hevc => "HEVC",
    }
}

// A review belongs to a single group. Never deserialize settings from the
// profile, or consult the window again when starting a subsequent listener.
#[derive(Clone, Copy, Debug)]
pub struct Group {
    codec: VideoCodec,
    mbps: &'static str,
    fps: &'static str,
    pub clipboard: bool,
    pub attempt: u8,
}

impl Group {
    pub fn review(
        [codec, quality, rate]: [usize; 3],
        clipboard: bool,
    ) -> Result<Self, &'static str> {
        let missing = "Choose a video codec, quality and frame rate.";
        Ok(Self {
            codec: *CODECS.get(codec).ok_or(missing)?,
            mbps: QUALITY.get(quality).ok_or(missing)?,
            fps: FRAME_RATE.get(rate).ok_or(missing)?,
            clipboard,
            attempt: 1,
        })
    }

    pub fn reconnect(self, stopped: bool) -> Option<Self> {
        (!stopped && self.attempt < LIMIT).then_some(Self {
            attempt: self.attempt + 1,
            ..self
        })
    }
}

impl fmt::Display for Group {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}  ·  {} Mbps  ·  {} fps",
            codec_label(self.codec),
            self.mbps,
            self.fps
        )
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub bind: SocketAddrV4,
    pub mac: Ipv4Addr,
    pub pin: String,
}

impl Profile {
    pub fn load(path: &Path) -> Result<Self, &'static str> {
        let file = File::open(path).map_err(|_| "Cannot open the selected profile.")?;
        let mut data = Vec::new();
        file.take(1025)
            .read_to_end(&mut data)
            .map_err(|_| "Cannot read profile.")?;
        Self::parse(&data)
    }

    fn parse(data: &[u8]) -> Result<Self, &'static str> {
        let p: Self = serde_json::from_slice(data).map_err(|_| "Invalid Union desktop profile.")?;
        if data.len() > 1024
            || p.bind.port() == 0
            || !p.bind.ip().is_private()
            || !p.mac.is_private()
            || p.mac == *p.bind.ip()
            || p.pin.parse::<Fingerprint>().is_err()
        {
            return Err("Check both private addresses, the port and the Mac fingerprint.");
        }
        Ok(p)
    }

    pub fn verify(&self, peer: &Path) -> Result<(), &'static str> {
        view_only::load_peer(
            Role::Client,
            peer,
            self.pin.parse().map_err(|_| "Invalid pin.")?,
        )
        .map(|_| ())
        .map_err(|_| "Check Downloads\\mac.union-peer and the Mac fingerprint. Sharing is off.")
    }

    fn command(&self, host: &Path, peer: &Path, group: Group) -> Command {
        let mut cmd = Command::new(host);
        cmd.arg(wire::FLAG)
            .arg("--serve-control")
            .arg(self.bind.to_string())
            .arg(self.mac.to_string())
            .arg(peer)
            .arg(&self.pin)
            .args([
                "--monitor-index",
                "0",
                "--gpu-input",
                "--codec",
                group.codec.name(),
                "--fps",
                group.fps,
                "--mbps",
                group.mbps,
                "--local-cursor",
            ]);
        if group.clipboard {
            cmd.args(["--clipboard", "both"]);
        }
        cmd.args(["--until-disconnect", "--json"]);
        cmd
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Ready,
    Connected,
    #[cfg(windows)]
    Saving,
}

fn reports(connected: bool) -> (&'static str, &'static str) {
    if connected {
        ("Last Trial.txt", "Windows Trial.txt")
    } else {
        ("Last Listener.txt", "Windows Listener.txt")
    }
}

// Only the two ordered status bytes may precede the bounded final report.
// Neither status is a claim that input reached an application.
fn receive(mut reader: impl BufRead, mut update: impl FnMut(State)) -> io::Result<(Vec<u8>, bool)> {
    let mut connected = false;
    for (tag, state) in [
        (wire::READY, State::Ready),
        (wire::CONNECTED, State::Connected),
    ] {
        if reader.fill_buf()?.first() != Some(&tag) {
            break;
        }
        reader.consume(1);
        update(state);
        connected = state == State::Connected;
    }
    let mut data = Vec::new();
    reader.take(MAX_REPORT + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_REPORT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok((data, connected))
}

fn clean(data: &[u8]) -> bool {
    let Ok(r) = serde_json::from_slice::<serde_json::Value>(data) else {
        return false;
    };
    let live = &r["live_view"];
    r["schema_version"] == 1
        && r["os"] == "windows"
        && r["mode"] == "serve_control"
        && r["stop_reason"] == "desktop_disconnected"
        && live["until_disconnect"] == true
        && live["viewer_closed_orderly"] == true
        && live["input"]["unresolved"] == 0
        && r["cleanup_errors"].as_array().is_some_and(Vec::is_empty)
}

pub fn save(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let tmp = dir.join(format!("{name}.{}.tmp", std::process::id()));
    let mut file = File::create_new(&tmp)?;
    let result = file.write_all(bytes);
    drop(file);
    let result = result.and_then(|()| fs::rename(&tmp, dir.join(name)));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

#[cfg(windows)]
pub struct Session {
    pub group: Group,
    pub updates: Receiver<State>,
    pub done: thread::JoinHandle<Result<(), Failure>>,
    // This is the sole writer. Stop, window destruction and process exit
    // all revoke the worker without waiting on a network share or the UI.
    pub owner: Option<io::PipeWriter>,
}

#[cfg(windows)]
pub enum Failure {
    Unconfirmed,
    Ended(&'static str),
}

#[cfg(windows)]
impl From<&'static str> for Failure {
    fn from(reason: &'static str) -> Self {
        Self::Ended(reason)
    }
}

#[cfg(windows)]
impl Session {
    pub fn start(
        profile: &Profile,
        peer: &Path,
        group: Group,
        local: PathBuf,
        shared: Option<PathBuf>,
    ) -> Result<Self, &'static str> {
        profile.verify(peer)?;
        let host = std::env::current_exe()
            .map_err(|_| "Cannot find Union.")?
            .with_file_name("union-host.exe");
        let mut cmd = profile.command(&host, peer, group);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0);
        }
        let (input, mut owner) = io::pipe().map_err(|_| "Cannot open the stop channel.")?;
        let (send, updates) = mpsc::channel();
        cmd.current_dir(host.parent().ok_or("Missing install directory.")?)
            .stdin(input)
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        owner
            .write_all(wire::START)
            .map_err(|_| "Cannot prepare the stop channel.")?;
        let done = thread::Builder::new()
            .spawn(move || {
                let started = timestamp();
                let mut child = cmd
                    .spawn()
                    .map_err(|_| "Cannot start union-host.exe. Check the installation.")?;
                drop(cmd);
                let output = receive(io::BufReader::new(child.stdout.take().unwrap()), |s| {
                    let _ = send.send(s);
                });
                let status = child.wait().map_err(|_| Failure::Unconfirmed)?;
                let _ = send.send(State::Saving);
                let (data, connected) = output.map_err(|_| "Could not read the host report.")?;
                let (local_name, shared_name) = reports(connected);
                let mut log = format!(
                    "build={}\r\nstarted_unix_ms={started}\r\nended_unix_ms={}\r\n",
                    env!("CARGO_PKG_VERSION"),
                    timestamp()
                )
                .into_bytes();
                log.extend_from_slice(&data);
                writeln!(log, "surface_exit={}", status.code().unwrap_or(-1)).unwrap();
                save(&local, local_name, &log)
                    .map_err(|_| "Stopped. Could not save the local report.")?;
                if let Some(dir) = shared {
                    save(&dir, shared_name, &log)
                        .map_err(|_| "Shared save failed. See %LOCALAPPDATA%\\Union.")?;
                }
                if !connected {
                    return Err(Failure::Ended("No Mac connected. See Last Listener.txt."));
                }
                if !status.success() || !clean(&data) {
                    return Err(Failure::Ended(
                        "Session ended without a clean disconnect. See Last Trial.txt.",
                    ));
                }
                Ok(())
            })
            .map_err(|_| "Cannot start the session monitor.")?;
        Ok(Self {
            group,
            updates,
            done,
            owner: Some(owner),
        })
    }
}

#[cfg(windows)]
fn timestamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn profile() -> serde_json::Value {
        json!({"bind":"192.168.1.8:44243","mac":"192.168.1.9","pin":"ab".repeat(32)})
    }

    #[test]
    fn saved_profile_reopens_but_cannot_substitute_a_different_mac() {
        use union_net::Identity;
        let tmp = std::env::temp_dir().join(format!("union-profile-{}", std::process::id()));
        fs::create_dir(&tmp).unwrap();
        let cert = Identity::generate(Role::Client).unwrap();
        let mut p = profile();
        p["pin"] = cert.public_peer().fingerprint().to_string().into();
        save(&tmp, "Desktop.json", p.to_string().as_bytes()).unwrap();
        let stored = Profile::load(&tmp.join("Desktop.json")).unwrap();
        let path = tmp.join("mac.union-peer");
        assert!(stored.verify(&path).is_err());
        save(&tmp, "mac.union-peer", &cert.public_peer().export()).unwrap();
        stored.verify(&path).unwrap();
        save(
            &tmp,
            "mac.union-peer",
            &Identity::generate(Role::Client)
                .unwrap()
                .public_peer()
                .export(),
        )
        .unwrap();
        assert!(stored.verify(&path).is_err());
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn idle_listener_cannot_replace_a_session_report() {
        let dir = std::env::temp_dir().join(format!("union-logs-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        for (connected, bytes) in [(true, b"connected".as_slice()), (false, b"expired")] {
            let (local, shared) = reports(connected);
            for name in [local, shared] {
                save(&dir, name, bytes).unwrap();
            }
        }
        for name in ["Last Trial.txt", "Windows Trial.txt"] {
            assert_eq!(fs::read(dir.join(name)).unwrap(), b"connected");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn profile_cannot_grant_permissions_or_redirect_the_executable() {
        for (key, value) in [
            ("bind", "0.0.0.0:44243"),
            ("bind", "10.1.1.1:0"),
            ("mac", "192.168.1.8"),
            ("mac", "8.8.8.8"),
            ("pin", "ab"),
            ("clipboard", "both"),
            ("codec", "hevc"),
            ("mbps", "12"),
            ("fps", "30"),
            ("host", "other.exe"),
        ] {
            let mut input = profile();
            input[key] = value.into();
            assert!(Profile::parse(input.to_string().as_bytes()).is_err());
        }
    }

    #[test]
    fn review_requires_three_valid_selections() {
        for invalid in [[usize::MAX, 0, 0], [0, 3, 0], [0, 0, 2]] {
            assert!(Group::review(invalid, false).is_err());
        }
        let group = Group::review(DEFAULT_VIDEO, false).unwrap();
        assert_eq!(group.to_string(), "H.264  ·  24 Mbps  ·  60 fps");
    }

    #[test]
    fn reviewed_video_and_permissions_reach_every_approved_listener() {
        let p = Profile::parse(profile().to_string().as_bytes()).unwrap();
        for (i, (codec, label)) in [("h264", "H.264"), ("hevc", "HEVC")]
            .into_iter()
            .enumerate()
        {
            for (j, mbps) in ["12", "16", "24"].into_iter().enumerate() {
                for (k, fps) in ["30", "60"].into_iter().enumerate() {
                    for clipboard in [false, true] {
                        let mut group = Group::review([i, j, k], clipboard).unwrap();
                        let summary = format!("{label}  ·  {mbps} Mbps  ·  {fps} fps");
                        let mut args = vec![
                            "--monitor-index",
                            "0",
                            "--gpu-input",
                            "--codec",
                            codec,
                            "--fps",
                            fps,
                            "--mbps",
                            mbps,
                            "--local-cursor",
                        ];
                        if clipboard {
                            args.extend(["--clipboard", "both"]);
                        }
                        args.extend(["--until-disconnect", "--json"]);
                        for attempt in 1..=LIMIT {
                            assert_eq!(group.attempt, attempt);
                            assert_eq!(group.to_string(), summary);
                            let cmd = p.command(
                                Path::new("test"),
                                Path::new("a b/mac.union-peer"),
                                group,
                            );
                            assert_eq!(cmd.get_args().nth(4).unwrap(), "a b/mac.union-peer");
                            assert!(cmd.get_args().skip(6).eq(args.iter().copied()));
                            assert!(group.reconnect(true).is_none());
                            if attempt < LIMIT {
                                group = group.reconnect(false).unwrap();
                            }
                        }
                        assert!(group.reconnect(false).is_none());
                    }
                }
            }
        }
    }

    #[test]
    fn status_prefix_may_be_fragmented_but_never_substitutes_for_teardown() {
        let mut r = json!({"schema_version":1,"os":"windows","mode":"serve_control","stop_reason":"desktop_disconnected","cleanup_errors":[],"live_view":{"until_disconnect":true,"viewer_closed_orderly":true,"input":{"unresolved":0}}});
        let report = r.to_string();
        for (tags, ok) in [
            (vec![wire::READY, wire::CONNECTED], true),
            (vec![], false),
            (vec![wire::CONNECTED], false),
            (vec![wire::READY, wire::CONNECTED, wire::READY], false),
        ] {
            let packet = [tags, report.as_bytes().to_vec()].concat();
            let mut observed = Vec::new();
            let (bytes, connected) =
                receive(io::BufReader::with_capacity(1, packet.as_slice()), |s| {
                    observed.push(s)
                })
                .unwrap();
            assert_eq!(connected && clean(&bytes), ok);
            if ok {
                assert_eq!(observed, [State::Ready, State::Connected]);
            }
        }
        r["live_view"]["input"]["unresolved"] = 1.into();
        assert!(!clean(r.to_string().as_bytes()));
        assert!(receive(io::BufReader::new(io::repeat(b'x')), |_| {}).is_err());
    }
}
