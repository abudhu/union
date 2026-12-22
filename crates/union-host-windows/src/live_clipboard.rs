//! One scoped worker per opted-in control session. Neither the control
//! runtime nor the capture thread opens the clipboard or pumps its messages.
use crate::{
    clipboard::{
        Clipboard, Error,
        native::{self, Windows},
    },
    control_stop,
    host_lifecycle::windows_desktop::native as desktop,
    interactive,
    report::live_boundary::Admission,
};
use std::{
    cell::Cell,
    thread::{self, Scope, ScopedJoinHandle},
    time::{Duration, Instant},
};
use union_core::{clipboard::Directions, clipboard_image::Pixels};
use union_net::{
    ClipboardLink,
    image::{ImageLink, ImageSync, NativeImage},
    text::{NativeText, TextStats, TextSync},
};

const POLL: Duration = Duration::from_millis(16);

pub(crate) fn spawn<'s>(
    scope: &'s Scope<'s, '_>,
    live: &'s Admission,
    link: ClipboardLink,
) -> std::io::Result<ScopedJoinHandle<'s, TextStats>> {
    native::spawn(scope, move || {
        let mut sync = TextSync::new(link);
        let mut native = WindowsText {
            gate: Gate { live, epoch: None },
            owner: None,
            directions: Directions::default(),
            rebaseline: Cell::new(false),
            failed: false,
        };
        while live.is_live() && !control_stop::requested() {
            // Keep driving the link across pauses. Only a new agreement on
            // both desktop episodes and the generation permits begin().
            native.gate.epoch = if native.rebaseline.take() {
                None
            } else {
                live.clipboard_epoch(Instant::now())
            };
            sync.tick(native.gate.epoch, None, &mut native);
            if sync.stats().failed || native.failed {
                break;
            }
            if native.rebaseline.get() {
                continue;
            }
            if let Some(clip) = &mut native.owner {
                if clip.wait_for_update(POLL).is_err() {
                    native.failed = true;
                    break;
                }
            } else {
                thread::sleep(POLL);
            }
        }
        native.stop();
        let mut stats = sync.stats();
        stats.failed |= native.failed;
        stats
    })
}

pub(crate) fn spawn_images<'s>(
    scope: &'s Scope<'s, '_>,
    live: &'s Admission,
    link: ImageLink,
) -> std::io::Result<ScopedJoinHandle<'s, ()>> {
    native::spawn(scope, move || {
        let mut sync = ImageSync::new(link);
        let mut native = WindowsImages(WindowsText {
            gate: Gate { live, epoch: None },
            owner: None,
            directions: Directions::default(),
            rebaseline: Cell::new(false),
            failed: false,
        });
        while live.is_live() && !control_stop::requested() && !sync.failed() && !native.0.failed {
            native.0.gate.epoch = if native.0.rebaseline.take() {
                None
            } else {
                live.clipboard_epoch(Instant::now())
            };
            sync.tick(native.0.gate.epoch, &mut native);
            if native.0.rebaseline.get() {
                continue;
            }
            if let Some(clip) = &mut native.0.owner {
                if clip.wait_for_update(POLL).is_err() {
                    native.0.failed = true;
                }
            } else {
                thread::sleep(POLL);
            }
        }
        native.stop();
    })
}

struct WindowsImages<'a>(WindowsText<'a>);

impl NativeImage for WindowsImages<'_> {
    fn active(&self) -> bool {
        self.0.active()
    }
    fn begin(&mut self, directions: Directions) -> Option<u64> {
        self.0.begin(directions)
    }
    fn stop(&mut self) {
        self.0.stop();
    }
    fn counter(&self) -> Option<u64> {
        self.0.counter()
    }

    fn snapshot(&mut self) -> Option<(u64, Option<Vec<u8>>)> {
        let gate = self.0.gate;
        let result = self.0.owner.as_mut()?.snapshot_image(|| gate.allowed());
        let sample = self.0.finish(result)?;
        gate.current().then_some(sample)
    }

    fn write(
        &mut self,
        expected: u64,
        png: &[u8],
        pixels: Pixels,
        allowed: &dyn Fn() -> bool,
    ) -> Option<u64> {
        let gate = self.0.gate;
        let result = self
            .0
            .owner
            .as_mut()?
            .write_image(expected, png, pixels, || {
                gate.allowed() && allowed() && gate.current()
            });
        self.0.finish(result)
    }
}

#[derive(Clone, Copy)]
struct Gate<'a> {
    live: &'a Admission,
    epoch: Option<u64>,
}

impl Gate<'_> {
    fn current(self) -> bool {
        self.epoch.is_some()
            && !control_stop::requested()
            && self.live.clipboard_epoch(Instant::now()) == self.epoch
    }

    fn allowed(self) -> bool {
        // Check the ordinary input desktop on this owner thread, then sample
        // live admission again: the native check may itself have taken time.
        self.current() && desktop::interactive() && self.current()
    }
}

struct WindowsText<'a> {
    gate: Gate<'a>,
    owner: Option<Clipboard<Windows>>,
    directions: Directions,
    rebaseline: Cell<bool>,
    failed: bool,
}

impl WindowsText<'_> {
    fn finish<T>(&self, result: Result<T, Error>) -> Option<T> {
        // The clipboard owner can witness desktop loss between two capture
        // samples. Cut this episode even if the desktop returns by next poll;
        // never treat a copy made during that gap as a new local edit.
        if matches!(result, Err(Error::Unavailable)) {
            self.rebaseline.set(true);
        }
        result.ok()
    }
}

impl NativeText for WindowsText<'_> {
    fn active(&self) -> bool {
        !self.rebaseline.get() && self.gate.current()
    }

    fn begin(&mut self, directions: Directions) -> Option<u64> {
        if !self.gate.allowed() {
            self.rebaseline.set(true);
            return None;
        }
        if !directions.enabled() || !interactive::ordinary_process() {
            return None;
        }
        self.owner = Some(Clipboard::new(self.finish(Windows::listen())?));
        self.directions = directions;
        self.counter()
    }

    fn stop(&mut self) {
        if let Some(mut clip) = self.owner.take() {
            self.failed |= clip.port.shutdown().is_err();
        }
    }

    fn counter(&self) -> Option<u64> {
        if !self.active() {
            return None;
        }
        // Zero is unavailable, not evidence that this desktop's clipboard
        // changed. Cut the episode even if capture hasn't seen UAC yet.
        self.finish(self.owner.as_ref()?.counter())
    }

    fn snapshot(&mut self) -> Option<(u64, Option<String>)> {
        if !self.directions.send {
            return None;
        }
        let gate = self.gate;
        let result = self.owner.as_mut()?.snapshot(|| gate.allowed());
        let sample = self.finish(result)?;
        gate.current().then_some((sample.counter, sample.text))
    }

    fn write(&mut self, expected: u64, text: &str, allowed: &dyn Fn() -> bool) -> Option<u64> {
        if !self.directions.receive {
            return None;
        }
        let gate = self.gate;
        let result = self.owner.as_mut()?.write_if(expected, text, || {
            gate.allowed() && allowed() && gate.current()
        });
        self.finish(result)
    }
}
