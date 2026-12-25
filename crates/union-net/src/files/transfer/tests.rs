use super::*;
use std::{
    fs, io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

const BOTH: Directions = Directions {
    send: true,
    receive: true,
};
static SERIAL: AtomicU64 = AtomicU64::new(0);

pub(in crate::files) struct Temp(pub(in crate::files) PathBuf);
impl Temp {
    pub(in crate::files) fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "union-test-transfer-{}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

pub(in crate::files) struct Demo {
    manifest: Manifest,
    source: PathBuf,
}
impl Demo {
    pub(in crate::files) fn new(root: &Path, contents: &[u8]) -> Self {
        let source = root.join("résumé");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("plain"), contents).unwrap();
        fs::write(source.join("empty"), []).unwrap();
        let entries = vec![
            Entry {
                id: 1,
                parent: 0,
                name: "résumé".into(),
                kind: Kind::Directory,
                bytes: 0,
            },
            Entry {
                id: 2,
                parent: 1,
                name: "plain".into(),
                kind: Kind::File,
                bytes: contents.len() as u64,
            },
            Entry {
                id: 3,
                parent: 1,
                name: "empty".into(),
                kind: Kind::File,
                bytes: 0,
            },
        ];
        Self {
            manifest: Manifest::validate(entries, contents.len() as u64).unwrap(),
            source,
        }
    }
}
impl Source for Demo {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    fn open(&self, file: u32) -> io::Result<Box<dyn ReadSource>> {
        let e = self.manifest.entry(file).unwrap();
        Ok(Box::new(Checked(
            fs::File::open(self.source.join(&e.name))?,
            e.bytes,
        )))
    }
    fn verify(&self) -> io::Result<()> {
        Ok(())
    }
}
struct Checked(fs::File, u64);
impl Read for Checked {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.0.read(b)
    }
}
impl ReadSource for Checked {
    fn verify(&self) -> io::Result<()> {
        if self.0.metadata()?.len() != self.1 {
            return Err(io::Error::other("changed"));
        }
        Ok(())
    }
}

struct Stage {
    path: PathBuf,
    committed: bool,
    full: bool,
    writes: Arc<AtomicUsize>,
}
impl Destination for Stage {
    fn create_directory(&mut self, entry: &Entry) -> io::Result<()> {
        fs::create_dir(self.path.join(&entry.name))
    }
    fn create_file(&mut self, entry: &Entry) -> io::Result<Box<dyn WriteDestination>> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        let file = fs::File::create_new(self.path.join("résumé").join(&entry.name))?;
        if self.full {
            Ok(Box::new(FullDisk))
        } else {
            Ok(Box::new(file))
        }
    }
    fn commit(mut self: Box<Self>) -> io::Result<Vec<PathBuf>> {
        self.committed = true;
        Ok(vec![self.path.join("résumé")])
    }
}
impl Drop for Stage {
    fn drop(&mut self) {
        if !self.committed {
            fs::remove_dir_all(&self.path).unwrap();
        }
    }
}

struct FullDisk;
impl Write for FullDisk {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "synthetic disk full",
        ))
    }
    fn flush(&mut self) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "synthetic disk full",
        ))
    }
}
impl WriteDestination for FullDisk {
    fn durable_close(mut self: Box<Self>) -> io::Result<()> {
        self.flush()
    }
}

fn receive(from: &mut FileEngine, to: &mut FileEngine) {
    to.inbound(Record::decode(from.outbound().encode()).unwrap())
        .unwrap();
}
fn offer(source: Demo) -> (FileEngine, FileEngine, u64) {
    let (mut tx, mut rx) = (FileEngine::new(BOTH), FileEngine::new(BOTH));
    let id = tx.send(Box::new(source)).unwrap();
    for _ in 0..3 {
        receive(&mut tx, &mut rx);
    }
    assert_eq!(rx.offer().unwrap().id, id);
    (tx, rx, id)
}
pub(in crate::files) fn stage(
    rx: &mut FileEngine,
    id: u64,
    path: PathBuf,
    full: bool,
) -> Arc<AtomicUsize> {
    let writes = Arc::new(AtomicUsize::new(0));
    let output = writes.clone();
    rx.accept(id, |_| {
        fs::create_dir(&path)?;
        Ok(Box::new(Stage {
            path,
            committed: false,
            full,
            writes: output,
        }))
    })
    .unwrap();
    writes
}

