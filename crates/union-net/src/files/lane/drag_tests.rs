use super::*;
use crate::{
    InputLab,
    files::{
        Destination, Entry, Kind, Limits, Manifest, ReadSource, Source, WriteDestination,
        drag::DragCopy, transfer::tests::Temp,
    },
};
use std::{
    fs,
    io::{self, Read},
    num::NonZeroU64,
    path::{Path, PathBuf},
};
use union_core::drag::Gesture;

const SEND: Directions = Directions {
    send: true,
    receive: false,
};
const RECEIVE: Directions = Directions {
    send: false,
    receive: true,
};

struct Selection {
    root: PathBuf,
    manifest: Manifest,
}

const SYNTHETIC: &[u8] = b"drag copy\n";
const NESTED: [u8; Limits::CHUNK + 1] = [41; Limits::CHUNK + 1];

impl Selection {
    fn new(root: &Path) -> Self {
        fs::create_dir(root.join("資料")).unwrap();
        fs::write(root.join("résumé.txt"), SYNTHETIC).unwrap();
        fs::write(root.join("資料/part"), NESTED).unwrap();
        let entries = [
            (1, 0, "résumé.txt", Kind::File, SYNTHETIC.len()),
            (2, 0, "資料", Kind::Directory, 0),
            (3, 2, "part", Kind::File, NESTED.len()),
        ]
        .map(|(id, parent, name, kind, bytes)| Entry {
            id,
            parent,
            name: name.into(),
            kind,
            bytes: bytes as u64,
        });
        Self {
            root: root.into(),
            manifest: Manifest::validate(entries.into(), (SYNTHETIC.len() + NESTED.len()) as u64)
                .unwrap(),
        }
    }
}

impl Source for Selection {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    fn open(&self, id: u32) -> io::Result<Box<dyn ReadSource>> {
        let path = match id {
            1 => "résumé.txt",
            3 => "資料/part",
            _ => unreachable!(),
        };
        let file = fs::File::open(self.root.join(path))?;
        let size = file.metadata()?.len();
        Ok(Box::new(Reader(file, size)))
    }
    fn verify(&self) -> io::Result<()> {
        if fs::read(self.root.join("résumé.txt"))? == SYNTHETIC
            && fs::read(self.root.join("資料/part"))? == NESTED
        {
            Ok(())
        } else {
            Err(io::Error::other("source changed"))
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
            Err(io::Error::other("source changed"))
        }
    }
}

struct Stage {
    root: PathBuf,
    keep: bool,
}
impl Destination for Stage {
    fn create_directory(&mut self, entry: &Entry) -> io::Result<()> {
        assert_eq!(entry.parent, 0);
        fs::create_dir(self.root.join(&entry.name))
    }
    fn create_file(&mut self, entry: &Entry) -> io::Result<Box<dyn WriteDestination>> {
        let parent = match entry.parent {
            0 => self.root.clone(),
            2 => self.root.join("資料"),
            _ => unreachable!(),
        };
        Ok(Box::new(fs::File::create_new(parent.join(&entry.name))?))
    }
    fn commit(mut self: Box<Self>) -> io::Result<Vec<PathBuf>> {
        self.keep = true;
        Ok(vec![self.root.join("résumé.txt"), self.root.join("資料")])
    }
}
impl Drop for Stage {
    fn drop(&mut self) {
        if !self.keep {
            fs::remove_dir_all(&self.root).unwrap();
        }
    }
}

