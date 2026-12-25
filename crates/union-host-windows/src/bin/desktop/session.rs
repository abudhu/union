use super::{store, store::Profile, wire};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    io::{self, BufRead, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};
use union_core::{
    availability::{Availability, Sharing},
    video::VideoCodec,
};

const MAX_REPORT: u64 = 1_048_576 + 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Video {
    pub codec: VideoCodec,
    pub mbps: u8,
    pub fps: u8,
}

impl Default for Video {
    fn default() -> Self {
        Self {
            codec: VideoCodec::H264,
            mbps: 24,
            fps: 60,
        }
    }
}

impl Video {
    pub fn validate(self) -> Result<Self, &'static str> {
        if !matches!(self.mbps, 12 | 16 | 24) || !matches!(self.fps, 30 | 60) {
            return Err("Choose 12, 16 or 24 Mbps and 30 or 60 fps.");
        }
        Ok(self)
    }
}

impl fmt::Display for Video {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let codec = match self.codec {
            VideoCodec::H264 => "H.264",
            VideoCodec::Hevc => "HEVC",
        };
        write!(f, "{codec} · {} Mbps · {} fps", self.mbps, self.fps)
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum ClipboardDirections {
    ToMac,
    ToWindows,
    Both,
}

impl ClipboardDirections {
    fn argument(self) -> &'static str {
        match self {
            Self::ToMac => "to-mac",
            Self::ToWindows => "to-windows",
            Self::Both => "both",
        }
    }

    pub(super) fn description(self) -> &'static str {
        match self {
            Self::ToMac => "Windows → Mac",
            Self::ToWindows => "Mac → Windows",
            Self::Both => "Mac ↔ Windows",
        }
    }
}

// Grant one immutable set of permissions. Neither a file nor a subsequent
// command can change it between listeners. Clipboard approval is consumed
// by the first admitted viewer, never renewed by a subsequent listener.
#[derive(Clone, Copy, Debug)]
pub(super) struct Group {
    pub video: Video,
    pub administrator: bool,
    pub clipboard: Option<ClipboardDirections>,
    pub files: Option<ClipboardDirections>,
    pub images: Option<ClipboardDirections>,
    pub playback_audio: bool,
    pub sharing: Sharing,
}

