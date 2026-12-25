use super::{
    session::{ClipboardDirections, End, Group, Receipt, Session, Stage, Video},
    store::{self, Import, Profile, Store},
};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, BufRead, Write},
    mem,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError},
    thread,
    time::{Duration, Instant},
};
use union_core::{
    availability::{Availability, Boundary},
    video::VideoCodec,
    wire::CONTROL_ADMISSION_SECONDS,
};

const MAX_COMMAND: u64 = 256 * 1024;
const COPY_TIMEOUT: Duration = Duration::from_secs(5);
const OFF: &str = "Sharing is off. Review again to share.";
const NO_MAC: &str = "Import Union Desktop.json to add your Mac.";
const UNCONFIRMED: &str = "Host exit or cleanup not confirmed. Check Task Manager for union-host.exe and check the keyboard and buttons before reopening Union.";

fn controller_now() -> Instant {
    #[cfg(all(windows, target_arch = "aarch64"))]
    return super::wire::awake_instant();
    #[cfg(not(all(windows, target_arch = "aarch64")))]
    Instant::now()
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Import {
        path: PathBuf,
    },
    Accept {},
    Forget {},
    Review {
        codec: VideoCodec,
        mbps: u8,
        fps: u8,
        administrator: bool,
        clipboard: Option<ClipboardDirections>,
        files: Option<ClipboardDirections>,
        images: Option<ClipboardDirections>,
        #[serde(default)]
        playback_audio: bool,
        #[serde(default)]
        while_open: bool,
    },
    Start {},
    Cancel {},
    Stop {},
}

// Only newline-terminated requests count. In particular a partial Start at
// EOF is not consent. Bound the line and the backlog independently.
fn requests(mut input: impl BufRead, tx: mpsc::SyncSender<Result<Request, &'static str>>) {
    let mut line = Vec::new();
    loop {
        line.clear();
        match io::Read::take(&mut input, MAX_COMMAND + 1).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) if line.len() as u64 > MAX_COMMAND || !line.ends_with(b"\n") => {
                let _ = tx.send(Err("Invalid or incomplete Union request."));
                return;
            }
            Ok(_) => (),
        }
        let request = serde_json::from_slice(&line).map_err(|_| "Invalid Union request.");
        if tx.send(request).is_err() {
            return;
        }
    }
}

#[derive(Serialize)]
struct Snapshot<'a> {
    state: &'static str,
    message: &'a str,
    mac: String,
    bind: String,
    pin: &'a str,
    reports: &'a str,
    #[serde(flatten)]
    video: Video,
    administrator: bool,
    clipboard: Option<ClipboardDirections>,
    files: Option<ClipboardDirections>,
    images: Option<ClipboardDirections>,
    playback_audio: bool,
    remaining: Option<u8>,
    saved: bool,
}

impl<'a> Snapshot<'a> {
    fn new(
        state: &'static str,
        message: &'a str,
        profile: Option<&'a Profile>,
        folder: Option<&'a Path>,
        video: Video,
        group: Option<Group>,
    ) -> Self {
        Self {
            state,
            message,
            mac: profile.map(|p| p.mac.to_string()).unwrap_or_default(),
            bind: profile.map(|p| p.bind.to_string()).unwrap_or_default(),
            pin: profile.map_or("", |p| &p.pin),
            reports: folder.and_then(Path::to_str).unwrap_or_default(),
            video: group.map_or(video, |g| g.video),
            administrator: group.is_some_and(|g| g.administrator),
            clipboard: group.and_then(|g| g.clipboard),
            files: group.and_then(|g| g.files),
            images: group.and_then(|g| g.images),
            playback_audio: group.is_some_and(|g| g.playback_audio),
            remaining: group.and_then(|g| g.sharing.remaining()),
            saved: profile.is_some(),
        }
    }

    fn send(&self, out: &mut impl Write) -> io::Result<()> {
        serde_json::to_writer(&mut *out, self)?;
        out.write_all(b"\n")?;
        out.flush()
    }
}

struct CopyJob {
    group: Group,
    stopped: bool,
    end: End,
    started: Instant,
    done: Receiver<io::Result<()>>,
}

