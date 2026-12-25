use super::*;

#[path = "../../tests/drag/build.rs"]
mod native_probe;
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    num::NonZeroU64,
    os::unix::fs::{PermissionsExt, symlink},
    process::{Child, ChildStdout, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};
use union_core::drag::{Gesture, Outcome};
use union_net::{
    InputLab,
    files::{Entry, Phase, drag::DragCopy, tree},
};

#[derive(Clone, Copy)]
struct Scratch(u64);
impl Scratch {
    fn create() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let value = Self(NEXT.fetch_add(1, Ordering::Relaxed));
        fs::create_dir(value.path()).unwrap();
        value
    }
    fn path(self) -> PathBuf {
        fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("union-files-{}-{}", std::process::id(), self.0))
    }
}
struct Clean(Scratch);
impl Drop for Clean {
    fn drop(&mut self) {
        fs::remove_dir_all(self.0.path()).unwrap();
    }
}
impl NativeTree for Scratch {
    fn absolute(self, p: &Path) -> io::Result<File> {
        Mac.absolute(p)
    }
    fn inbox(self) -> io::Result<(PathBuf, File)> {
        let p = self.path().join("inbox");
        Ok((p.clone(), Mac.absolute(&p)?))
    }
    fn child(self, d: &File, n: &str, o: Open) -> io::Result<File> {
        Mac.child(d, n, o)
    }
    fn stat(self, f: &File) -> io::Result<Stat> {
        Mac.stat(f)
    }
    fn names(self, d: &File, n: usize) -> io::Result<Vec<String>> {
        Mac.names(d, n)
    }
    fn remove(self, d: &File, n: &str, k: Kind) -> io::Result<()> {
        Mac.remove(d, n, k)
    }
}

#[test]
fn file_clipboard_mac_native_no_follow_exclusive_create_and_mutation() {
    let t = Scratch::create();
    let _cleanup = Clean(t);
    let root = t.path();
    fs::create_dir(root.join("inbox")).unwrap();
    let source = root.join("résumé");
    fs::create_dir(&source).unwrap();
    let bytes = source.join("資料");
    fs::write(&bytes, b"alpha").unwrap();
    fs::set_permissions(&bytes, fs::Permissions::from_mode(0o400)).unwrap();
    let picked = tree::select(t, vec![source.clone()]).unwrap();
    let mut body = Vec::new();
    let mut file = picked.open(2).unwrap();
    std::io::Read::read_to_end(&mut file, &mut body).unwrap();
    assert_eq!(body, b"alpha");
    file.verify().unwrap();
    assert_eq!(
        fs::metadata(&bytes).unwrap().permissions().mode() & 0o777,
        0o400
    );
    fs::set_permissions(&bytes, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&bytes, b"omega").unwrap();
    assert!(file.verify().is_err());
    assert!(picked.verify().is_err());
    let link = source.join("link");
    symlink(root.join("inbox"), &link).unwrap();
    assert!(tree::select(t, vec![source]).is_err());
    assert!(Mac.absolute(&link).is_err());

    let mut stage = tree::stage(t).unwrap();
    let e = Entry {
        id: 1,
        parent: 0,
        name: "not overwritten".into(),
        kind: Kind::File,
        bytes: 0,
    };
    stage.create_file(&e).unwrap().durable_close().unwrap();
    assert!(stage.create_file(&e).is_err());
    drop(stage);
    assert!(fs::read_dir(root.join("inbox")).unwrap().next().is_none());
}

struct PromiseProbe {
    child: Child,
    output: BufReader<ChildStdout>,
}

impl PromiseProbe {
    fn start(executable: &Path, roots: &[PathBuf], target: &Path) -> Self {
        let mut child = Command::new(executable)
            .arg("--staged")
            .args(roots)
            .arg(target)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut probe = Self { child, output };
        probe.expect("prepared\n");
        probe
    }

    fn expect(&mut self, receipt: &str) {
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        assert_eq!(line, receipt);
    }

    fn resolve_item(&mut self, authorized: bool) {
        self.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(if authorized { b"commit\n" } else { b"cancel\n" })
            .unwrap();
        self.expect(if authorized {
            "copied\n"
        } else {
            "cancelled\n"
        });
    }
}

