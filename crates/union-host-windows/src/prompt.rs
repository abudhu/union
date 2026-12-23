//! The ordinary host's end of the optional consent helper. The capture thread
//! owns `Screen`. Only it opens a prompt, for one even desktop epoch at a
//! time. The control thread can answer that prompt through `Prompt` while its
//! lease belongs to the same epoch. Without the helper nothing here succeeds
//! and the session stays paused, as before.
use crate::report::ConsentReport;
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    sync::{
        Mutex, MutexGuard,
        mpsc::{Receiver, TryRecvError, channel},
    },
    time::{Duration, Instant},
};
use union_core::geometry::PixelBounds;
use union_host_windows::consent::{Area, Handles, Input, PIPE, PIXELS, Refusal, Reply};
use windows::Win32::{
    Foundation::{HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0},
    Security::{
        Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT},
        IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, WinLocalSystemSid,
    },
    Storage::FileSystem::{FILE_GENERIC_READ, FILE_WRITE_DATA, SECURITY_IDENTIFICATION},
    System::{
        Memory::{FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, UnmapViewOfFile},
        Threading::{SetEvent, WaitForSingleObject},
    },
};

const RETRY: Duration = Duration::from_secs(1);
const JOIN: Duration = Duration::from_secs(5);
const ANSWER: Duration = Duration::from_secs(2);

/// Shared with the control thread through `Admission`.
#[derive(Default)]
pub(crate) struct Prompt(Mutex<State>);

#[derive(Default)]
struct State {
    epoch: u64,
    id: u32,
    pipe: Option<File>,
    report: Option<ConsentReport>,
}

impl State {
    fn report(&mut self) -> &mut ConsentReport {
        self.report.get_or_insert_default()
    }
}

impl Prompt {
    fn state(&self) -> MutexGuard<'_, State> {
        // No code panics while holding it, and a poisoned count is harmless.
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Before the epoch opens, while no lease can match it yet.
    fn open(&self, epoch: u64, id: u32, pipe: File) {
        let mut state = self.state();
        state.epoch = epoch;
        state.id = id;
        state.pipe = Some(pipe);
        state.report().prompts_shown += 1;
    }

    fn close(&self) {
        self.state().pipe = None;
    }

    /// False means the prompt is gone or changed, or the helper is. The epoch
    /// stays a prompt's, so nothing can fall through to the ordinary desktop.
    pub(crate) fn insert(&self, epoch: u64, input: Input) -> bool {
        let mut state = self.state();
        if state.epoch != epoch {
            return false;
        }
        let message = input.encode(state.id);
        let Some(pipe) = &mut state.pipe else {
            return false;
        };
        let mut done = [0];
        let inserted = pipe
            .write_all(&message)
            .and_then(|()| pipe.read_exact(&mut done))
            .is_ok()
            && done == [1];
        if inserted {
            state.report().inserted += 1;
        } else {
            state.pipe = None;
        }
        inserted
    }

    pub(crate) fn report(&self) -> Option<ConsentReport> {
        self.state().report.clone()
    }
}

struct View(MEMORY_MAPPED_VIEW_ADDRESS);

impl Drop for View {
    fn drop(&mut self) {
        // SAFETY: the single owned mapping, no outstanding reads.
        let _ = unsafe { UnmapViewOfFile(self.0) };
    }
}

struct Helper {
    pipe: File,
    want: OwnedHandle,
    done: OwnedHandle,
    view: View,
    asked: Option<Instant>,
}

// SAFETY: moved once from the joining thread; the mapping is read-only here.
unsafe impl Send for Helper {}

/// One complete picture of one prompt. Zero `id` means no prompt is showing.
pub(crate) struct Shot {
    id: u32,
    /// QPC time in 100 ns units, taken before the copy started.
    pub(crate) stamp: i64,
}

enum Link {
    Idle(Option<Instant>),
    Joining(Receiver<Result<Helper, String>>, Instant),
    Ready(Helper),
}

