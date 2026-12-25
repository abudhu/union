//! A real authenticated file lane and real STA-local COM, without DoDragDrop,
//! a shell target, clipboard, ordinary session input or a bound socket.
use std::{
    fs,
    io::{self, Read},
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use union_core::{
    clipboard::Directions,
    drag::{Gesture, Position},
};
use union_net::{
    InputLab,
    files::{
        Destination, Entry, Kind, Manifest, Phase, ReadSource, Source, WriteDestination,
        drag::DragCopy,
    },
};
use windows::Win32::{
    Foundation::{DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, E_FAIL, S_OK},
    Storage::FileSystem::GetDriveTypeW,
    System::{
        Ole::{DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_MOVE, DROPEFFECT_SCROLL},
        SystemServices::MODIFIERKEYS_FLAGS,
        WindowsProgramming::DRIVE_FIXED,
    },
    UI::WindowsAndMessaging::{
        GWLP_USERDATA, GetWindowLongPtrW, IsWindowVisible, SetWindowLongPtrW,
    },
};
use windows_core::PCWSTR;

use crate::{Window, drag};

const SEND: Directions = Directions {
    send: true,
    receive: false,
};
const RECEIVE: Directions = Directions {
    send: false,
    receive: true,
};
const FILE: &str = "fixture.txt";
const DIR: &str = "directory";
const NESTED: &str = "entry.txt";
const FIRST: &[u8] = b"disposable top-level file\n";
const SECOND: &[u8] = b"disposable nested file\n";

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let resolved = std::env::temp_dir().canonicalize().unwrap();
        let text = resolved.to_str().unwrap();
        let text = text.strip_prefix(r"\\?\").unwrap_or(text);
        assert_eq!(
            text.as_bytes().get(1..3),
            Some(b":\\".as_slice()),
            "local drive-letter TEMP required"
        );
        let drive = text.encode_utf16().take(3).chain([0]).collect::<Vec<_>>();
        // SAFETY: the string is a local drive-root candidate with its own NUL terminator.
        assert_eq!(
            unsafe { GetDriveTypeW(PCWSTR(drive.as_ptr())) },
            DRIVE_FIXED
        );
        let path = Path::new(text).join(format!(
            "union-ole-{}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

struct Selected {
    root: PathBuf,
    manifest: Manifest,
}
impl Selected {
    fn new(root: PathBuf) -> Self {
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join(DIR)).unwrap();
        fs::write(root.join(FILE), FIRST).unwrap();
        fs::write(root.join(DIR).join(NESTED), SECOND).unwrap();
        let entries = [
            (1, 0, FILE, Kind::File, FIRST.len()),
            (2, 0, DIR, Kind::Directory, 0),
            (3, 2, NESTED, Kind::File, SECOND.len()),
        ]
        .map(|(id, parent, name, kind, bytes)| Entry {
            id,
            parent,
            name: name.into(),
            kind,
            bytes: bytes as u64,
        });
        let manifest =
            Manifest::validate(entries.into(), (FIRST.len() + SECOND.len()) as u64).unwrap();
        Self { root, manifest }
    }
}
impl Source for Selected {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    fn open(&self, id: u32) -> io::Result<Box<dyn ReadSource>> {
        let (path, expected) = match id {
            1 => (self.root.join(FILE), FIRST),
            3 => (self.root.join(DIR).join(NESTED), SECOND),
            _ => return Err(io::Error::other("not a file in the fixture")),
        };
        Ok(Box::new(Reader(
            fs::File::open(path)?,
            expected.len() as u64,
        )))
    }
    fn verify(&self) -> io::Result<()> {
        if fs::read(self.root.join(FILE))? == FIRST
            && fs::read(self.root.join(DIR).join(NESTED))? == SECOND
        {
            Ok(())
        } else {
            Err(io::Error::other("fixture source changed"))
        }
    }
}
struct Reader(fs::File, u64);
impl Read for Reader {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        self.0.read(data)
    }
}
impl ReadSource for Reader {
    fn verify(&self) -> io::Result<()> {
        if self.0.metadata()?.len() == self.1 {
            Ok(())
        } else {
            Err(io::Error::other("fixture size changed"))
        }
    }
}

struct Stage {
    root: PathBuf,
    verified: bool,
}
impl Destination for Stage {
    fn create_directory(&mut self, entry: &Entry) -> io::Result<()> {
        fs::create_dir(self.root.join(&entry.name))
    }
    fn create_file(&mut self, entry: &Entry) -> io::Result<Box<dyn WriteDestination>> {
        let parent = match entry.parent {
            0 => self.root.clone(),
            2 => self.root.join(DIR),
            _ => return Err(io::Error::other("not a fixture directory")),
        };
        Ok(Box::new(fs::File::create_new(parent.join(&entry.name))?))
    }
    fn commit(mut self: Box<Self>) -> io::Result<Vec<PathBuf>> {
        self.verified = true;
        Ok(vec![self.root.join(FILE), self.root.join(DIR)])
    }
}
impl Drop for Stage {
    fn drop(&mut self) {
        if !self.verified {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

/// Apply to actual owned HWND storage and read it back; this is a local
/// fixture marker, not a cursor move or an Explorer target simulation.
fn mark(window: &Window, position: Position) -> drag::Target {
    let encoded = u32::from(position.x) << 16 | u32::from(position.y);
    // SAFETY: this test is the STA owner of the never-shown window and its
    // GWLP_USERDATA slot. No pointer is stored and no input is posted.
    let observed = unsafe {
        SetWindowLongPtrW(window.0, GWLP_USERDATA, encoded as isize);
        GetWindowLongPtrW(window.0, GWLP_USERDATA) as u32
    };
    drag::Target {
        window: window.0,
        position: Position {
            x: (observed >> 16) as u16,
            y: observed as u16,
        },
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum End {
    Authorized,
    CancelBeforeData,
    PeerCancel,
    NativeEscape,
    StaleGeneration,
    RevokedAdmission,
    TargetDestroyed,
    PositionLost,
    CopyLost,
    LateDecision,
    OwnerDropped,
}

#[tokio::test(start_paused = true)]
async fn drag_copy_authenticated_lane_to_offscreen_ole_objects() {
    for end in [
        End::Authorized,
        End::CancelBeforeData,
        End::PeerCancel,
        End::NativeEscape,
        End::StaleGeneration,
        End::RevokedAdmission,
        End::TargetDestroyed,
        End::PositionLost,
        End::CopyLost,
        End::LateDecision,
        End::OwnerDropped,
    ] {
        exercise(end).await;
    }
}

async fn exercise(end: End) {
    let scratch = Scratch::new();
    let _sta = drag::OleSta::enter().unwrap();
    let mut target = Some(Window::offscreen());
    let hwnd = target.as_ref().unwrap().0;
    // SAFETY: owned hidden fixture window. Never activate or inspect the desktop.
    assert!(!unsafe { IsWindowVisible(hwnd) }.as_bool());
    let lab = InputLab::new_interactive().unwrap();
    let (host, mac) = lab.pair().await.unwrap();
    let host_lane = host.data().drag_copy(RECEIVE).unwrap();
    let permit = host_lane.permit();
    let info = host.info();
    let source = Gesture {
        session: info.session,
        generation: info.generation,
        serial: NonZeroU64::new(73).unwrap(),
    };
    let local = Gesture {
        serial: NonZeroU64::MIN,
        ..source
    };
    let (mut send, mut receive) = tokio::try_join!(
        DragCopy::negotiate(mac.data().drag_copy(SEND).unwrap()),
        DragCopy::negotiate(host_lane),
    )
    .unwrap();
    let original = scratch.0.join("source");
    let staged = scratch.0.join("verified");
    let sent = send
        .offer_selection(source, Box::new(Selected::new(original.clone())))
        .unwrap();
    for _ in 0..3 {
        tokio::try_join!(send.exchange(|| true), receive.exchange(|| true)).unwrap();
    }
    let (binding, preview) = receive.pending().unwrap();
    assert_eq!(binding.source, source);
    assert_eq!(binding.offer, sent.offer);
    assert_eq!(preview.manifest.entries().len(), 3);
    let accepted = receive
        .accept(local, binding, |_| {
            fs::create_dir(&staged)?;
            Ok(Box::new(Stage {
                root: staged.clone(),
                verified: false,
            }))
        })
        .unwrap();
    assert!(receive.begin_native(accepted, local).is_none());
    for _ in 0..20 {
        tokio::try_join!(send.exchange(|| true), receive.exchange(|| true)).unwrap();
        if send.progress().0.phase == Phase::Verified {
            break;
        }
    }
    assert_eq!(send.progress().0.phase, Phase::Verified);
    assert!(!send.source_ready(sent, source));
    let mut native = Some(drag::LaneDrop::prepare(receive, accepted, local).unwrap());
    let ole = native.as_ref().unwrap();
    ole.observe(local, None);
    let (data, adapter) = (ole.data.clone(), ole.source.clone());
    let raw_up = MODIFIERKEYS_FLAGS(0);
    // SAFETY: actual Union-owned STA interfaces, called directly without a shell or pointer.
    unsafe {
        assert_eq!(
            adapter.GiveFeedback(DROPEFFECT_COPY),
            DRAGDROP_S_USEDEFAULTCURSORS
        );
        assert_eq!(adapter.QueryContinueDrag(false, raw_up), S_OK);
        assert_eq!(data.GetData(&drag::format()).err().unwrap().code(), E_FAIL);
    }
    tokio::try_join!(send.exchange(|| true), ole.exchange(|| true)).unwrap();
    assert!(
        !send.source_ready(sent, source),
        "copy feedback before position is insufficient"
    );
    let position = Position { x: 700, y: 3100 };
    assert!(send.update_position(sent, source, position));
    tokio::try_join!(send.exchange(|| true), ole.exchange(|| true)).unwrap();
    assert!(ole.apply_position(|received| {
        assert_eq!(received, position);
        Some(mark(target.as_ref().unwrap(), received))
    }));
    // SAFETY: same STA; the status is reported to our own source, never to a shell window.
    unsafe {
        assert_eq!(
            adapter.GiveFeedback(DROPEFFECT_MOVE),
            DRAGDROP_S_USEDEFAULTCURSORS
        );
    }
    tokio::try_join!(send.exchange(|| true), ole.exchange(|| true)).unwrap();
    assert!(
        !send.source_ready(sent, source),
        "Move feedback is not Copy readiness"
    );
    // SAFETY: actual local source callback, distinct from the later drop decision.
    unsafe {
        assert_eq!(
            adapter.GiveFeedback(DROPEFFECT(DROPEFFECT_COPY.0 | DROPEFFECT_SCROLL.0)),
            DRAGDROP_S_USEDEFAULTCURSORS
        );
        assert_eq!(adapter.QueryContinueDrag(false, raw_up), S_OK);
    }
    tokio::try_join!(send.exchange(|| true), ole.exchange(|| true)).unwrap();
    assert!(send.source_ready(sent, source));
    assert!(send.release_source(sent, source, Some(position)));
    // SAFETY: an ordered wire release is still absent at the destination.
    assert_eq!(unsafe { adapter.QueryContinueDrag(false, raw_up) }, S_OK);
    tokio::try_join!(send.exchange(|| true), ole.exchange(|| true)).unwrap();

    match end {
        End::Authorized | End::CancelBeforeData => (),
        End::PeerCancel => {
            send.cancel();
            tokio::try_join!(send.exchange(|| true), ole.exchange(|| true)).unwrap();
        }
        End::NativeEscape => {
            // SAFETY: explicit local cancellation in the owned COM source.
            assert_eq!(
                unsafe { adapter.QueryContinueDrag(true, raw_up) },
                DRAGDROP_S_CANCEL
            );
        }
        End::StaleGeneration => ole.observe(
            Gesture {
                generation: local.generation + 1,
                ..local
            },
            Some(drag::Target {
                window: hwnd,
                position,
            }),
        ),
        End::RevokedAdmission => permit.revoke(),
        End::TargetDestroyed => {
            drop(target.take());
        }
        End::PositionLost => ole.observe(
            local,
            Some(mark(
                target.as_ref().unwrap(),
                Position { x: 701, ..position },
            )),
        ),
        End::CopyLost => {
            // SAFETY: direct callback on the owned source, never an OLE shell call.
            unsafe {
                assert_eq!(
                    adapter.GiveFeedback(DROPEFFECT_MOVE),
                    DRAGDROP_S_USEDEFAULTCURSORS
                );
            }
        }
        End::LateDecision => tokio::time::advance(Duration::from_secs(3)).await,
        End::OwnerDropped => {
            drop(native.take());
        }
    }
    // SAFETY: the retained interfaces are still on their creating STA, even
    // when the lane/target owner has been revoked. No OS event is synthesized.
    let receipt = unsafe { adapter.QueryContinueDrag(false, raw_up) };
    if matches!(end, End::Authorized | End::CancelBeforeData) {
        assert_eq!(receipt, DRAGDROP_S_DROP);
        if end == End::CancelBeforeData {
            send.cancel();
        } else {
            let expected = vec![staged.join(FILE), staged.join(DIR)];
            assert_eq!(drag::paths(&data).unwrap(), expected);
            assert_eq!(fs::read(&expected[0]).unwrap(), FIRST);
            assert_eq!(fs::read(expected[1].join(NESTED)).unwrap(), SECOND);
            // SAFETY: rereading the real COM source must not produce a second native drop.
            assert_eq!(unsafe { adapter.QueryContinueDrag(false, raw_up) }, S_OK);
        }
        tokio::try_join!(
            send.exchange(|| true),
            native.as_ref().unwrap().exchange(|| true)
        )
        .unwrap();
        if end == End::CancelBeforeData {
            // The late data callback must observe wire cancellation directly;
            // do not run another DropSource callback to revoke it first.
            assert!(drag::paths(&data).is_none());
        }
    } else {
        assert_eq!(receipt, DRAGDROP_S_CANCEL, "{end:?}");
        assert!(drag::paths(&data).is_none(), "{end:?}");
    }
    // No shell was called and decoding HDROP is not a destination outcome.
    assert_eq!(send.take_outcome(sent), None);
    assert_eq!(fs::read(original.join(FILE)).unwrap(), FIRST);
    assert_eq!(fs::read(original.join(DIR).join(NESTED)).unwrap(), SECOND);
    drop(native);
    // SAFETY: retained callbacks after owner teardown cannot publish anything.
    unsafe {
        assert_eq!(data.GetData(&drag::format()).err().unwrap().code(), E_FAIL);
        assert_eq!(data.QueryGetData(&drag::format()), E_FAIL);
        assert_eq!(adapter.QueryContinueDrag(false, raw_up), DRAGDROP_S_CANCEL);
    }
    drop((adapter, data, send, host, mac));
    lab.shutdown().await.unwrap();
}