// Drive paired engine turns on virtual time, with real staging but only a few
// MiB of synthetic data. No socket, listener or native clipboard is involved.
async fn slow_copy(hard_limit: bool) {
    let scratch = Temp::new();
    let turn = Duration::from_secs(29);
    let worst_copy_at_15_ms = Duration::from_millis(15 * (Limits::BYTES / Limits::CHUNK as u64));
    let lifetime = Duration::from_secs(4 * 60 * 60);
    let target = if hard_limit {
        lifetime
    } else {
        worst_copy_at_15_ms
    };
    let turns = (target.as_secs() / turn.as_secs()) as usize + 1;
    let bytes = vec![19; turns * Limits::CHUNK];
    let (mut tx, mut rx, id) = offer(Demo::new(&scratch.0, &bytes));
    let path = scratch.0.join("copy");
    stage(&mut rx, id, path.clone(), false);
    receive(&mut rx, &mut tx);
    for _ in 1..turns {
        tokio::time::advance(turn).await;
        receive(&mut tx, &mut rx);
        receive(&mut rx, &mut tx);
        assert_eq!(tx.upload().phase, Phase::Copying);
        assert_eq!(rx.download().phase, Phase::Copying);
    }
    let remaining = target - turn * (turns as u32 - 1);
    tokio::time::advance(remaining).await;
    receive(&mut tx, &mut rx);
    receive(&mut rx, &mut tx);
    if hard_limit {
        assert_eq!(tx.upload().phase, Phase::Cancelled);
        assert_eq!(rx.download().phase, Phase::Cancelled);
        assert!(rx.received().is_none());
        assert!(!path.exists());
    } else {
        // Two FileEnd records (including the empty file), then Finish.
        for _ in 0..3 {
            tokio::time::advance(turn).await;
            receive(&mut tx, &mut rx);
            receive(&mut rx, &mut tx);
        }
        assert_eq!(tx.upload().phase, Phase::Verified);
        assert_eq!(
            fs::read(rx.received().unwrap()[0].join("plain")).unwrap(),
            bytes
        );
    }
    assert_eq!(fs::read(scratch.0.join("résumé/plain")).unwrap(), bytes);
}

#[tokio::test(start_paused = true)]
async fn file_clipboard_progress_survives_old_cutoff_but_not_hard_limit() {
    slow_copy(false).await;
    slow_copy(true).await;
}

#[tokio::test(start_paused = true)]
async fn file_clipboard_idle_and_stale_records_cannot_extend_approval_or_copy() {
    let scratch = Temp::new();
    let (mut tx, mut rx, id) = offer(Demo::new(&scratch.0, b"small"));
    tokio::time::advance(REVIEW).await;
    assert!(
        rx.accept(id, |_| panic!("expired offer opened staging"))
            .is_err()
    );
    tx.inbound(Record::Accept(id)).unwrap();
    assert_eq!(tx.upload().phase, Phase::Cancelled);

    let scratch = Temp::new();
    let (mut tx, mut rx, id) = offer(Demo::new(&scratch.0, b"small"));
    // Use a non-first offer ID so stale records are valid but must have no effect.
    rx.cancel_download();
    receive(&mut rx, &mut tx);
    let scratch2 = Temp::new();
    let new = tx.send(Box::new(Demo::new(&scratch2.0, b"small"))).unwrap();
    for _ in 0..3 {
        receive(&mut tx, &mut rx);
    }
    let path = scratch2.0.join("copy");
    let writes = stage(&mut rx, new, path.clone(), false);
    receive(&mut rx, &mut tx);
    // Producing a chunk is not an acknowledgment, and the receiver has not
    // seen it yet. Idle turns and old-offer traffic cannot keep either alive.
    for _ in 0..2 {
        tokio::time::advance(Duration::from_secs(10)).await;
        rx.inbound(Record::Chunk {
            offer: id,
            file: 2,
            data: vec![1],
        })
        .unwrap();
        rx.inbound(Record::Idle).unwrap();
        tx.inbound(Record::Idle).unwrap();
    }
    let chunk = tx.outbound();
    assert!(matches!(chunk, Record::Chunk { .. }));
    tokio::time::advance(Duration::from_secs(10)).await;
    rx.inbound(chunk).unwrap();
    tx.inbound(Record::Idle).unwrap();
    assert_eq!(tx.upload().phase, Phase::Cancelled);
    assert_eq!(rx.download().phase, Phase::Cancelled);
    assert_eq!(writes.load(Ordering::Relaxed), 0);
    assert!(!path.exists());
}