/// Capture thread only.
pub(crate) struct Screen<'a> {
    prompt: &'a Prompt,
    area: Area,
    link: Link,
    shown: u32,
}

impl<'a> Screen<'a> {
    /// The bounds of a display that is already streaming, so not empty.
    pub(crate) fn new(prompt: &'a Prompt, bounds: PixelBounds) -> Self {
        Self {
            prompt,
            area: Area {
                left: bounds.left,
                top: bounds.top,
                width: bounds.right - bounds.left,
                height: bounds.bottom - bounds.top,
            },
            link: Link::Idle(None),
            shown: 0,
        }
    }

    /// The prompt this epoch was opened for, never a later one.
    pub(crate) fn shows(&self, shot: &Shot) -> bool {
        shot.id != 0 && shot.id == self.shown
    }

    /// The rows and pitch of the shot that the last `poll` returned.
    pub(crate) fn pixels(&self) -> Option<(&[u8], usize)> {
        let Link::Ready(helper) = &self.link else {
            return None;
        };
        let pitch = self.area.pitch();
        let start = helper.view.0.Value.cast_const().cast::<u8>();
        // SAFETY: the live mapping spans the header and every row. The helper
        // writes only when asked, which needs `&mut self`.
        let rows = unsafe {
            std::slice::from_raw_parts(start.add(PIXELS), pitch * self.area.height as usize)
        };
        Some((rows, pitch))
    }

    pub(crate) fn connected(&self) -> bool {
        matches!(self.link, Link::Ready(_))
    }

    /// Bind the next epoch to this prompt. The caller then opens the epoch.
    pub(crate) fn open(&mut self, epoch: u64, shot: &Shot) -> bool {
        let Link::Ready(helper) = &self.link else {
            return false;
        };
        if shot.id == 0 {
            return false;
        }
        let Ok(pipe) = helper.pipe.try_clone() else {
            return false;
        };
        self.shown = shot.id;
        self.prompt.open(epoch, shot.id, pipe);
        true
    }

    /// Back on the ordinary desktop. Closing both ends the helper.
    pub(crate) fn close(&mut self) {
        self.link = Link::Idle(None);
        self.shown = 0;
        self.prompt.close();
    }

    /// Never blocks. Asks for one picture at a time and returns it once.
    pub(crate) fn poll(&mut self) -> Option<Shot> {
        let now = Instant::now();
        let failed = match &mut self.link {
            Link::Idle(Some(retry)) if now < *retry => return None,
            Link::Idle(_) => match connect(PIPE) {
                Ok(pipe) => {
                    let (send, joined) = channel();
                    let area = self.area;
                    // The helper needs a moment to start. An abandoned join
                    // drops its result, which closes the pipe.
                    std::thread::spawn(move || drop(send.send(join(pipe, area))));
                    self.link = Link::Joining(joined, now);
                    return None;
                }
                Err(error) => error,
            },
            Link::Joining(joined, since) => match joined.try_recv() {
                Ok(Ok(helper)) => {
                    self.link = Link::Ready(helper);
                    return self.poll();
                }
                Ok(Err(error)) => error,
                Err(TryRecvError::Empty) if now.duration_since(*since) < JOIN => return None,
                Err(_) => "helper did not start".into(),
            },
            Link::Ready(helper) => match helper.poll(now) {
                Ok(shot) => return shot,
                Err(error) => error,
            },
        };
        {
            let mut state = self.prompt.state();
            state.report().error = Some(failed);
            // Its copy of the pipe would keep the failed helper running, and
            // the service starts only one at a time.
            state.pipe = None;
        }
        self.link = Link::Idle(Some(now + RETRY));
        None
    }
}