impl Group {
    pub fn review(
        video: Video,
        clipboard: Option<ClipboardDirections>,
        files: Option<ClipboardDirections>,
        images: Option<ClipboardDirections>,
        playback_audio: bool,
        administrator: bool,
        mode: Availability,
    ) -> Result<Self, &'static str> {
        Ok(Self {
            video: video.validate()?,
            clipboard,
            administrator,
            files,
            images,
            playback_audio,
            sharing: Sharing::new(mode),
        })
    }

    fn command(self, host: &Path, profile: &Profile, peer: &Path) -> Command {
        let mut cmd = Command::new(host);
        let owner = match self.sharing.remaining() {
            Some(_) => wire::FLAG,
            None => wire::WHILE_OPEN,
        };
        cmd.arg(owner)
            .arg("--serve-control")
            .arg(profile.bind.to_string())
            .arg(profile.mac.to_string())
            .arg(peer)
            .arg(&profile.pin)
            .args([
                "--monitor-index",
                "0",
                "--gpu-input",
                "--codec",
                self.video.codec.name(),
                "--fps",
                &self.video.fps.to_string(),
                "--mbps",
                &self.video.mbps.to_string(),
                "--local-cursor",
            ]);
        if let Some(text) = self.clipboard {
            cmd.args(["--clipboard", text.argument()]);
        }
        if let Some(files) = self.files {
            cmd.args(["--file-clipboard", files.argument()]);
        }
        if let Some(images) = self.images {
            cmd.args(["--image-clipboard", images.argument()]);
        }
        if self.playback_audio {
            cmd.arg("--playback-audio");
        }
        if self.administrator {
            cmd.arg("--administrator-windows");
        }
        cmd.args(["--until-disconnect", "--json"]);
        cmd
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stage {
    Starting,
    Ready,
    Connected,
    Saving,
    Stopping,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum End {
    Disconnected,
    IdleTimeout,
    Transient { admitted: bool },
    ListenerInterrupted,
    Failed(&'static str),
    Unconfirmed,
}

pub(super) struct Receipt {
    pub end: End,
    pub shared_name: &'static str,
    pub log: Vec<u8>,
}

pub(super) struct Session {
    pub stage: Stage,
    updates: Receiver<Stage>,
    done: thread::JoinHandle<Result<Receipt, End>>,
    // The sole writer. Stop, controller failure and process exit all revoke
    // the worker without consulting the UI or a shared diagnostics folder.
    owner: Option<io::PipeWriter>,
}

impl Session {
    pub fn start(
        profile: &Profile,
        peer: &Path,
        group: Group,
        local: PathBuf,
    ) -> Result<Self, &'static str> {
        let host = std::env::current_exe()
            .map_err(|_| "Cannot find Union.")?
            .with_file_name("union-host.exe");
        let mut cmd = group.command(&host, profile, peer);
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
            .spawn(move || monitor(cmd, &local, send))
            .map_err(|_| "Cannot start the session monitor.")?;
        Ok(Self {
            stage: Stage::Starting,
            updates,
            done,
            owner: Some(owner),
        })
    }

    pub fn stop(&mut self) {
        self.owner.take();
        self.stage = Stage::Stopping;
    }

    pub fn advance(&mut self) -> bool {
        if self.owner.is_some()
            && let Ok(stage) = self.updates.try_recv()
        {
            self.stage = stage;
            return true;
        }
        false
    }

    pub fn finished(&self) -> bool {
        self.done.is_finished()
    }

    pub fn finish(self) -> Result<Receipt, End> {
        self.done.join().unwrap_or(Err(End::Unconfirmed))
    }
}

fn monitor(mut cmd: Command, local: &Path, send: mpsc::Sender<Stage>) -> Result<Receipt, End> {
    let started = timestamp();
    let mut child = cmd
        .spawn()
        .map_err(|_| End::Failed("Cannot start union-host.exe. Check the installation."))?;
    drop(cmd);
    let output = receive(io::BufReader::new(child.stdout.take().unwrap()), |s| {
        let _ = send.send(s);
    });
    let status = child.wait().map_err(|_| End::Unconfirmed)?;
    let _ = send.send(Stage::Saving);
    let (data, stage) = output.map_err(|_| End::Unconfirmed)?;
    let code = status.code().unwrap_or(-1);
    let end = outcome(code, stage, &data);
    let mut log = Vec::with_capacity(data.len() + 128);
    write!(
        log,
        "build={}\r\nstarted_unix_ms={started}\r\nended_unix_ms={}\r\n",
        env!("CARGO_PKG_VERSION"),
        timestamp()
    )
    .unwrap();
    log.extend_from_slice(&data);
    writeln!(log, "surface_exit={code}").unwrap();
    let Ok(shared_name) = store::save_report(local, stage == Stage::Connected, &log) else {
        return Err(if end == End::Unconfirmed {
            end
        } else {
            End::Failed(
                "Sharing stopped. Cannot save the local report. Check the Windows keyboard and buttons.",
            )
        });
    };
    Ok(Receipt {
        end,
        shared_name,
        log,
    })
}

fn timestamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

// Only the two ordered status bytes may precede the bounded final report.
// Neither status is a claim that input reached an application.
fn receive(
    mut reader: impl BufRead,
    mut update: impl FnMut(Stage),
) -> io::Result<(Vec<u8>, Stage)> {
    let mut stage = Stage::Starting;
    for (tag, state) in [
        (wire::READY, Stage::Ready),
        (wire::CONNECTED, Stage::Connected),
    ] {
        if reader.fill_buf()?.first() != Some(&tag) {
            break;
        }
        reader.consume(1);
        update(state);
        stage = state;
    }
    let mut data = Vec::new();
    reader.take(MAX_REPORT + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_REPORT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok((data, stage))
}

pub(super) fn outcome(code: i32, stage: Stage, data: &[u8]) -> End {
    let Ok(r) = serde_json::from_slice::<serde_json::Value>(data) else {
        return End::Unconfirmed;
    };
    let live = &r["live_view"];
    if r["schema_version"] != 1
        || r["os"] != "windows"
        || r["mode"] != "serve_control"
        || live["until_disconnect"] != true
        || r["stop_reason"] == "supervisor_failure_or_timeout"
    {
        return End::Unconfirmed;
    }
    let clean = r["cleanup_errors"].as_array().is_some_and(Vec::is_empty);
    let releases_clear =
        live["input"]["unresolved"] == 0 && live["input"]["unconfirmed_releases"] == 0;
    if clean && code == 1 && r["stop_reason"] == "desktop_retryable_boundary" {
        let no_input = releases_clear && live["input"]["desktop_pauses"] == 0;
        if live["viewer_closed_orderly"] == false {
            return match (stage, live["desktop_boundary"].as_str()) {
                (Stage::Starting, Some("address_unavailable"))
                    if live["input"].is_null() && live["video_lane_opened"] == false =>
                {
                    End::Transient { admitted: false }
                }
                (Stage::Ready, Some("idle_timeout"))
                    if no_input
                        && live["input"]["inserted"] == 0
                        && live["video_lane_opened"] == false =>
                {
                    End::IdleTimeout
                }
                (Stage::Ready, Some("system_resumed"))
                    if no_input
                        && live["input"]["inserted"] == 0
                        && live["video_lane_opened"] == false =>
                {
                    End::Transient { admitted: false }
                }
                (Stage::Connected, Some("transport_timeout" | "system_resumed"))
                    if no_input && live["video_lane_opened"] == true =>
                {
                    End::Transient { admitted: true }
                }
                _ => End::Unconfirmed,
            };
        }
    }
    // A failed bind precedes both READY and construction of the input owner.
    if stage == Stage::Starting
        && code == 1
        && clean
        && r["stop_reason"] == "live_view_incomplete"
        && live["video_lane_opened"] == false
        && live["input"].is_null()
        && live["session"]["status"] == "failed"
        && live["session"]["detail"]
            .as_str()
            .is_some_and(|s| s.starts_with("bind private viewer listener: "))
    {
        return End::Failed(
            "Could not start the listener. Check this PC’s address and port. See Last Listener.txt.",
        );
    }
    if !clean || (stage == Stage::Connected && !releases_clear) {
        return End::Unconfirmed;
    }
    if stage == Stage::Connected {
        if code == 0
            && r["stop_reason"] == "desktop_disconnected"
            && live["viewer_closed_orderly"] == true
            && live["input"]["desktop_pauses"] == 0
        {
            return End::Disconnected;
        }
        return End::Failed(
            if live["input"]["desktop_pauses"]
                .as_u64()
                .is_some_and(|pauses| pauses > 0)
            {
                "Windows changed desktops during the session. Review again to share. See Last Trial.txt."
            } else {
                "Session ended without verified reconnect evidence. See Last Trial.txt."
            },
        );
    }
    // A deliberate Stop while waiting also produces exit 1. It must never
    // disguise an admitted session, timeout, startup error or cleanup failure.
    if stage == Stage::Ready
        && code == 1
        && r["stop_reason"] == "live_view_incomplete"
        && live["session"]["status"] == "failed"
        && live["video_lane_opened"] == false
        && live["input"]["inserted"] == 0
        && live["session"]["detail"] == "console interrupted paired control"
    {
        return End::ListenerInterrupted;
    }
    End::Failed("The listener ended before a Mac connected. See Last Listener.txt.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn idle_listener_cannot_replace_either_admitted_report() {
        let setup = store::tests::Setup::new("log-rotation");
        let dir = &setup.0;
        for (connected, bytes) in [(true, "first"), (true, "second"), (false, "stopped")] {
            let shared = store::save_report(dir, connected, bytes.as_bytes()).unwrap();
            store::save(dir, shared, bytes.as_bytes()).unwrap();
        }
        for (name, expected) in [
            ("Last Trial.txt", "second"),
            ("Previous Trial.txt", "first"),
            ("Windows Trial.txt", "second"),
            ("Last Listener.txt", "stopped"),
            ("Windows Listener.txt", "stopped"),
        ] {
            assert_eq!(std::fs::read_to_string(dir.join(name)).unwrap(), expected);
        }
    }

    #[test]
    fn reviewed_video_and_permissions_reach_only_the_approved_listeners() {
        let setup = store::tests::Setup::new("listener-args");
        let profile = store::Import::read(&setup.profile(), &setup.0)
            .unwrap()
            .profile;
        for codec in [VideoCodec::H264, VideoCodec::Hevc] {
            for mbps in [12, 16, 24] {
                for fps in [30, 60] {
                    for flags in 0..8 {
                        let clipboard = flags & 1 != 0;
                        let images = flags & 2 != 0;
                        let administrator = flags & 4 != 0;
                        let video = Video { codec, mbps, fps };
                        let group = Group::review(
                            video,
                            clipboard.then_some(ClipboardDirections::ToWindows),
                            Some(ClipboardDirections::Both),
                            images.then_some(ClipboardDirections::ToMac),
                            true,
                            administrator,
                            Availability::Bounded,
                        )
                        .unwrap();
                        let rate = fps.to_string();
                        let bitrate = mbps.to_string();
                        let mut args = vec![
                            "--monitor-index",
                            "0",
                            "--gpu-input",
                            "--codec",
                            codec.name(),
                            "--fps",
                            &rate,
                            "--mbps",
                            &bitrate,
                            "--local-cursor",
                        ];
                        if clipboard {
                            args.extend(["--clipboard", "to-windows"]);
                        }
                        args.extend(["--file-clipboard", "both"]);
                        if images {
                            args.extend(["--image-clipboard", "to-mac"]);
                        }
                        args.push("--playback-audio");
                        if administrator {
                            args.push("--administrator-windows");
                        }
                        args.extend(["--until-disconnect", "--json"]);
                        let cmd = group.command(
                            Path::new("test"),
                            &profile,
                            Path::new("a b/mac.union-peer"),
                        );
                        assert_eq!(cmd.get_args().nth(4).unwrap(), "a b/mac.union-peer");
                        assert!(cmd.get_args().skip(6).eq(args.iter().copied()));
                    }
                }
            }
        }
    }

    #[test]
    fn status_prefix_may_be_fragmented_but_never_substitutes_for_teardown() {
        let mut r = json!({"schema_version":1,"os":"windows","mode":"serve_control","stop_reason":"desktop_disconnected","cleanup_errors":[],"live_view":{"until_disconnect":true,"viewer_closed_orderly":true,"input":{"unresolved":0,"unconfirmed_releases":0,"desktop_pauses":0}}});
        let report = r.to_string();
        for (tags, ok) in [
            (vec![wire::READY, wire::CONNECTED], true),
            (vec![], false),
            (vec![wire::CONNECTED], false),
            (vec![wire::READY, wire::CONNECTED, wire::READY], false),
        ] {
            let packet = [tags, report.as_bytes().to_vec()].concat();
            let mut observed = Vec::new();
            let (bytes, stage) = receive(io::BufReader::with_capacity(1, packet.as_slice()), |s| {
                observed.push(s)
            })
            .unwrap();
            assert_eq!(outcome(0, stage, &bytes) == End::Disconnected, ok);
            if ok {
                assert_eq!(observed, [Stage::Ready, Stage::Connected]);
            }
        }
        assert_ne!(
            outcome(1, Stage::Connected, report.as_bytes()),
            End::Disconnected
        );
        for field in ["unresolved", "unconfirmed_releases"] {
            r["live_view"]["input"][field] = 1.into();
            assert_eq!(
                outcome(0, Stage::Connected, r.to_string().as_bytes()),
                End::Unconfirmed
            );
            r["live_view"]["input"][field] = 0.into();
        }
        assert!(receive(io::BufReader::new(io::repeat(b'x')), |_| {}).is_err());
    }

    #[test]
    fn retryable_boundary_must_match_the_authenticated_stage_and_have_no_debt() {
        let mut r = json!({"schema_version":1,"os":"windows","mode":"serve_control",
            "stop_reason":"desktop_retryable_boundary","cleanup_errors":[],"live_view":{
            "until_disconnect":true,"viewer_closed_orderly":false,"video_lane_opened":true,
            "desktop_boundary":"transport_timeout","input":{"inserted":1,"unresolved":0,"unconfirmed_releases":0,"desktop_pauses":0}}});
        let checked =
            |report: &serde_json::Value, stage| outcome(1, stage, report.to_string().as_bytes());
        assert_eq!(
            checked(&r, Stage::Connected),
            End::Transient { admitted: true }
        );
        assert_eq!(checked(&r, Stage::Ready), End::Unconfirmed);
        for field in ["unresolved", "unconfirmed_releases", "desktop_pauses"] {
            r["live_view"]["input"][field] = 1.into();
            assert_eq!(checked(&r, Stage::Connected), End::Unconfirmed);
            r["live_view"]["input"][field] = 0.into();
        }
        r["cleanup_errors"] = json!(["encoder did not shut down"]);
        assert_eq!(checked(&r, Stage::Connected), End::Unconfirmed);
        r["cleanup_errors"] = json!([]);
        r["live_view"]["desktop_boundary"] = "idle_timeout".into();
        r["live_view"]["video_lane_opened"] = false.into();
        r["live_view"]["input"]["inserted"] = 0.into();
        assert_eq!(checked(&r, Stage::Ready), End::IdleTimeout);
        assert_eq!(checked(&r, Stage::Connected), End::Unconfirmed);
    }

    #[test]
    fn bind_failure_is_actionable_only_before_ready_and_without_cleanup_debt() {
        let mut report = json!({
            "schema_version": 1, "os": "windows", "mode": "serve_control",
            "stop_reason": "live_view_incomplete", "cleanup_errors": [],
            "live_view": {
                "until_disconnect": true, "video_lane_opened": false,
                "session": {"status":"failed","detail":"bind private viewer listener: address not available"}
            }
        });
        let bytes = serde_json::to_vec(&report).unwrap();
        let (_, stage) = receive(bytes.as_slice(), |_| unreachable!()).unwrap();
        assert!(
            matches!(outcome(1, stage, &bytes), End::Failed(s) if s.contains("address and port"))
        );
        assert!(matches!(outcome(1, Stage::Ready, &bytes), End::Failed(_)));
        assert_eq!(outcome(1, Stage::Connected, &bytes), End::Unconfirmed);
        report["cleanup_errors"] = json!(["shutdown failed"]);
        assert_eq!(
            outcome(1, stage, report.to_string().as_bytes()),
            End::Unconfirmed
        );
    }

    #[test]
    fn waiting_stop_does_not_relabel_a_failed_or_admitted_session() {
        let mut r = json!({
            "schema_version": 1, "os": "windows", "mode": "serve_control",
            "stop_reason": "live_view_incomplete", "cleanup_errors": [],
            "live_view": {
                "until_disconnect": true, "video_lane_opened": false,
                "session": {"status":"failed", "detail":"console interrupted paired control"},
                "input": {"inserted":0, "unresolved":0, "unconfirmed_releases":0}
            }
        });
        let report = r.to_string();
        assert_eq!(
            outcome(1, Stage::Ready, report.as_bytes()),
            End::ListenerInterrupted
        );
        assert!(matches!(
            outcome(1, Stage::Connected, report.as_bytes()),
            End::Failed(_)
        ));
        r["live_view"]["session"]["detail"] = "bind failed".into();
        assert!(matches!(
            outcome(1, Stage::Ready, r.to_string().as_bytes()),
            End::Failed(_)
        ));
        r["stop_reason"] = "supervisor_failure_or_timeout".into();
        assert_eq!(
            outcome(1, Stage::Ready, r.to_string().as_bytes()),
            End::Unconfirmed
        );
    }
}