#[test]
fn file_clipboard_verified_copy_preserves_source_and_directory_roots() {
    let temp = Temp::new();
    let bytes: Vec<_> = (0..Limits::CHUNK * 2 + 7).map(|i| (i * 19) as u8).collect();
    let source = Demo::new(&temp.0, &bytes);
    let original = source.source.clone();
    let (mut tx, mut rx, id) = offer(source);
    assert!(
        rx.accept(id + 1, |_| panic!("wrong ID opened a stage"))
            .is_err()
    );
    assert!(tx.outbound().idle());
    stage(&mut rx, id, temp.0.join("copy"), false);
    receive(&mut rx, &mut tx);
    for _ in 0..5 {
        receive(&mut tx, &mut rx);
        assert!(rx.received().is_none());
    }
    receive(&mut tx, &mut rx);
    let roots = rx.received().unwrap();
    assert_eq!(roots, &[temp.0.join("copy/résumé")]);
    assert_eq!(fs::read(roots[0].join("plain")).unwrap(), bytes);
    assert_eq!(fs::read(original.join("plain")).unwrap(), bytes);
    assert_eq!(fs::metadata(roots[0].join("empty")).unwrap().len(), 0);
    receive(&mut rx, &mut tx);
    assert_eq!(tx.upload().phase, Phase::Verified);
    rx.cancel_download();
    assert!(rx.take_received().unwrap()[0].is_dir());
}

#[test]
fn file_clipboard_invalid_payload_and_disconnect_remove_only_incomplete_stage() {
    for case in [
        "overrun",
        "wrong-file",
        "hash",
        "short",
        "early-finish",
        "disk-full",
        "cancel",
        "disconnected",
        "source-changed",
    ] {
        let temp = Temp::new();
        let original = Demo::new(&temp.0, b"abc");
        let source = original.source.join("plain");
        let (mut tx, mut rx, id) = offer(original);
        let path = temp.0.join("incomplete");
        let writes = stage(&mut rx, id, path.clone(), case == "disk-full");
        receive(&mut rx, &mut tx);
        match case {
            "overrun" => {
                rx.inbound(Record::Chunk {
                    offer: id,
                    file: 2,
                    data: vec![0; 4],
                })
                .unwrap();
                assert_eq!(writes.load(Ordering::Relaxed), 0);
            }
            "wrong-file" => {
                assert!(
                    rx.inbound(Record::Chunk {
                        offer: id,
                        file: 3,
                        data: vec![0; 1]
                    })
                    .is_err()
                );
                assert_eq!(writes.load(Ordering::Relaxed), 0);
            }
            "hash" => {
                receive(&mut tx, &mut rx);
                rx.inbound(Record::FileEnd {
                    offer: id,
                    file: 2,
                    hash: [0; 32],
                })
                .unwrap();
            }
            "short" => {
                rx.inbound(Record::FileEnd {
                    offer: id,
                    file: 2,
                    hash: [0; 32],
                })
                .unwrap();
                assert_eq!(writes.load(Ordering::Relaxed), 0);
            }
            "early-finish" => {
                rx.inbound(Record::Finish(id)).unwrap();
            }
            "disk-full" => receive(&mut tx, &mut rx),
            "cancel" => {
                receive(&mut tx, &mut rx);
                rx.cancel_download();
                assert!(!path.exists());
            }
            "disconnected" => receive(&mut tx, &mut rx),
            "source-changed" => {
                fs::write(&source, b"xy").unwrap();
                receive(&mut tx, &mut rx);
                assert_eq!(tx.upload().phase, Phase::Failed);
                assert_eq!(rx.download().phase, Phase::Cancelled);
            }
            _ => unreachable!(),
        }
        assert!(rx.received().is_none());
        drop(rx);
        assert!(!path.exists(), "{case}");
        assert_eq!(
            fs::read(&source).unwrap(),
            if case == "source-changed" {
                &b"xy"[..]
            } else {
                &b"abc"[..]
            }
        );
    }
}

#[test]
fn file_clipboard_rejects_unapproved_data_and_incomplete_or_corrupt_manifest() {
    for abort in ["no-approval", "wrong-digest", "missing-page"] {
        let temp = Temp::new();
        let mut rx = FileEngine::new(BOTH);
        let mut tx = FileEngine::new(BOTH);
        let id = tx.send(Box::new(Demo::new(&temp.0, b"abc"))).unwrap();
        receive(&mut tx, &mut rx);
        match abort {
            "no-approval" => {
                receive(&mut tx, &mut rx);
                receive(&mut tx, &mut rx);
                assert!(
                    rx.inbound(Record::Chunk {
                        offer: id,
                        file: 2,
                        data: b"abc".to_vec()
                    })
                    .is_err()
                );
            }
            "wrong-digest" => {
                receive(&mut tx, &mut rx);
                rx.inbound(Record::End {
                    offer: id,
                    hash: [0; 32],
                })
                .unwrap();
                assert!(rx.offer().is_none());
            }
            "missing-page" => {
                let _ = tx.outbound();
                receive(&mut tx, &mut rx);
                assert!(rx.offer().is_none());
            }
            _ => unreachable!(),
        }
        assert!(
            rx.accept(id, |_| panic!("unverified offer created files"))
                .is_err()
        );
    }
}