impl CopyJob {
    fn start(group: Group, stopped: bool, receipt: Receipt, dir: PathBuf) -> io::Result<Self> {
        let (tx, done) = mpsc::sync_channel(1);
        thread::Builder::new().spawn(move || {
            let _ = tx.send(store::save(&dir, receipt.shared_name, &receipt.log));
        })?;
        Ok(Self {
            group,
            stopped,
            end: receipt.end,
            started: Instant::now(),
            done,
        })
    }

    fn time_left(&self) -> Duration {
        COPY_TIMEOUT.saturating_sub(self.started.elapsed())
    }
}

enum Phase {
    Idle,
    Import(Import),
    Review(Group),
    Host(Group, Session),
    Copy(CopyJob),
    Retry(Group),
    Fatal,
}

struct Controller {
    store: Store,
    downloads: Option<PathBuf>,
    eligible: fn() -> bool,
    epoch: Instant,
    profile: Option<Profile>,
    video: Video,
    // Only an explicitly selected folder, never a field in any saved file.
    shared: Option<PathBuf>,
    // Stop never waits for network I/O. Do not race an abandoned write with
    // another import while this process is still finishing it.
    abandoned: Option<Receiver<io::Result<()>>>,
    phase: Phase,
}

impl Controller {
    fn open(
        store: Store,
        downloads: Option<PathBuf>,
        eligible: fn() -> bool,
    ) -> (Self, &'static str) {
        let (profile, mut message) = match store.profile() {
            Ok(Some(p)) => (
                Some(p),
                "Sharing is off. Review the Mac and settings to share.",
            ),
            Ok(None) => (None, NO_MAC),
            Err(reason) => (None, reason),
        };
        let video = store.video().unwrap_or_else(|_| {
            message = "Saved video settings are invalid. Using H.264, 24 Mbps, 60 fps.";
            Video::default()
        });
        (
            Self {
                store,
                downloads,
                eligible,
                epoch: controller_now(),
                profile,
                video,
                shared: None,
                abandoned: None,
                phase: Phase::Idle,
            },
            message,
        )
    }

    fn snapshot<'a>(&'a self, message: &'a str) -> Snapshot<'a> {
        let (state, group) = match &self.phase {
            Phase::Idle => ("idle", None),
            Phase::Import(candidate) => {
                return Snapshot::new(
                    "import",
                    message,
                    Some(&candidate.profile),
                    Some(&candidate.folder),
                    self.video,
                    None,
                );
            }
            Phase::Review(group) => ("review", Some(*group)),
            Phase::Host(group, session) => {
                let state = match session.stage {
                    Stage::Starting => "starting",
                    Stage::Ready => "ready",
                    Stage::Connected => "connected",
                    Stage::Saving => "saving",
                    Stage::Stopping => "stopping",
                };
                (state, Some(*group))
            }
            Phase::Copy(copy) => ("saving", Some(copy.group)),
            Phase::Retry(group) => ("retry", Some(*group)),
            Phase::Fatal => ("fatal", None),
        };
        let mut result = Snapshot::new(
            state,
            message,
            self.profile.as_ref(),
            self.shared.as_deref(),
            self.video,
            group,
        );
        if !result.saved && matches!(self.phase, Phase::Idle) {
            result.saved = self.store.has_saved_files();
        }
        result
    }