#[tokio::test(start_paused = true)]
async fn drag_copy_rejects_clipboard_consent_and_no_second_lane_is_granted() {
    for drag_on_host in [false, true] {
        let lab = InputLab::new_interactive().unwrap();
        let (host, viewer) = lab.pair().await.unwrap();
        let (hd, vd) = (host.data(), viewer.data());
        assert!(hd.drag_copy(Directions::default()).is_none());
        let (mut h, mut v) = if drag_on_host {
            (
                hd.drag_copy(SEND).unwrap(),
                vd.file_sharing(RECEIVE).unwrap(),
            )
        } else {
            (
                hd.file_sharing(SEND).unwrap(),
                vd.drag_copy(RECEIVE).unwrap(),
            )
        };
        assert!(hd.drag_copy(RECEIVE).is_none());
        assert!(vd.file_sharing(SEND).is_none());
        let (host_result, viewer_result) = tokio::join!(h.negotiate(), v.negotiate());
        assert!(host_result.is_err());
        assert!(matches!(viewer_result, Err(FileError::Protocol)));
        drop((h, v, host, viewer));
        lab.shutdown().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn drag_copy_uses_the_file_engine_for_real_roots_in_each_direction() {
    for (from_host, cut) in [(true, false), (false, false), (true, true), (false, true)] {
        let lab = InputLab::new_interactive().unwrap();
        let (host, viewer) = lab.pair().await.unwrap();
        let (source, destination) = if from_host {
            (host.data(), viewer.data())
        } else {
            (viewer.data(), host.data())
        };
        let (src, dst) = (
            source.drag_copy(SEND).unwrap(),
            destination.drag_copy(RECEIVE).unwrap(),
        );
        let scope = src.drag_info().unwrap();
        let gesture = Gesture {
            session: scope.session,
            generation: scope.generation,
            serial: NonZeroU64::MIN,
        };
        let stale = Gesture {
            generation: gesture.generation + 1,
            ..gesture
        };
        let (mut src, mut dst) =
            tokio::try_join!(DragCopy::negotiate(src), DragCopy::negotiate(dst)).unwrap();
        let (original, receiving) = (Temp::new(), Temp::new());
        let stage = receiving.0.join("private");
        let sent = src
            .offer_selection(gesture, Box::new(Selection::new(&original.0)))
            .unwrap();
        for _ in 0..3 {
            tokio::try_join!(src.exchange(|| true), dst.exchange(|| true)).unwrap();
        }
        let preview = dst.pending().unwrap();
        assert_eq!(preview.manifest.entries().len(), 3);
        assert_eq!(
            preview.manifest.bytes(),
            (SYNTHETIC.len() + NESTED.len()) as u64
        );
        assert!(!stage.exists());
        assert!(
            dst.accept(stale, sent.offer, |_| panic!(
                "stale acceptance opened the stage"
            ))
            .is_err()
        );
        let received = dst
            .accept(gesture, sent.offer, |_| {
                fs::create_dir(&stage)?;
                Ok(Box::new(Stage {
                    root: stage.clone(),
                    keep: false,
                }))
            })
            .unwrap();
        assert!(dst.begin_native(received, gesture).is_none());
        for _ in 0..3 {
            tokio::try_join!(src.exchange(|| true), dst.exchange(|| true)).unwrap();
        }
        assert!(dst.progress().1.bytes > 0);
        if cut {
            assert!(!dst.request_drop(received, gesture));
            assert!(!stage.exists());
            assert!(src.exchange(|| true).await.is_err());
            assert!(dst.begin_native(received, gesture).is_none());
        } else {
            for _ in 0..15 {
                tokio::try_join!(src.exchange(|| true), dst.exchange(|| true)).unwrap();
                if src.progress().0.phase == crate::files::Phase::Verified {
                    break;
                }
            }
            assert!(dst.begin_native(received, stale).is_none());
            let roots = dst.begin_native(received, gesture).unwrap();
            assert_eq!(roots, [stage.join("résumé.txt"), stage.join("資料")]);
            assert_eq!(fs::read(&roots[0]).unwrap(), SYNTHETIC);
            assert_eq!(fs::read(roots[1].join("part")).unwrap(), NESTED);
            assert!(!dst.request_drop(received, stale));
            assert!(dst.request_drop(received, gesture));
            assert!(dst.finish(received));
            assert!(!dst.finish(received));
            assert!(src.release_source(sent, gesture));
        }
        assert_eq!(fs::read(original.0.join("résumé.txt")).unwrap(), SYNTHETIC);
        assert_eq!(fs::read(original.0.join("資料/part")).unwrap(), NESTED);
        drop((src, dst, host, viewer));
        lab.shutdown().await.unwrap();
    }
}