/// The service's end of `name`, verified before anything is read from it.
pub(crate) fn connect(name: &str) -> Result<File, String> {
    let pipe = OpenOptions::new()
        .access_mode(FILE_GENERIC_READ.0 | FILE_WRITE_DATA.0)
        .security_qos_flags(SECURITY_IDENTIFICATION.0)
        .open(name)
        .map_err(|error| format!("consent service: {error}"))?;
    // Without the service, any program can take the name. Its reply would be
    // handle values that `join` then owns.
    if !local_system(&pipe) {
        return Err("consent service: the pipe belongs to another program".into());
    }
    Ok(pipe)
}

fn local_system(pipe: &File) -> bool {
    let mut owner = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the open handle includes READ_CONTROL. On success `owner`
    // points into the descriptor, which is freed once, after its last use.
    unsafe {
        GetSecurityInfo(
            HANDLE(pipe.as_raw_handle()),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
        .is_ok()
            && {
                let system = IsWellKnownSid(owner, WinLocalSystemSid).as_bool();
                LocalFree(Some(HLOCAL(descriptor.0)));
                system
            }
    }
}

/// Blocks until the helper is ready or the service refuses.
pub(crate) fn reply(pipe: &mut File) -> Result<Handles, String> {
    let mut reply = [0; Reply::LEN];
    pipe.read_exact(&mut reply)
        .map_err(|error| format!("consent helper: {error}"))?;
    match Reply::decode(reply) {
        Reply::Ready(handles) => Ok(handles),
        Reply::Refused(why, code) => {
            let stage = match why {
                why if why == Refusal::Caller as u32 => "refused this program or session",
                why if why == Refusal::Launch as u32 => "could not start its helper",
                _ => "started a helper that could not prepare",
            };
            Err(format!("consent service {stage} (0x{code:08x})"))
        }
    }
}

fn join(mut pipe: File, area: Area) -> Result<Helper, String> {
    // A refusing service may already have answered and closed its end.
    let sent = pipe.write_all(&area.encode());
    let handles = reply(&mut pipe)?;
    sent.map_err(|error| format!("consent helper: {error}"))?;
    let Handles {
        picture,
        want,
        done,
    } = handles;
    // SAFETY: the pipe is LocalSystem's, so its helper duplicated these three
    // handles into this process for this reply only. The mapping keeps the
    // section alive by itself.
    unsafe {
        let own = |value: u64| {
            OwnedHandle::from_raw_handle(std::ptr::without_provenance_mut(value as usize))
        };
        let (picture, want, done) = (own(picture), own(want), own(done));
        let view = MapViewOfFile(
            HANDLE(picture.as_raw_handle()),
            FILE_MAP_READ,
            0,
            0,
            area.shared_len(),
        );
        if view.Value.is_null() {
            return Err(format!(
                "consent picture: {}",
                windows::core::Error::from_win32()
            ));
        }
        Ok(Helper {
            pipe,
            want,
            done,
            view: View(view),
            asked: None,
        })
    }
}

impl Helper {
    fn poll(&mut self, now: Instant) -> Result<Option<Shot>, String> {
        let Some(asked) = self.asked else {
            // SAFETY: owned event with modify access.
            unsafe { SetEvent(HANDLE(self.want.as_raw_handle())) }
                .map_err(|error| format!("consent helper: {error}"))?;
            self.asked = Some(now);
            return Ok(None);
        };
        // SAFETY: owned event with synchronize access; zero never blocks.
        if unsafe { WaitForSingleObject(HANDLE(self.done.as_raw_handle()), 0) } != WAIT_OBJECT_0 {
            return if now.duration_since(asked) < ANSWER {
                Ok(None)
            } else {
                Err("consent helper stopped answering".into())
            };
        }
        self.asked = None;
        let header = self.view.0.Value.cast_const().cast::<u8>();
        // SAFETY: the aligned header of a live mapping. `done` orders these
        // writes, and the helper writes again only when asked.
        Ok(Some(unsafe {
            Shot {
                id: header.cast::<u32>().read_volatile(),
                stamp: header.add(8).cast::<i64>().read_volatile(),
            }
        }))
    }
}