    fn import(&mut self, path: &Path) -> Result<String, &'static str> {
        if self
            .abandoned
            .as_ref()
            .is_some_and(|job| matches!(job.try_recv(), Err(TryRecvError::Empty)))
        {
            return Err(
                "The previous shared report is still pending. Only local reports are available.",
            );
        }
        self.abandoned = None;
        let downloads = self
            .downloads
            .as_deref()
            .ok_or("Cannot locate Downloads.")?;
        let candidate = Import::read(path, downloads)?;
        let p = &candidate.profile;
        let message = format!(
            "Save this Mac for your Windows account, replacing any saved Mac?\n\nThis PC: {}\nMac: {}\n\nIndependently compare the full Mac fingerprint:\n{}\n{}\n\nThis saves the public certificate, not permission to share. If you approve sharing, also copy diagnostics to this folder for this launch only:\n{}",
            p.bind,
            p.mac,
            &p.pin[..32],
            &p.pin[32..],
            candidate.folder.display()
        );
        self.phase = Phase::Import(candidate);
        Ok(message)
    }

    fn review(&mut self, group: Group) -> Result<String, &'static str> {
        let p = self.profile.as_ref().ok_or(NO_MAC)?;
        self.store.peer(p)?;
        let Group {
            video,
            clipboard,
            files,
            images,
            playback_audio,
            administrator,
            sharing,
        } = group;
        let availability = match sharing.remaining() {
            None => "Stay available for this Mac while this window stays open, including when minimized. Stop sharing or close Union to revoke access. Do not leave sharing unattended.".into(),
            Some(count) => format!(
                "Up to {count} sessions. The Mac must connect within {CONTROL_ADMISSION_SECONDS} seconds each time. Stop sharing or close Union to revoke access."
            ),
        };
        let elevated = if administrator {
            "The Mac can also control apps that already run as administrator. They can change this entire PC."
        } else {
            "Control of administrator windows is off."
        };
        let audio = if playback_audio {
            "The Mac can hear playback from any app on the Windows default output, including calls and notifications. This is not microphone sharing. Windows playback continues locally. The Mac must opt in; reconnects are silent."
        } else {
            "Windows playback sharing is off."
        };
        let text = clipboard.map_or_else(|| "Plain-text sharing is off.".into(), |d| format!(
            "Plain text ({}): new copies from ANY app, including passwords, replace the receiving clipboard. The Mac must opt in each time.", d.description()));
        let image = images.map_or_else(|| "Image sharing is off.".into(), |d| format!(
            "Images ({}, first connection only): new supported images from ANY app, including screenshots, replace the receiving clipboard. The Mac must separately opt in.", d.description()));
        let mut message = format!(
            "Allow this Mac to view your entire built-in display and control the keyboard and mouse?\n\nThis PC: {}\nMac: {}\nVerify the full Mac fingerprint independently:\n{}\n{}\n\nVideo: {video}\n{text}\n{image}\n{audio}\n{elevated}\n\nOptional permissions reset after the first connection. {availability} The Mac must approve each session.\n\nSave diagnostics locally in:\n{}",
            p.bind,
            p.mac,
            &p.pin[..32],
            &p.pin[32..],
            self.store.local.display()
        );
        if let Some(files) = files {
            use std::fmt::Write;
            write!(message, "\n\nFile clipboard: {} for the first connection only, if the Mac opts in. Copy deliberately in each direction. Accept incoming files into this account's Union Received Files, then separately put them on the clipboard.", files.description()).unwrap();
        }
        if let Some(dir) = &self.shared {
            use std::fmt::Write;
            write!(
                message,
                "\nAlso replace Windows Trial.txt and Windows Listener.txt in:\n{}",
                dir.display()
            )
            .unwrap();
        }
        self.phase = Phase::Review(group);
        Ok(message)
    }

    fn next(&mut self, group: Group) -> Result<String, &'static str> {
        let profile = self.profile.as_ref().ok_or(NO_MAC)?;
        let peer = self.store.peer(profile)?;
        if !(self.eligible)() {
            return Err("Use a non-administrator session with only the built-in panel active.");
        }
        let session = Session::start(profile, &peer, group, self.store.local.clone())?;
        self.phase = Phase::Host(group, session);
        Ok("Wait for Ready before connecting on your Mac.".into())
    }

    fn request(&mut self, request: Result<Request, &'static str>) -> Result<String, &'static str> {
        match &mut self.phase {
            Phase::Host(_, session) => {
                if matches!(request, Ok(Request::Stop {}) | Err(_)) {
                    session.stop();
                    return Ok("Waiting for the host to exit and save diagnostics.".into());
                }
                return Err("Stop sharing before making changes.");
            }
            Phase::Copy(_) => {
                if matches!(request, Ok(Request::Stop {}) | Err(_)) {
                    return self.finish_copy(true).unwrap();
                }
                return Err("Saving diagnostics. Stop to prevent reconnects.");
            }
            Phase::Retry(_) => {
                return match request {
                    Ok(Request::Stop {} | Request::Cancel {}) | Err(_) => {
                        self.phase = Phase::Idle;
                        Ok(OFF.into())
                    }
                    _ => Err("Stop sharing before making changes."),
                };
            }
            _ => (),
        }
        // A confirmation is single-use. Cancel, malformed input, a new
        // command and a failed start all invalidate the old dialog.
        let pending = mem::replace(&mut self.phase, Phase::Idle);
        match (request?, pending) {
            (Request::Import { path }, Phase::Idle) => self.import(&path),
            (Request::Accept {}, Phase::Import(candidate)) => {
                if let Err(reason) = self.store.accept(&candidate) {
                    self.profile = self.store.profile().ok().flatten();
                    self.shared = None;
                    return Err(reason);
                }
                self.profile = Some(candidate.profile);
                self.shared = Some(candidate.folder);
                Ok("Mac saved. Sharing is off.".into())
            }
            (Request::Forget {}, Phase::Idle) => {
                self.profile = None;
                self.shared = None;
                self.video = Video::default();
                self.store.forget()?;
                Ok(
                    "Saved Mac and video settings removed. Reports and pairing credentials remain."
                        .into(),
                )
            }
            (
                Request::Review {
                    codec,
                    mbps,
                    fps,
                    clipboard,
                    administrator,
                    files,
                    images,
                    playback_audio,
                    while_open,
                },
                Phase::Idle,
            ) => self.review(Group::review(
                Video { codec, mbps, fps },
                clipboard,
                files,
                images,
                playback_audio,
                administrator,
                if while_open {
                    Availability::WhileOpen
                } else {
                    Availability::Bounded
                },
            )?),
            (Request::Start {}, Phase::Review(group)) => {
                self.store.remember(group.video)?;
                self.video = group.video;
                self.next(group)
            }
            (Request::Cancel {} | Request::Stop {}, _) => {
                Ok(if self.profile.is_some() { OFF } else { NO_MAC }.into())
            }
            _ => Err("No matching approval. Review again to continue."),
        }
    }

    fn complete(
        &mut self,
        group: Group,
        end: End,
        stopped: bool,
        copy_failed: bool,
    ) -> Result<String, &'static str> {
        self.complete_at(
            group,
            end,
            stopped,
            copy_failed,
            controller_now() - self.epoch,
        )
    }

    fn complete_at(
        &mut self,
        group: Group,
        end: End,
        stopped: bool,
        copy_failed: bool,
        now: Duration,
    ) -> Result<String, &'static str> {
        let boundary = match end {
            End::Disconnected => Boundary::CleanDisconnect,
            End::IdleTimeout => Boundary::IdleTimeout,
            End::Transient { .. } => Boundary::Transient,
            _ => Boundary::Unsafe,
        };
        // A shared-folder outage does not invalidate a verified local report.
        // Disable further copies rather than racing an abandoned network write.
        if copy_failed {
            self.shared = None;
        }
        if !stopped
            && (!copy_failed || group.sharing.remaining().is_none())
            && let Some(sharing) = group.sharing.after(boundary, now)
        {
            self.phase = Phase::Retry(Group {
                sharing,
                ..if matches!(end, End::Disconnected | End::Transient { admitted: true }) {
                    Group {
                        clipboard: None,
                        files: None,
                        images: None,
                        playback_audio: false,
                        administrator: false,
                        ..group
                    }
                } else {
                    group
                }
            });
            return Ok(if copy_failed {
                "Shared copy not confirmed. Continuing with local reports only. Stop ends access."
            } else if boundary == Boundary::Transient {
                "Connection interrupted. Waiting before restarting the listener. Stop ends access."
            } else {
                "Preparing a fresh listener. Stop ends access."
            }
            .into());
        }
        let reason = match end {
            End::Disconnected
            | End::IdleTimeout
            | End::Transient { .. }
            | End::ListenerInterrupted
                if stopped || copy_failed =>
            {
                OFF
            }
            End::Disconnected => "All approved sessions have ended. Review again to share.",
            End::IdleTimeout => "No Mac connected in time. Review again to share.",
            End::Transient { .. } => "Connection interrupted. Review again to share.",
            End::ListenerInterrupted => "Listener interrupted. See Last Listener.txt.",
            End::Failed(reason) => reason,
            End::Unconfirmed => {
                self.phase = Phase::Fatal;
                UNCONFIRMED
            }
        };
        if copy_failed {
            return Ok(format!(
                "{reason} Shared copy not confirmed. The local report is in {}. Import the profile again for shared reports.",
                self.store.local.display()
            ));
        }
        Ok(reason.into())
    }

    fn save_copy(
        &mut self,
        group: Group,
        stopped: bool,
        receipt: Receipt,
    ) -> Result<String, &'static str> {
        let end = receipt.end;
        let Some(dir) = self.shared.clone() else {
            return self.complete(group, end, stopped, false);
        };
        let Ok(job) = CopyJob::start(group, stopped, receipt, dir) else {
            return self.complete(group, end, stopped, true);
        };
        self.phase = Phase::Copy(job);
        Ok("Saved locally. Copying diagnostics to the selected folder.".into())
    }

    fn finish_copy(&mut self, stop: bool) -> Option<Result<String, &'static str>> {
        let Phase::Copy(job) = &self.phase else {
            unreachable!()
        };
        let result = job.done.try_recv();
        let pending = matches!(result, Err(TryRecvError::Empty));
        if pending && !stop && !job.time_left().is_zero() {
            return None;
        }
        let Phase::Copy(job) = mem::replace(&mut self.phase, Phase::Idle) else {
            unreachable!()
        };
        if pending {
            self.abandoned = Some(job.done);
        }
        Some(self.complete(
            job.group,
            job.end,
            stop || job.stopped,
            !matches!(result, Ok(Ok(()))),
        ))
    }

    fn take_due_retry(&mut self, now: Duration) -> Option<Group> {
        let Phase::Retry(group) = self.phase else {
            return None;
        };
        if !group.sharing.may_start(now, false) {
            return None;
        }
        self.phase = Phase::Idle;
        Some(group)
    }

    fn advance(&mut self) -> Option<Result<String, &'static str>> {
        match &mut self.phase {
            Phase::Host(group, session) => {
                let finished = session.finished();
                if session.advance() {
                    let message = match session.stage {
                        Stage::Ready if group.sharing.remaining().is_none() => {
                            "Connect on the Mac when ready. Stop ends access."
                        }
                        Stage::Ready => "Connect on the Mac within two minutes. Stop ends access.",
                        Stage::Connected => "Stop ends control and prevents reconnects.",
                        Stage::Saving => "Host exited. Saving local diagnostics.",
                        Stage::Starting | Stage::Stopping => unreachable!(),
                    };
                    return Some(Ok(message.into()));
                }
                if !finished {
                    return None;
                }
                let Phase::Host(group, session) = mem::replace(&mut self.phase, Phase::Idle) else {
                    unreachable!()
                };
                let stopped = session.stage == Stage::Stopping;
                Some(match session.finish() {
                    Ok(receipt) => self.save_copy(group, stopped, receipt),
                    Err(end) => self.complete(group, end, stopped, false),
                })
            }
            Phase::Copy(_) => self.finish_copy(false),
            Phase::Retry(_) => {
                let group = self.take_due_retry(controller_now() - self.epoch)?;
                Some(self.next(group))
            }
            _ => None,
        }
    }

    fn serve(
        &mut self,
        commands: Receiver<Result<Request, &'static str>>,
        out: &mut impl Write,
    ) -> io::Result<()> {
        loop {
            let result = if matches!(
                self.phase,
                Phase::Host(..) | Phase::Copy(_) | Phase::Retry(_)
            ) {
                match commands.recv_timeout(Duration::from_millis(50)) {
                    Ok(cmd) => self.request(cmd),
                    Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => match commands.try_recv() {
                        Ok(cmd) => self.request(cmd),
                        Err(TryRecvError::Disconnected) => break,
                        Err(TryRecvError::Empty) => match self.advance() {
                            Some(result) => result,
                            None => continue,
                        },
                    },
                }
            } else {
                let Ok(cmd) = commands.recv() else { break };
                self.request(cmd)
            };
            let message = result.as_deref().unwrap_or_else(|e| e);
            self.snapshot(message).send(out)?;
            if matches!(self.phase, Phase::Fatal) {
                break;
            }
        }
        Ok(())
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        // The UI closes its pipe rather than waiting for an acknowledgement.
        // Revoke first, reap and save locally. A previously approved copy may
        // finish within its normal deadline, but cannot hold the host open.
        let job = match mem::replace(&mut self.phase, Phase::Idle) {
            Phase::Host(group, mut session) => {
                session.stop();
                let (Ok(receipt), Some(dir)) = (session.finish(), self.shared.take()) else {
                    return;
                };
                let Ok(job) = CopyJob::start(group, true, receipt, dir) else {
                    return;
                };
                job
            }
            Phase::Copy(job) => job,
            _ => return,
        };
        let _ = job.done.recv_timeout(job.time_left());
    }
}

