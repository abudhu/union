//! Bounded bridge between the optional file worker and native UI. Commands
//! and progress contain no clipboard text or paths supplied by the peer.
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
};

use super::{
    FileEngine, FileLane, Phase, Snapshot,
    tree::{self, NativeTree},
};
use union_core::clipboard::Directions;

#[derive(Default, Clone)]
pub struct View {
    pub directions: Option<Directions>,
    pub upload: Snapshot,
    pub download: Snapshot,
    pub offer: Option<Review>,
    pub received: Option<Arc<[PathBuf]>>,
    pub unavailable: bool,
    pub read_failed: bool,
}

#[derive(Clone, Copy)]
pub struct Review {
    pub id: u64,
    pub entries: usize,
    pub roots: usize,
    pub bytes: u64,
}

pub fn can_send(phase: Phase) -> bool {
    !matches!(
        phase,
        Phase::Manifest | Phase::AwaitingApproval | Phase::Copying
    )
}

/// Fixed wording and aggregate counts only; no peer-supplied text.
pub fn label(view: &View, allowed: bool, local_error: bool) -> (String, u32) {
    if view.unavailable || !allowed {
        return ("File clipboard unavailable for this session.".into(), 0);
    }
    let Some(dirs) = view.directions else {
        return ("Waiting for matching file sharing permission…".into(), 0);
    };
    let summary = |s: Snapshot| match s.phase {
        Phase::Idle => "Ready".into(),
        Phase::Manifest => "Reviewing file list…".into(),
        Phase::AwaitingApproval => "Awaiting approval".into(),
        Phase::Copying => format!("{} / {} bytes", s.bytes, s.total),
        Phase::Verified => "Verified copy".into(),
        Phase::Cancelled => "Cancelled or declined".into(),
        Phase::Failed => "Copy failed".into(),
    };
    let mut status = format!(
        "Send: {}   •   Receive: {}",
        summary(view.upload),
        summary(view.download)
    );
    if let Some(o) = view.offer {
        status.push_str(&format!(
            "\nAccept {} copied item(s), {} entries, {} bytes into Union Received Files?",
            o.roots, o.entries, o.bytes
        ));
    } else if view.received.is_some() {
        status.push_str(
            "\nVerified files ready. Put them on the clipboard, then paste in your folder.",
        );
    } else if local_error || view.read_failed {
        status.push_str("\nClipboard, selection, or file limit prevented the operation.");
    }
    let send_busy = !can_send(view.upload.phase);
    let receive_busy = !can_send(view.download.phase);
    let flags = u32::from(dirs.send && !send_busy)
        | (u32::from(dirs.receive && view.offer.is_some()) << 1)
        | (u32::from(send_busy) << 2)
        | (u32::from(receive_busy) << 3)
        | (u32::from(dirs.receive && view.received.is_some()) << 4);
    (status, flags)
}

pub enum Command {
    Send(Vec<PathBuf>),
    Accept(u64),
    CancelUpload,
    CancelDownload,
    Published,
}

struct Shared {
    stop: AtomicBool,
    view: Mutex<View>,
}

pub struct Controls {
    shared: Arc<Shared>,
    actions: SyncSender<Command>,
}
pub struct Operator {
    shared: Arc<Shared>,
    actions: Receiver<Command>,
}

pub fn channel() -> (Controls, Operator) {
    let shared = Arc::new(Shared {
        stop: AtomicBool::new(false),
        view: Mutex::new(View::default()),
    });
    let (send, receive) = mpsc::sync_channel(1);
    (
        Controls {
            shared: shared.clone(),
            actions: send,
        },
        Operator {
            shared,
            actions: receive,
        },
    )
}

impl Controls {
    pub fn view(&self) -> View {
        self.shared.view.lock().unwrap().clone()
    }
    pub fn command(&self, cmd: Command) -> bool {
        self.actions.try_send(cmd).is_ok()
    }
    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Release);
    }
}

impl Drop for Controls {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Operator {
    pub async fn run(self, mut lane: FileLane, tree: impl NativeTree, allowed: impl Fn() -> bool) {
        let gate = || !self.shared.stop.load(Ordering::Acquire) && allowed();
        let negotiated = tokio::select! {
            result = lane.negotiate() => result.ok(),
            () = async {
                while gate() { tokio::time::sleep(std::time::Duration::from_millis(40)).await; }
            } => None,
        };
        if let Some(directions) = negotiated.filter(|_| gate()) {
            let mut engine = FileEngine::new(directions);
            let mut view = View {
                directions: Some(directions),
                ..View::default()
            };
            while lane.is_live() && gate() {
                if let Ok(action) = self.actions.try_recv() {
                    match action {
                        Command::Send(paths)
                            if directions.send && can_send(engine.upload().phase) =>
                        {
                            view.read_failed = match tree::select(tree, paths) {
                                Ok(source) if gate() && lane.is_live() => {
                                    engine.send(source).is_err()
                                }
                                _ => true,
                            };
                        }
                        Command::Accept(id) if directions.receive => {
                            let _ = engine.accept(id, |_| tree::stage(tree));
                        }
                        Command::CancelUpload => engine.cancel_upload(),
                        Command::CancelDownload => engine.cancel_download(),
                        Command::Published => {
                            engine.take_received();
                            view.received = None;
                        }
                        Command::Send(_) | Command::Accept(_) => (),
                    }
                }
                let live = tokio::select! {
                    result = lane.exchange(&mut engine, gate) => result.is_ok(),
                    () = async {
                        while gate() { tokio::time::sleep(std::time::Duration::from_millis(40)).await; }
                    } => false,
                };
                if !live {
                    break;
                }
                view.upload = engine.upload();
                view.download = engine.download();
                view.offer = engine.offer().map(|offer| Review {
                    id: offer.id,
                    entries: offer.manifest.entries().len(),
                    roots: offer
                        .manifest
                        .entries()
                        .iter()
                        .filter(|e| e.parent == 0)
                        .count(),
                    bytes: offer.manifest.bytes(),
                });
                if view.received.is_none() {
                    view.received = engine.received().map(Arc::from);
                }
                *self.shared.view.lock().unwrap() = view.clone();
            }
        }
        // The engine drops before peers can observe retirement/status.
        *self.shared.view.lock().unwrap() = View {
            unavailable: true,
            ..View::default()
        };
    }
}
