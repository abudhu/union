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
use union_core::drag::Ticket;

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

#[derive(Clone, Copy)]
enum End {
    Copied,
    TargetFailed,
    CancelWhileStaging,
    EarlyRelease,
    NoInitialPosition,
    BeforePositionApplied,
    ChangedDropPoint,
    StaleApproval,
    ConflictingGesture,
    LateSource,
    LateTarget,
    CancelAfterRelease,
    Revoked,
    GenerationChanged,
    Disconnected,
}

async fn turn(src: &mut DragCopy, dst: &mut DragCopy) {
    tokio::try_join!(src.exchange(|| true), dst.exchange(|| true)).unwrap();
}

async fn probe(from_host: bool, end: End) {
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
    let permit = dst.permit();
    let (scope, origin) = src.drag_info().unwrap();
    let sender = Gesture {
        session: scope.session,
        generation: scope.generation,
        serial: NonZeroU64::new(101).unwrap(),
    };
    let receiver = Gesture {
        serial: NonZeroU64::new(7).unwrap(),
        ..sender
    };
    let stale = Gesture {
        generation: receiver.generation + 1,
        ..receiver
    };
    let (mut src, mut dst) =
        tokio::try_join!(DragCopy::negotiate(src), DragCopy::negotiate(dst)).unwrap();
    let (original, receiving) = (Temp::new(), Temp::new());
    let stage = receiving.0.join("private");
    let target = receiving.0.join("native-target");
    let sent = src
        .offer_selection(sender, Box::new(Selection::new(&original.0)))
        .unwrap();
    for _ in 0..3 {
        turn(&mut src, &mut dst).await;
    }
    let (binding, preview) = dst.pending().unwrap();
    assert_eq!(
        binding,
        Binding {
            source: sender,
            offer: sent.offer,
            origin
        }
    );
    assert_eq!(preview.id, sent.offer.get());
    assert_eq!(preview.manifest.entries().len(), 3);
    assert_eq!(
        preview.manifest.bytes(),
        (SYNTHETIC.len() + NESTED.len()) as u64
    );
    assert!(!stage.exists());
    if matches!(end, End::StaleApproval) {
        assert!(
            dst.accept(stale, binding, |_| panic!("stale review opened staging"))
                .is_err()
        );
        turn(&mut src, &mut dst).await;
        assert!(src.is_cancelled() && dst.is_cancelled());
        assert!(!stage.exists());
        lab.shutdown().await.unwrap();
        return;
    }
    let received = dst
        .accept(receiver, binding, |_| {
            fs::create_dir(&stage)?;
            Ok(Box::new(Stage {
                root: stage.clone(),
                keep: false,
            }))
        })
        .unwrap();
    assert_ne!(sent.gesture, received.gesture);
    assert!(dst.begin_native(received, receiver).is_none());
    if matches!(end, End::CancelWhileStaging) {
        for _ in 0..3 {
            turn(&mut src, &mut dst).await;
        }
        assert!(dst.progress().1.bytes > 0);
        src.cancel(); // generic release, leave, or escape
        turn(&mut src, &mut dst).await;
        assert!(dst.is_cancelled());
        assert!(!stage.exists());
        assert!(dst.begin_native(received, receiver).is_none());
        assert!(!dst.request_drop(received, receiver));
    } else {
        for _ in 0..15 {
            turn(&mut src, &mut dst).await;
            if src.progress().0.phase == crate::files::Phase::Verified {
                break;
            }
        }
        assert_eq!(src.progress().0.phase, crate::files::Phase::Verified);
        assert_eq!(src.take_outcome(sent), None);
        assert!(!src.source_ready(sent, sender));
        assert!(!dst.request_drop(received, receiver));
        let roots = dst.begin_native(received, receiver).unwrap().to_vec();
        assert_eq!(roots, [stage.join("résumé.txt"), stage.join("資料")]);
        assert_eq!(fs::read(&roots[0]).unwrap(), SYNTHETIC);
        assert_eq!(fs::read(roots[1].join("part")).unwrap(), NESTED);
        assert!(
            !dst.request_drop(received, receiver),
            "staging is not publication authority"
        );
        assert!(!dst.finish(received, receiver, Outcome::Copied));
        let early = matches!(end, End::NoInitialPosition | End::BeforePositionApplied);
        if !from_host {
            assert!(!dst.native_ready(received, receiver));
            if !matches!(end, End::NoInitialPosition) {
                let first = Position { x: 30, y: 50 };
                assert!(src.update_position(sent, sender, first));
                turn(&mut src, &mut dst).await;
                assert!(!dst.native_ready(received, receiver));
                if !matches!(end, End::BeforePositionApplied) {
                    assert!(dst.apply_position(received, receiver, |position| position == first));
                }
            }
        }
        assert_eq!(dst.native_ready(received, receiver), !early);
        assert!(
            !src.source_ready(sent, sender),
            "ready is a wire event, not shared state"
        );
        assert!(!target.exists());
        if early || matches!(end, End::EarlyRelease) {
            assert!(!src.release_source(sent, sender, None));
            // Competing ready and cancel records cannot revive this gesture.
            turn(&mut src, &mut dst).await;
            assert!(src.is_cancelled() && dst.is_cancelled());
            assert!(!dst.request_drop(received, receiver));
            assert_eq!(src.take_outcome(sent), None);
        } else {
            let latest = Position {
                x: u16::MAX,
                y: 400,
            };
            if from_host {
                assert!(!src.update_position(sent, sender, latest));
            } else {
                // The next client turn supersedes the destination's queued
                // readiness before it can reply. Only the new point can rearm it.
                assert!(src.update_position(sent, sender, Position { x: 0, y: 0 }));
                assert!(src.update_position(sent, sender, latest));
                turn(&mut src, &mut dst).await;
                assert!(!src.source_ready(sent, sender));
                assert!(!dst.native_ready(received, receiver));
                assert!(dst.apply_position(received, receiver, |position| position == latest));
                assert!(!dst.apply_position(received, receiver, |_| panic!("position replay")));
                assert!(dst.native_ready(received, receiver));
            }
            turn(&mut src, &mut dst).await;
            assert!(src.source_ready(sent, sender));
            assert!(!dst.request_drop(received, receiver));
            let drop_at = (!from_host).then_some(latest);
            if matches!(end, End::ChangedDropPoint) {
                let moved = Position { x: 0, ..latest };
                assert!(!src.release_source(sent, sender, Some(moved)));
                assert!(!src.release_source(sent, sender, drop_at));
                turn(&mut src, &mut dst).await;
                assert!(src.is_cancelled() && dst.is_cancelled());
                assert!(!dst.request_drop(received, receiver));
                assert!(!target.exists());
                lab.shutdown().await.unwrap();
                return;
            }
            assert!(src.release_source(sent, sender, drop_at));
            assert!(!src.release_source(sent, sender, drop_at));
            assert!(!dst.request_drop(received, receiver));
            if matches!(end, End::LateSource) {
                sleep(TURN).await;
            }
            turn(&mut src, &mut dst).await;
            assert_eq!(src.take_outcome(sent), None);
            match end {
                End::Copied | End::TargetFailed => {
                    assert!(dst.request_drop(received, receiver));
                    assert!(!dst.request_drop(received, receiver));
                    let outcome = if matches!(end, End::Copied) {
                        fs::create_dir(&target).unwrap();
                        fs::copy(&roots[0], target.join("résumé.txt")).unwrap();
                        fs::create_dir(target.join("資料")).unwrap();
                        fs::copy(roots[1].join("part"), target.join("資料/part")).unwrap();
                        assert_eq!(fs::read(target.join("résumé.txt")).unwrap(), SYNTHETIC);
                        assert_eq!(fs::read(target.join("資料/part")).unwrap(), NESTED);
                        Outcome::Copied
                    } else {
                        Outcome::Failed
                    };
                    assert!(dst.finish(received, receiver, outcome));
                    assert!(!dst.finish(received, receiver, outcome));
                    assert_eq!(src.take_outcome(sent), None);
                    turn(&mut src, &mut dst).await;
                    let unrelated = Ticket {
                        gesture: receiver,
                        ..sent
                    };
                    assert_eq!(src.take_outcome(unrelated), None);
                    assert_eq!(src.take_outcome(sent), Some(outcome));
                    assert_eq!(src.take_outcome(sent), None);
                    if !from_host && matches!(end, End::Copied) {
                        let fresh = Temp::new();
                        let sender = Gesture {
                            serial: NonZeroU64::new(sender.serial.get() + 1).unwrap(),
                            ..sender
                        };
                        let receiver = Gesture {
                            serial: NonZeroU64::new(receiver.serial.get() + 1).unwrap(),
                            ..receiver
                        };
                        let sent = src
                            .offer_selection(sender, Box::new(Selection::new(&fresh.0)))
                            .unwrap();
                        for _ in 0..3 {
                            turn(&mut src, &mut dst).await;
                        }
                        let (binding, _) = dst.pending().unwrap();
                        let stage = receiving.0.join("private-second");
                        let received = dst
                            .accept(receiver, binding, |_| {
                                fs::create_dir(&stage)?;
                                Ok(Box::new(Stage {
                                    root: stage.clone(),
                                    keep: false,
                                }))
                            })
                            .unwrap();
                        for _ in 0..15 {
                            turn(&mut src, &mut dst).await;
                            if src.progress().0.phase == crate::files::Phase::Verified {
                                break;
                            }
                        }
                        assert!(dst.begin_native(received, receiver).is_some());
                        assert!(!dst.apply_position(received, receiver, |_| panic!(
                            "previous offer replay"
                        )));
                        assert!(!dst.native_ready(received, receiver));
                        turn(&mut src, &mut dst).await;
                        assert!(!src.source_ready(sent, sender));
                        assert!(!src.release_source(sent, sender, drop_at));
                        turn(&mut src, &mut dst).await;
                        assert!(!dst.request_drop(received, receiver));
                    }
                }
                End::ConflictingGesture => {
                    assert!(!dst.request_drop(received, sender));
                    assert!(!dst.request_drop(received, receiver));
                    turn(&mut src, &mut dst).await;
                    assert!(src.is_cancelled());
                }
                End::LateSource | End::LateTarget => {
                    if matches!(end, End::LateTarget) {
                        sleep(TURN).await;
                    }
                    assert!(!dst.request_drop(received, receiver));
                    turn(&mut src, &mut dst).await;
                    assert!(src.is_cancelled() && dst.is_cancelled());
                }
                End::CancelAfterRelease => {
                    src.cancel();
                    turn(&mut src, &mut dst).await;
                    assert!(!dst.request_drop(received, receiver));
                    assert!(src.is_cancelled() && dst.is_cancelled());
                    assert_eq!(src.take_outcome(sent), None);
                }
                End::GenerationChanged => {
                    source.fence_generation(stale.generation);
                    destination.fence_generation(stale.generation);
                    assert!(!dst.request_drop(received, receiver));
                    assert!(src.is_cancelled() && dst.is_cancelled());
                }
                End::Revoked => {
                    permit.revoke();
                    assert!(!dst.request_drop(received, receiver));
                    assert!(dst.exchange(|| true).await.is_err());
                    assert!(src.exchange(|| true).await.is_err());
                }
                End::Disconnected => {
                    lab.shutdown().await.unwrap();
                    assert!(!dst.request_drop(received, receiver));
                    assert!(src.is_cancelled() && dst.is_cancelled());
                }
                _ => unreachable!(),
            }
        }
    }
    assert_eq!(target.exists(), matches!(end, End::Copied));
    assert_eq!(fs::read(original.0.join("résumé.txt")).unwrap(), SYNTHETIC);
    assert_eq!(fs::read(original.0.join("資料/part")).unwrap(), NESTED);
    drop((src, dst, host, viewer));
    lab.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn drag_copy_transfers_both_directions_and_reports_real_target_outcome() {
    for direction in [true, false] {
        probe(direction, End::Copied).await;
        probe(direction, End::TargetFailed).await;
    }
}

#[tokio::test(start_paused = true)]
async fn drag_copy_early_late_stale_and_cancelled_authority_never_publishes() {
    probe(false, End::NoInitialPosition).await;
    probe(false, End::BeforePositionApplied).await;
    probe(false, End::ChangedDropPoint).await;
    for end in [
        End::CancelWhileStaging,
        End::EarlyRelease,
        End::StaleApproval,
        End::ConflictingGesture,
        End::LateSource,
        End::LateTarget,
        End::CancelAfterRelease,
        End::Revoked,
        End::GenerationChanged,
        End::Disconnected,
    ] {
        for direction in [true, false] {
            probe(direction, end).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn drag_copy_wire_rejects_reordered_and_mismatched_release() {
    for (wrong_offer, wrong_generation) in [(false, false), (true, false), (false, true)] {
        let lab = InputLab::new_interactive().unwrap();
        let (host, viewer) = lab.pair().await.unwrap();
        let mut src = viewer.data().drag_copy(SEND).unwrap();
        let dst = host.data().drag_copy(RECEIVE).unwrap();
        let (scope, origin) = src.drag_info().unwrap();
        let (_, mut dst) = tokio::try_join!(src.negotiate(), DragCopy::negotiate(dst)).unwrap();
        let pipe = src.stream.as_mut().unwrap();
        let binding = Binding {
            source: Gesture {
                session: scope.session,
                generation: scope.generation,
                serial: NonZeroU64::MIN,
            },
            offer: NonZeroU64::MIN,
            origin,
        };
        let bind = Turn {
            file: Record::Begin {
                offer: binding.offer.get(),
                count: 1,
                bytes: 1,
            },
            signal: Some(Signal {
                binding,
                event: Event::Bind,
            }),
        };
        let ((), ()) = tokio::try_join!(
            async {
                write_turn(pipe, scope.generation, 0, Purpose::DragCopy, bind).await?;
                assert!(read_turn(pipe, scope, 0, Purpose::DragCopy).await?.idle());
                Ok(())
            },
            dst.exchange(|| true)
        )
        .unwrap();
        let release = Turn {
            file: Record::Idle,
            signal: Some(Signal {
                binding: if wrong_offer {
                    Binding {
                        offer: NonZeroU64::new(2).unwrap(),
                        ..binding
                    }
                } else {
                    binding
                },
                event: Event::Release,
            }),
        };
        let (sent, received) = tokio::join!(
            write_turn(
                pipe,
                scope.generation + u64::from(wrong_generation),
                1,
                Purpose::DragCopy,
                release
            ),
            dst.exchange(|| true),
        );
        sent.unwrap();
        assert!(matches!(received, Err(FileError::Protocol)));
        assert!(dst.is_cancelled());
        assert!(dst.pending().is_none());
        drop((host, viewer));
        lab.shutdown().await.unwrap();
    }
}