impl Drop for PromiseProbe {
    fn drop(&mut self) {
        // If a test assertion interrupts the handshake, no native callback
        // may outlive its private fixture.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test(start_paused = true)]
async fn drag_copy_authenticated_lane_to_offscreen_appkit_promises() {
    let t = Scratch::create();
    let _cleanup = Clean(t);
    let root = t.path();
    fs::create_dir(root.join("inbox")).unwrap();
    let file = root.join("file.txt");
    let dir = root.join("folder");
    let payload = vec![0x71; union_net::files::Limits::CHUNK + 1];
    fs::create_dir(&dir).unwrap();
    fs::write(&file, b"small file\n").unwrap();
    fs::write(dir.join("entry.bin"), &payload).unwrap();
    let binary = root.join("drag-promise-pipe");
    native_probe::compile("tests/drag/offscreen.m", &binary);

    // Cancel before consuming the release, between Finder's requests, or
    // not at all. A completed item must not be deleted by later cancellation.
    for expected_items in 0..=2 {
        let target = root.join(format!("target-{expected_items}"));
        fs::create_dir(&target).unwrap();
        let lab = InputLab::new_interactive().unwrap();
        let (host, viewer) = lab.pair().await.unwrap();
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
            DragCopy::negotiate(
                host.data()
                    .drag_copy(union_core::clipboard::Directions {
                        send: true,
                        receive: false
                    })
                    .unwrap()
            ),
            DragCopy::negotiate(
                viewer
                    .data()
                    .drag_copy(union_core::clipboard::Directions {
                        send: false,
                        receive: true
                    })
                    .unwrap()
            ),
        )
        .unwrap();
        let ticket = send
            .offer_selection(
                source,
                tree::select(t, vec![file.clone(), dir.clone()]).unwrap(),
            )
            .unwrap();
        for _ in 0..3 {
            tokio::try_join!(send.exchange(|| true), receive.exchange(|| true)).unwrap();
        }
        let (binding, offer) = receive.pending().unwrap();
        assert_eq!(binding.source, source);
        assert_eq!(binding.offer, ticket.offer);
        assert_eq!(offer.manifest.entries().len(), 3);
        let accepted = receive.accept(local, binding, |_| tree::stage(t)).unwrap();
        for _ in 0..20 {
            tokio::try_join!(send.exchange(|| true), receive.exchange(|| true)).unwrap();
            if send.progress().0.phase == Phase::Verified {
                break;
            }
        }
        assert_eq!(send.progress().0.phase, Phase::Verified);
        assert!(!send.source_ready(ticket, source));
        assert_eq!(send.take_outcome(ticket), None);
        let mut native = PromiseProbe::start(
            &binary,
            receive.begin_native(accepted, local).unwrap(),
            &target,
        );
        assert!(receive.native_ready(accepted, local));
        assert!(!receive.request_drop(accepted, local));
        assert!(fs::read_dir(&target).unwrap().next().is_none());
        tokio::try_join!(send.exchange(|| true), receive.exchange(|| true)).unwrap();
        assert!(send.source_ready(ticket, source));
        assert!(send.release_source(ticket, source, None));
        assert!(!receive.request_drop(accepted, local));
        tokio::try_join!(send.exchange(|| true), receive.exchange(|| true)).unwrap();
        if expected_items == 0 {
            send.cancel();
            tokio::try_join!(send.exchange(|| true), receive.exchange(|| true)).unwrap();
        }
        let authorized = receive.request_drop(accepted, local);
        assert_eq!(authorized, expected_items > 0);
        native.resolve_item(authorized);
        if expected_items == 1 {
            send.cancel();
            tokio::try_join!(send.exchange(|| true), receive.exchange(|| true)).unwrap();
        }
        native.resolve_item(authorized && !receive.is_cancelled());
        assert!(native.child.wait().unwrap().success());
        assert_eq!(fs::read_dir(&target).unwrap().count(), expected_items);
        if expected_items > 0 {
            assert_eq!(fs::read(target.join("file.txt")).unwrap(), b"small file\n");
        }
        if expected_items == 2 {
            assert_eq!(fs::read(target.join("folder/entry.bin")).unwrap(), payload);
            assert!(receive.finish(accepted, local, Outcome::Copied));
            tokio::try_join!(send.exchange(|| true), receive.exchange(|| true)).unwrap();
            assert_eq!(send.take_outcome(ticket), Some(Outcome::Copied));
        } else {
            assert!(receive.is_cancelled());
            assert!(!receive.finish(accepted, local, Outcome::Copied));
            assert_eq!(send.take_outcome(ticket), None);
        }
        assert_eq!(fs::read(&file).unwrap(), b"small file\n");
        assert_eq!(fs::read(dir.join("entry.bin")).unwrap(), payload);
        drop((host, viewer, send, receive));
        lab.shutdown().await.unwrap();
    }
}