#[cfg(all(windows, target_arch = "aarch64"))]
pub(super) fn run() -> std::process::ExitCode {
    use super::{ordinary, panel};
    use std::{env, os::windows::io::AsRawHandle, process::ExitCode};
    use windows::Win32::{
        Foundation::{HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation},
        Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType},
    };

    fn pipe(stream: &impl AsRawHandle) -> bool {
        let handle = HANDLE(stream.as_raw_handle());
        // SAFETY: borrowed process stdio. Do not pass the UI's pipes through
        // to the host; its stdin and stdout are a separate protocol.
        unsafe {
            GetFileType(handle) == FILE_TYPE_PIPE
                && SetHandleInformation(handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)).is_ok()
        }
    }

    if !pipe(&io::stdin()) || !pipe(&io::stdout()) {
        return ExitCode::from(2);
    }
    let mut out = io::stdout().lock();
    let launch = || {
        if !ordinary::ordinary_process() {
            return Err("Open Union normally from Start, not as administrator.");
        }
        let local = env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .ok_or("Cannot locate local app data.")?
            .join("Union");
        let store = Store::open(local)?;
        let downloads = env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("Downloads"));
        let (tx, rx) = mpsc::sync_channel(1);
        thread::Builder::new()
            .spawn(move || requests(io::stdin().lock(), tx))
            .map_err(|_| "Cannot monitor the Union window.")?;
        let (controller, message) = Controller::open(store, downloads, || {
            ordinary::ordinary_process() && panel::single_internal()
        });
        Ok((controller, message, rx))
    };
    let (mut controller, message, rx) = match launch() {
        Ok(ready) => ready,
        Err(reason) => {
            let _ =
                Snapshot::new("fatal", reason, None, None, Video::default(), None).send(&mut out);
            return ExitCode::FAILURE;
        }
    };
    if controller.snapshot(message).send(&mut out).is_err()
        || controller.serve(rx, &mut out).is_err()
        || matches!(controller.phase, Phase::Fatal)
    {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
#[path = "controller/endurance.rs"]
mod endurance;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use store::tests::Setup;

    // Run the real framing, approvals and persistence with no native eligibility.
    fn transcript(setup: &Setup, commands: &[Value]) -> Vec<Value> {
        let (mut controller, message) =
            Controller::open(setup.store(), Some(setup.0.clone()), || false);
        let mut output = Vec::new();
        controller.snapshot(message).send(&mut output).unwrap();
        let mut input = Vec::new();
        for cmd in commands {
            serde_json::to_writer(&mut input, cmd).unwrap();
            input.extend_from_slice(b"\r\n");
        }
        let (tx, rx) = mpsc::sync_channel(commands.len());
        requests(input.as_slice(), tx);
        controller.serve(rx, &mut output).unwrap();
        serde_json::Deserializer::from_slice(&output)
            .into_iter::<Value>()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn import_requires_its_own_confirmation_before_replacing_a_saved_mac() {
        let setup = Setup::new("import-confirmation");
        let import = json!({"op":"import","path":setup.profile()});
        let cancel = json!({"op":"cancel"});
        let accept = json!({"op":"accept"});
        let snapshots = transcript(&setup, &[import.clone(), cancel.clone(), accept.clone()]);
        assert_eq!(snapshots[1]["state"], "import");
        assert_eq!(snapshots[2]["mac"], "");
        assert_eq!(snapshots[3]["pin"], "");
        assert!(setup.store().profile().unwrap().is_none());

        let first = transcript(&setup, &[import.clone(), accept.clone()]);
        let original = &first[2]["pin"];
        assert_eq!(first[2]["state"], "idle");
        assert_eq!(first[2]["reports"], json!(setup.0));
        let other = Setup::new("substitute-mac");
        let replacement = store::Import::read(&other.profile(), &other.0).unwrap();
        store::save(
            &setup.0,
            "mac.union-peer",
            &std::fs::read(other.0.join("mac.union-peer")).unwrap(),
        )
        .unwrap();
        store::save(
            &setup.0,
            "Desktop.json",
            &serde_json::to_vec(&replacement.profile).unwrap(),
        )
        .unwrap();
        let second = transcript(&setup, &[import, cancel, accept]);
        assert_ne!(second[1]["pin"], *original);
        assert_eq!(second[2]["pin"], *original);
        assert_eq!(second[3]["pin"], *original);
        assert_eq!(second[3]["reports"], "");
    }

    #[test]
    fn incomplete_forget_allows_cleanup_but_never_starts_with_an_unverified_mac() {
        let setup = Setup::new("incomplete-forget");
        let store = setup.store();
        store
            .accept(&Import::read(&setup.profile(), &setup.0).unwrap())
            .unwrap();
        let blocked = store.local.join("Video.json");
        std::fs::create_dir(&blocked).unwrap();
        drop(store);
        let forget = json!({"op":"forget"});
        let failed = transcript(&setup, std::slice::from_ref(&forget));
        assert_eq!(failed[1]["saved"], true);
        assert_eq!(failed[1]["mac"], "");
        assert_eq!(failed[1]["state"], "idle");
        std::fs::remove_dir(&blocked).unwrap();
        let remaining = setup.store().local.join("Video.json");
        std::fs::write(&remaining, b"unreadable").unwrap();
        let retry = transcript(&setup, &[forget]);
        assert_eq!(retry[0]["saved"], true);
        assert_eq!(retry[1]["saved"], false);
        assert!(!remaining.exists());
    }

    #[test]
    fn only_confirmed_video_is_remembered_and_start_cannot_replay() {
        let setup = Setup::new("review-confirmation");
        let review = json!({"op":"review","codec":"hevc","mbps":16,"fps":30,"clipboard":"to-windows","files":"both","images":"to-mac","playback_audio":true,"while_open":true,"administrator":true});
        let start = json!({"op":"start"});
        let results = transcript(
            &setup,
            &[
                json!({"op":"import","path":setup.profile()}),
                json!({"op":"accept"}),
                review.clone(),
                json!({"op":"cancel"}),
                start.clone(),
            ],
        );
        assert_eq!(results[3]["state"], "review");
        let consent = results[3]["message"].as_str().unwrap();
        assert!(consent.contains("passwords"));
        assert!(consent.contains("default output"));
        assert!(consent.contains("while this window stays open"));
        assert!(consent.contains("Windows Trial.txt"));
        assert!(consent.contains("already run as administrator"));
        assert!(consent.contains("HEVC · 16 Mbps · 30 fps"));
        assert_eq!(results[4]["administrator"], false);
        assert!(results[4]["clipboard"].is_null());
        assert_eq!(results[4]["playback_audio"], false);
        assert_eq!(results[5]["state"], "idle");
        assert_eq!(setup.store().video().unwrap(), Video::default());

        let approved = transcript(&setup, &[review, start.clone(), start]);
        assert_eq!(approved[1]["reports"], "");
        assert_eq!(approved[1]["administrator"], true);
        assert_eq!(approved[1]["clipboard"], "to-windows");
        assert_eq!(approved[1]["images"], "to-mac");
        assert_eq!(approved[1]["files"], "both");
        assert_eq!(approved[1]["playback_audio"], true);
        assert_eq!(approved[2]["state"], "idle");
        assert!(approved[2]["clipboard"].is_null());
        assert_eq!(approved[2]["administrator"], false);
        assert_ne!(approved[2]["message"], approved[3]["message"]);
        let reopened = transcript(&setup, &[json!({"op":"forget"})]);
        assert_eq!(reopened[0]["codec"], "hevc");
        assert_eq!(reopened[0]["mbps"], 16);
        assert_eq!(reopened[0]["fps"], 30);
        assert_eq!(reopened[0]["administrator"], false);
        assert!(reopened[0]["clipboard"].is_null());
        assert!(reopened[0]["images"].is_null());
        assert!(reopened[0]["files"].is_null());
        assert_eq!(reopened[0]["playback_audio"], false);
        assert_eq!(reopened[1]["mac"], "");
        let store = setup.store();
        assert_eq!(store.video().unwrap(), Video::default());
        assert!(store.profile().unwrap().is_none());
    }

    #[test]
    fn truncated_and_extra_field_requests_cannot_grant_control() {
        for invalid in [
            br#"{"op":"start"}"#.as_slice(),
            b"{\"op\":\"start\",\"clipboard\":true}\n",
            b"{\"op\":\"review\",\"codec\":\"h264\",\"mbps\":24,\"fps\":60}\n",
            b"{\"op\":\"review\",\"codec\":\"h264\",\"mbps\":24,\"fps\":60,\"clipboard\":false,\"administrator\":false}\n",
            b"{\"op\":\"review\",\"codec\":\"h264\",\"mbps\":24,\"fps\":60,\"clipboard\":true,\"administrator\":true}\n",
        ] {
            let (tx, rx) = mpsc::sync_channel(1);
            requests(invalid, tx);
            assert!(rx.recv().unwrap().is_err());
        }
    }

    #[test]
    fn stop_or_owner_eof_wins_over_due_retry_and_admission_spends_clipboard() {
        let setup = Setup::new("cancel-retry");
        for end in [
            End::IdleTimeout,
            End::Disconnected,
            End::Transient { admitted: true },
        ] {
            for eof in [false, true] {
                let (mut controller, _) =
                    Controller::open(setup.store(), None, || panic!("must not start"));
                let group = Group::review(
                    Video::default(),
                    Some(ClipboardDirections::ToMac),
                    Some(ClipboardDirections::Both),
                    Some(ClipboardDirections::ToWindows),
                    true,
                    true,
                    Availability::WhileOpen,
                )
                .unwrap();
                controller.complete(group, end, false, false).unwrap();
                let retry = controller.snapshot("");
                let permitted =
                    matches!(end, End::IdleTimeout | End::Transient { admitted: false });
                assert_eq!(retry.clipboard.is_some(), permitted);
                assert_eq!(retry.files.is_some(), permitted);
                assert_eq!(retry.images.is_some(), permitted);
                assert_eq!(retry.playback_audio, permitted);
                assert_eq!(retry.administrator, permitted);
                let Phase::Retry(group) = &mut controller.phase else {
                    panic!("retry not scheduled")
                };
                group.sharing = union_core::availability::Sharing::new(Availability::WhileOpen);
                let (tx, rx) = mpsc::sync_channel(1);
                if !eof {
                    tx.send(Ok(Request::Stop {})).unwrap();
                }
                drop(tx);
                controller.serve(rx, &mut Vec::new()).unwrap();
                if !eof {
                    assert!(matches!(controller.phase, Phase::Idle));
                }
            }
        }
    }

    #[test]
    fn stop_during_a_failed_shared_copy_ends_the_group_and_clears_the_destination() {
        let setup = Setup::new("bad-copy");
        let (mut controller, _) = Controller::open(setup.store(), None, || false);
        controller.shared = Some(setup.profile()); // A file, never a directory.
        let group = Group::review(
            Video::default(),
            Some(ClipboardDirections::ToMac),
            None,
            None,
            false,
            true,
            Availability::WhileOpen,
        )
        .unwrap();
        controller
            .save_copy(
                group,
                false,
                Receipt {
                    end: End::Disconnected,
                    shared_name: "Windows Trial.txt",
                    log: b"admitted".to_vec(),
                },
            )
            .unwrap();
        let result = controller.request(Ok(Request::Stop {})).unwrap();
        let snapshot = controller.snapshot(&result);
        assert_eq!(snapshot.state, "idle");
        assert!(!snapshot.administrator);
        assert!(snapshot.clipboard.is_none());
        assert_eq!(snapshot.reports, "");
        assert!(snapshot.message.contains("not confirmed"));
        if let Some(job) = controller.abandoned.take() {
            assert!(job.recv().unwrap().is_err());
        }
    }
}
