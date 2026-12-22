//! Main-thread adapter for the input lab and paired control. The native turn
//! owns the app identities; no app, string, callback context or NSEvent crosses.
use super::*;
use crate::interaction::{Event, Input, Modifiers, Renewal, Session};
use sharing::Sharing;
use tokio::time::Instant;
use union_core::{
    clipboard::Directions,
    focus::{LocalFocus, LocalFocusEpisode},
    lease::MouseButton,
    video::{FRAME_AGE_LIMIT_US, VideoScope},
};
use union_net::{InputObserver, text::TextStats};

mod sharing;

#[repr(C)]
#[derive(Default)]
struct Point {
    x: i32,
    y: i32,
    hit: i32,
}

extern "C" fn image_point(w: f64, h: f64, width: u32, height: u32, x: f64, y: f64) -> Point {
    match map_pointer(Rect { x: 0., y: 0., w, h }, (width, height), (0, 0), (x, y)) {
        Some((x, y)) => Point { x, y, hit: 1 },
        None => Point::default(),
    }
}

#[repr(C)]
#[derive(Default, Copy, Clone)]
struct Edge {
    kind: u32,
    code: u32,
    modifiers: u32,
    scalar: u32,
    x: i32,
    y: i32,
    dx: i32,
    dy: i32,
}

impl Edge {
    fn paste(&self) -> bool {
        matches!(self.kind, 1 | 3) && self.event().is_some_and(|(mods, event)| event.paste(mods))
    }

    fn event(self) -> Option<(Modifiers, Event)> {
        let code = u16::try_from(self.code).ok()?;
        let Self { x, y, dx, dy, .. } = self;
        let event = match self.kind {
            1 | 2 => Event::Key {
                code,
                pressed: self.kind == 1,
            },
            3 => Event::Repeat { code },
            4 => Event::Text(char::from_u32(self.scalar)?),
            6 => Event::Pointer { x, y },
            7 | 8 | 10 => {
                let button = *[
                    MouseButton::Left,
                    MouseButton::Right,
                    MouseButton::Middle,
                    MouseButton::X1,
                    MouseButton::X2,
                ]
                .get(usize::from(code))?;
                if self.kind == 10 {
                    Event::Drag { button, x, y }
                } else {
                    Event::Button {
                        button,
                        pressed: self.kind == 7,
                        x,
                        y,
                    }
                }
            }
            9 => Event::Wheel { x, y, dx, dy },
            _ => return None,
        };
        Some((
            Modifiers::from_native(self.modifiers.try_into().ok()?),
            event,
        ))
    }
}

#[repr(C)]
struct Batch {
    owned: u64,
    returning: u64,
    waiting: u64,
    count: u32,
    has_prior: u32,
    restore_attempted: u32,
    restore_requested: u32,
    resumed: u32,
    key_window_losses: u32,
    pause_cut: u32,
    events: [Edge; 64],
}

unsafe extern "C" {
    fn union_input_window_create(
        placement: extern "C" fn(Rect) -> Rect,
        map: extern "C" fn(f64, f64, u32, u32, f64, f64) -> Point,
        paired: i32,
    ) -> *mut c_void;
    fn union_input_window_reveal(
        window: *mut c_void,
        mode: u8,
        timely: extern "C" fn(*const c_void) -> bool,
        deadline: *const c_void,
    ) -> i32;
    fn union_input_window_still_owned(window: *mut c_void, episode: u64) -> bool;
    fn union_input_window_pump(
        window: *mut c_void,
        showing: i32,
        ready: u64,
        restore: u64,
        cursor: u8,
        out: *mut Batch,
    ) -> i32;
}

pub(super) unsafe fn create(half: ScreenHalf, paired: bool) -> *mut c_void {
    // SAFETY: both stateless callbacks are non-panicking and live for the process.
    unsafe {
        union_input_window_create(live_window_placement(half), image_point, i32::from(paired))
    }
}

/// Aggregate milestones only. No foreground identities or input contents.
#[derive(Default, Clone, Copy)]
#[doc(hidden)]
pub struct HandoffReport {
    pub acquired: u64,
    pub written: u64,
    pub entries: u32,
    pub hover_resume_requests: u32,
    pub hover_resume_grants: u32,
    pub host_releases: u32,
    pub picture_refusals: u32,
    pub desktop_pauses: u32,
    pub return_requests: u32,
    pub return_grants: u32,
    pub return_written: u64,
    pub desktop_reveals: u32,
    pub max_reveal_wait_ms: u64,
    pub hover_wait_vetoes: u32,
    pub acquire_timeouts: u32,
    pub key_window_losses: u32,
    pub picture_waits: u32,
    pub restart_hover_waits: u32,
    pub restart_hover_resumes: u32,
    pub with_prior: u32,
    pub exits: u32,
    pub settled: u32,
    pub attempted: u32,
    pub accepted: u32,
}

trait ReleaseEvidence {
    const PAIRED: bool;
    fn confirmed(&self, client: &ClientConnection, lease: u64) -> bool;
}

impl ReleaseEvidence for InputObserver {
    const PAIRED: bool = false;

    fn confirmed(&self, client: &ClientConnection, lease: u64) -> bool {
        let state = self.snapshot();
        state.last_release == Some((client.info(), lease)) && state.held_count() == 0
    }
}

impl ReleaseEvidence for Session {
    const PAIRED: bool = true;

    fn confirmed(&self, client: &ClientConnection, lease: u64) -> bool {
        client.last_interactive_release() == Some((client.info(), lease))
    }
}

// Shared with union_input_window_pump. Waiting is a local observation,
// never a keyboard/mouse grant or permission to send an old batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
enum ImageGate {
    Unavailable = 0,
    Fresh = 1,
    Waiting = 2,
    RestartWaiting = 3,
    DesktopPaused = 4,
    // Composite the fresh replacement; still drain all input as paused.
    DesktopPreview = 5,
}

const FRAME_AGE: Duration = Duration::from_micros(FRAME_AGE_LIMIT_US);

struct DesktopPause {
    resume_after: Instant,
    through: u64,
    first_preview: Option<Instant>,
    // Fence all enqueues up to the first masked turn, including pictures
    // which have not yet made it through the renderer's display queue.
    enqueued: Option<usize>,
}

struct Routing<R> {
    input: Input,
    receiver: R,
    episode: u64,
    paused_at: Option<usize>,
    desktop_pause: Option<DesktopPause>,
    // The bound picture's scope and the *last enqueue*, not just the last
    // observation, when the scheduler retired that lane.
    scope: Option<VideoScope>,
    retired_enqueued: Option<usize>,
    returning: Option<(LocalFocusEpisode, u64)>,
    handoff: HandoffReport,
    sharing: Option<Sharing>,
    files: Option<crate::files::Panel>,
}

impl<R: ReleaseEvidence> Routing<R> {
    fn new(input: Input, receiver: R) -> Self {
        Self {
            input,
            receiver,
            episode: 0,
            paused_at: None,
            desktop_pause: None,
            scope: None,
            retired_enqueued: None,
            returning: None,
            handoff: HandoffReport::default(),
            sharing: None,
            files: None,
        }
    }

    fn ready(&self) -> u64 {
        if self.input.ready() { self.episode } else { 0 }
    }

    fn restore(&self, client: &ClientConnection) -> u64 {
        let Some((episode, lease)) = self.returning else {
            return 0;
        };
        if self.input.ordered_release() != self.returning {
            return 0;
        }
        if self.receiver.confirmed(client, lease) {
            episode.0
        } else {
            0
        }
    }

    fn disarm(&mut self) {
        self.input.leave();
        self.episode = 0;
        self.paused_at = None;
        self.scope = None;
        self.retired_enqueued = None;
        self.returning = None;
    }

    fn desktop_gate(
        &mut self,
        enqueued: usize,
        displayed: Option<(usize, Instant)>,
    ) -> Option<ImageGate> {
        let pause = self.desktop_pause.as_mut()?;
        let blocked = *pause.enqueued.get_or_insert(enqueued);
        // The deadline is the original receive time plus one frame age.
        // Even a newly displayed picture received during the grace period
        // cannot uncover the desktop. Never use elapsed time alone.
        if let Some((picture, deadline)) = displayed
            && picture > blocked
            && deadline > pause.resume_after + FRAME_AGE
        {
            Some(ImageGate::Fresh)
        } else {
            Some(ImageGate::DesktopPaused)
        }
    }

    fn retire_video(&mut self, lane: VideoScope, enqueued: usize) {
        self.returning = None;
        if self.episode == 0 || (self.retired_enqueued.is_some() && self.scope == Some(lane)) {
            return;
        }
        self.input.pause_picture();
        if self.scope != Some(lane)
            || self.input.paused_hover() != Some(LocalFocusEpisode(self.episode))
        {
            self.disarm();
        } else {
            self.retired_enqueued = Some(enqueued);
            self.paused_at = None; // Require a native disarm even after an ordinary picture gap.
        }
    }

    fn restart_gate(&self, current: VideoScope, picture: Option<usize>) -> ImageGate {
        let Some(old) = self.scope else {
            return ImageGate::Unavailable;
        };
        if self.input.paused_hover() != Some(LocalFocusEpisode(self.episode)) {
            return ImageGate::Unavailable;
        }
        if current == old {
            return ImageGate::RestartWaiting; // Reset is not authority to resume.
        }
        if current.session_id != old.session_id
            || old.control_generation.checked_add(1) != Some(current.control_generation)
            || old.video_generation.checked_add(1) != Some(current.video_generation)
        {
            return ImageGate::Unavailable;
        }
        if self.paused_at.is_some()
            && let (Some(last), Some(displayed)) = (self.retired_enqueued, picture)
            && displayed > last
            && self.input.resume_due()
        {
            ImageGate::Fresh
        } else {
            ImageGate::RestartWaiting
        }
    }

    fn waited(&mut self, waiting: u64) {
        if waiting == 0 || waiting != self.episode {
            // Native vetoes are sticky even if the pointer is back inside by
            // the time the successor appears.
            self.handoff.hover_wait_vetoes += 1;
            self.disarm();
        } else if let Some(last) = self.retired_enqueued
            && self.paused_at.is_none()
        {
            self.paused_at = Some(last);
            self.handoff.restart_hover_waits += 1;
        }
    }

    fn image_gate(
        &mut self,
        owned: bool,
        continuous: bool,
        fresh: bool,
        before: usize,
        observed_picture: usize,
    ) -> ImageGate {
        if !owned {
            self.paused_at = None;
            return ImageGate::Unavailable;
        }
        if R::PAIRED && self.episode != 0 {
            let old = LocalFocusEpisode(self.episode);
            if (!fresh || !continuous) && self.input.paused_hover().is_none() {
                self.input.pause_picture();
            }
            if self.input.paused_hover() == Some(old) {
                // A host suspension can beat our local timeout. Never renew
                // against the same displayed picture, even if a newer one is queued.
                let first_turn = self.paused_at.is_none();
                self.handoff.picture_waits += u32::from(first_turn);
                let blocked = *self.paused_at.get_or_insert(before);
                self.returning = None;
                // First disarm native input, even if a replacement appeared
                // during service. That observation can qualify on the next turn.
                if first_turn || !fresh || observed_picture <= blocked || !self.input.resume_due() {
                    return ImageGate::Waiting;
                }
                return ImageGate::Fresh;
            }
            if self.input.requested_hover() != Some(old) {
                // A pending acquire was retired without a grant. Do not
                // leave AppKit amber indefinitely or retry an unrelated veto.
                return ImageGate::Unavailable;
            }
        }
        self.paused_at = None;
        if continuous && fresh {
            ImageGate::Fresh
        } else {
            ImageGate::Unavailable
        }
    }

    fn expire_after_pump(
        &mut self,
        batch: &Batch,
        client: &ClientConnection,
    ) -> Result<(), String> {
        if batch.resumed != 0 {
            // AppKit advanced its episode, but the replacement expired
            // during the drain. Validate the transition and revoke it
            // synchronously, before flush can issue an Acquire.
            self.accept(batch, client)?;
        }
        if R::PAIRED
            && self.episode != 0
            && batch.owned == self.episode
            && batch.events[..batch.count as usize]
                .iter()
                .all(|edge| matches!(edge.kind, 6 | 9) && edge.modifiers == 0)
        {
            self.input.pause_picture();
        } else {
            self.input.leave();
            // If AppKit still considers this episode owned, force a
            // disarming turn before it could masquerade as a new entry.
            self.episode = if R::PAIRED { batch.owned } else { 0 };
        }
        // The next native turn must observe Waiting before a new grant.
        self.paused_at = None;
        self.returning = None;
        Ok(())
    }

    fn accept(&mut self, batch: &Batch, client: &ClientConnection) -> Result<(), String> {
        let paused = self.paused_at.take().is_some();
        let restarted = self.retired_enqueued.take().is_some();
        if batch.resumed != 0
            && (!paused || self.episode.checked_add(1) != Some(batch.owned) || batch.count != 0)
        {
            self.input.leave();
            return Err("invalid hover resumption".into());
        }
        if batch.owned == 0 {
            if batch.returning == 0 {
                self.returning = None;
            } else if batch.returning == self.ready() {
                self.handoff.exits += 1;
                self.returning = client
                    .lease_id()
                    .map(|id| (LocalFocusEpisode(batch.returning), id));
            }
            if self.episode != 0 {
                self.input.leave();
            }
            self.episode = 0;
            self.scope = None;
            return Ok(());
        }
        self.returning = None;
        let local = LocalFocus {
            inside_video: true,
            native_drag: false,
            owned_episode: Some(LocalFocusEpisode(batch.owned)),
        };
        if self.episode != batch.owned {
            self.episode = batch.owned;
            let renewal = (batch.resumed != 0).then_some(if restarted {
                Renewal::Restart
            } else {
                Renewal::Picture
            });
            if !self.input.request_hover(local, renewal) {
                return Err("invalid image entry".into());
            }
            self.scope = self.input.scope_for(client);
            if renewal.is_none() {
                self.handoff.entries += 1;
                self.handoff.with_prior += batch.has_prior;
            }
            return Ok(()); // Never accept edges from an unacknowledged turn.
        }
        for edge in &batch.events[..batch.count as usize] {
            let Some((mods, event)) = edge.event() else {
                self.input.leave();
                return Err("invalid native input record".into());
            };
            // Never hold or replay an input batch across an AppKit turn. The
            // existing held-key ledger drops an unmatched repeat/up, even if
            // sync becomes ready or Control comes up before the physical V.
            // Always pass releases for a previously admitted V.
            let stamp = if let Some(sharing) = &self.sharing
                && event.paste(mods)
            {
                let Some(stamp) = sharing.paste() else {
                    continue;
                };
                stamp
            } else {
                None
            };
            self.input.submit_native(local, mods, event, stamp);
            if !self.input.ready() {
                break;
            }
        }
        Ok(())
    }
}

/// Separate from WindowPresentation's view-only constructor and event pump.
#[doc(hidden)]
pub struct InputWindow {
    route: Routing<InputObserver>,
    window: WindowPresentation,
}

impl InputWindow {
    pub fn new(
        reader: &VideoReader,
        input: Input,
        receiver: InputObserver,
    ) -> Result<(Self, PresentationOutput), String> {
        let (window, output) = WindowPresentation::open(reader, WindowKind::InputLab)?;
        let route = Routing::new(input, receiver);
        Ok((Self { route, window }, output))
    }

    pub fn turn(&mut self, client: &ClientConnection) -> Result<PresentationReport, String> {
        self.route
            .pump(&mut self.window, client, true, true, || true)?;
        Ok(self.window.report())
    }

    pub fn close(self) -> Result<HandoffReport, String> {
        self.window.close()?;
        Ok(self.route.handoff)
    }
}

impl<R: ReleaseEvidence> Routing<R> {
    fn pump(
        &mut self,
        window: &mut WindowPresentation,
        client: &ClientConnection,
        render: bool,
        interactive: bool,
        connected: impl Fn() -> bool,
    ) -> Result<(), String> {
        let Some(scope) = self.input.scope_for(client) else {
            self.disarm();
            return Err("input window lost its control owner".into());
        };
        // Service can block and replace the old deadline. Require continuity
        // across that call, not just a fresh observation on either side.
        if let Some(pause) = &self.desktop_pause
            && pause.enqueued.is_none()
        {
            window.0.fence_desktop(pause.through, pause.resume_after);
        }
        let previous = window.0.image_deadline();
        let before = window.report().observed_picture;
        let observed = render && window.0.service_image(client)?;
        let raw = window.0.renderer_mut().raw.unwrap();
        let mut batch = std::mem::MaybeUninit::<Batch>::uninit();
        let deadline = window.0.image_deadline();
        let fresh = deadline.is_some();
        let report = window.report();
        let picture = report.observed_picture;
        let gate = if let Some(gate) = self.desktop_gate(
            report.enqueued,
            (interactive && observed && window.0.desktop_ready())
                .then_some(picture)
                .zip(deadline),
        ) {
            gate
        } else if !interactive {
            ImageGate::Unavailable
        } else if self.retired_enqueued.is_some() {
            self.restart_gate(scope, (observed && fresh).then_some(picture))
        } else if R::PAIRED && self.episode != 0 && render && !fresh && !window.0.owned_image() {
            // The decoder can revoke its slot during service, before the
            // scheduler collects Reset. Disarm now; this cannot qualify a
            // successor or count a restart without retire_video.
            self.input.pause_picture();
            self.restart_gate(scope, None)
        } else if self.scope.is_some_and(|old| old != scope) {
            ImageGate::Unavailable
        } else {
            self.image_gate(
                observed && (fresh || window.0.owned_image()),
                previous.is_some_and(|end| tokio::time::Instant::now() < end),
                fresh,
                before,
                picture,
            )
        };
        let revealing = self.desktop_pause.is_some() && gate == ImageGate::Fresh;
        // An opaque cover can suppress Metal's presented handler. Only the
        // newly flushed, live replacement is allowed above it. The grant,
        // clipboard and reveal still require a real matching observation.
        let native_gate = if let Some(pause) = &mut self.desktop_pause {
            if interactive
                && render
                && window.0.desktop_preview()
                && report.enqueued > pause.enqueued.expect("desktop gate sampled")
            {
                pause.first_preview.get_or_insert_with(Instant::now);
                ImageGate::DesktopPreview
            } else {
                ImageGate::DesktopPaused
            }
        } else {
            gate
        };
        let showing = gate == ImageGate::Fresh && !revealing;
        let restore = if showing { self.restore(client) } else { 0 };
        if restore != 0 {
            self.handoff.settled += 1;
        }
        // SAFETY: exact live main-thread owner. The synchronous pump writes the
        // entire POD value on status zero and never retains its output pointer.
        let status = unsafe {
            union_input_window_pump(
                raw.as_ptr(),
                native_gate as i32,
                if showing { self.ready() } else { 0 },
                restore,
                client.cursor().map_or(0, |shape| shape as u8),
                batch.as_mut_ptr(),
            )
        };
        if !window_pump_result(status)? {
            return Err("view window closed or no longer visible; trial incomplete".into());
        }
        // SAFETY: success initialized every integer, including unused slots.
        let batch = unsafe { batch.assume_init_ref() };
        self.handoff.key_window_losses = batch.key_window_losses;
        if let Some(files) = &mut self.files {
            if batch.pause_cut != 0 || !connected() {
                files.stop();
            }
            files.tick(
                connected()
                    && self.desktop_pause.is_none()
                    && self.retired_enqueued.is_none()
                    && window.0.owned_image(),
            );
        }
        if let Some(sharing) = &mut self.sharing {
            // Observe after the full native drain (including a local pause),
            // before accepting any paste. A pointer exit loses only focus.
            // The decoder can revoke the slot while AppKit is servicing a
            // promised read or preparing a write, before we poll its reset.
            // Recheck this exact scope and image at each native boundary.
            let current = || {
                connected() && self.input.scope_for(client) == Some(scope) && window.0.owned_image()
            };
            let active = (render
                && interactive
                && self.desktop_pause.is_none()
                && self.retired_enqueued.is_none()
                && current())
            .then_some(scope.control_generation);
            let focus = if showing
                && batch.owned != 0
                && batch.owned == self.episode
                && self.input.ready()
                && window.0.image_deadline().is_some()
            {
                client.lease_id()
            } else {
                None
            };
            let serviced = sharing.tick(
                active,
                focus,
                batch.pause_cut != 0,
                batch.events[..batch.count as usize].iter().any(Edge::paste),
                &current,
            );
            let stale = serviced
                && batch.count != 0
                // SAFETY: the same main-thread window owner is live throughout
                // the synchronous recheck; no event or pointer is retained.
                && !unsafe { union_input_window_still_owned(raw.as_ptr(), batch.owned) };
            if stale || !connected() {
                self.disarm();
                return Ok(());
            }
        }
        if revealing {
            // AppKit may have retired the renderer or outlasted this frame
            // while draining menus. No event in this batch is eligible.
            if let Some(end) = window.0.image_deadline() {
                let cutoff = end.into_std();
                // SAFETY: same main-thread window and synchronous, immutable
                // deadline loan. The native commit dispatches no events.
                let result = unsafe {
                    union_input_window_reveal(
                        raw.as_ptr(),
                        report.last_display_mode,
                        focus_before_deadline,
                        std::ptr::from_ref(&cutoff).cast(),
                    )
                };
                match result {
                    1 => {
                        window.0.desktop_revealed();
                        self.handoff.desktop_reveals += 1;
                        if let Some(start) = self.desktop_pause.take().and_then(|p| p.first_preview)
                        {
                            self.handoff.max_reveal_wait_ms = self
                                .handoff
                                .max_reveal_wait_ms
                                .max(start.elapsed().as_millis() as u64);
                        }
                    }
                    0 => (),
                    _ => return Err("desktop reveal failed".into()),
                }
            }
            return Ok(());
        }
        self.handoff.attempted += batch.restore_attempted;
        self.handoff.accepted += batch.restore_requested;
        if matches!(gate, ImageGate::Waiting | ImageGate::RestartWaiting)
            || (showing && self.paused_at.is_some() && batch.waiting != 0)
        {
            // A fresh picture can arrive before the bounded native drain
            // finishes. Keep waiting, without carrying any edges or grant.
            self.waited(batch.waiting);
            // No edge crosses the gap. Session::flush still runs to release
            // the old lease while AppKit monitors ownership and pointer exit.
            return Ok(());
        }
        if showing && self.paused_at.is_some() && batch.resumed == 0 {
            // A queued veto can arrive in the very turn that shows the
            // successor, after the last successful native waiting sample.
            self.handoff.hover_wait_vetoes += 1;
        }
        if showing && window.0.image_deadline().is_some() {
            self.accept(batch, client)?;
        } else if showing && (R::PAIRED || window.0.owned_image()) {
            self.expire_after_pump(batch, client)?;
        } else {
            self.disarm();
        }
        Ok(())
    }
}

/// Bound to the paired window's single presentation and control owner. This
/// adapter has no independent task, control cursor or retained AppKit target.
#[doc(hidden)]
pub struct PairedInput(Routing<Session>);

impl PairedInput {
    pub fn open(
        reader: &VideoReader,
        client: &ClientConnection,
        placement: ScreenHalf,
        initial_pause: Option<(Instant, u64, u32)>,
    ) -> Result<(Self, WindowPresentation, PresentationOutput), String> {
        let input = Input::paired(client).map_err(|e| e.to_string())?;
        if reader.presentation_authority() != client.presentation_authority() {
            return Err("control window requires its own authenticated video".into());
        }
        let (window, output) =
            WindowPresentation::open(reader, WindowKind::LiveControl(placement))?;
        let mut adapter = Self(Routing::new(input, Session::default()));
        if let Some((at, through, count)) = initial_pause {
            adapter.0.receiver.desktop_pauses = count;
            adapter.pause(at, through);
        }
        Ok((adapter, window, output))
    }

    pub fn enable_clipboard(&mut self, client: &ClientConnection, directions: Directions) {
        if directions.enabled() && self.0.sharing.is_none() && self.0.input.belongs_to(client) {
            self.0.sharing = Some(Sharing::new(client.clipboard(directions), directions.send));
        }
    }

    pub fn enable_file_clipboard(&mut self, client: &ClientConnection, directions: Directions) {
        if self.0.files.is_none()
            && self.0.desktop_pause.is_none()
            && self.0.input.belongs_to(client)
            && let Some(lane) = client.data().file_sharing(directions)
        {
            self.0.files = crate::files::Panel::start(lane);
        }
    }

    pub fn enable_clipboard_images(&mut self, client: &ClientConnection, directions: Directions) {
        if self.0.input.belongs_to(client)
            && let Some(link) = client.clipboard_images(directions)
        {
            self.0
                .sharing
                .get_or_insert_with(Sharing::without_text)
                .enable_images(link);
        }
    }

    pub fn clipboard_stats(&self) -> Option<TextStats> {
        self.0.sharing.as_ref().and_then(Sharing::stats)
    }

    fn pause(&mut self, at: Instant, through: u64) {
        self.0.disarm();
        if let Some(files) = &self.0.files {
            files.stop();
        }
        if let Some(sharing) = &mut self.0.sharing {
            sharing.suspend();
        }
        self.0.desktop_pause = Some(DesktopPause {
            resume_after: at + FRAME_AGE,
            through,
            first_preview: None,
            enqueued: None,
        });
    }

    pub fn poll_control(
        &mut self,
        client: &mut ClientConnection,
        cx: &mut Context<'_>,
    ) -> Poll<Result<ClientUpdate, SessionFailure>> {
        let update = self.0.receiver.poll_video(&self.0.input, client, cx);
        if let Some(sharing) = &mut self.0.sharing {
            match &update {
                Poll::Ready(Ok(ClientUpdate::GenerationChanged)) => sharing.suspend(),
                Poll::Ready(Ok(ClientUpdate::ViewFinished(_)) | Err(_)) => sharing.finish(),
                _ => (),
            }
        }
        if let Some((at, through)) = self.0.receiver.desktop_pause.take() {
            self.pause(at, through);
        }
        update
    }

    /// Called on both sides of AppKit dispatch while this exact lane is
    /// retiring. No permission to resume until the new scope owns a picture.
    pub fn retire_video(&mut self, window: &WindowPresentation, lane: VideoScope) {
        self.0.retire_video(lane, window.report().enqueued);
        if let Some(files) = &self.0.files {
            files.stop();
        }
        if let Some(sharing) = &mut self.0.sharing {
            sharing.suspend();
        }
    }

    pub fn turn(
        &mut self,
        window: &mut WindowPresentation,
        client: &ClientConnection,
        render: bool,
        interactive: bool,
        connected: impl Fn() -> bool,
    ) -> Result<(), String> {
        self.0.pump(window, client, render, interactive, connected)
    }

    pub async fn flush(
        &mut self,
        window: &WindowPresentation,
        client: &mut ClientConnection,
        deadline: tokio::time::Instant,
        active_lane: bool,
        connected: impl Fn() -> bool,
    ) -> Result<(), SessionFailure> {
        self.flush_image(
            client,
            active_lane,
            || {
                let end = window.0.image_deadline()?.min(deadline);
                (tokio::time::Instant::now() < end).then_some(end)
            },
            connected,
        )
        .await
    }

    async fn flush_image(
        &mut self,
        client: &mut ClientConnection,
        active_lane: bool,
        current: impl Fn() -> Option<tokio::time::Instant>,
        connected: impl Fn() -> bool,
    ) -> Result<(), SessionFailure> {
        let restarting = self.0.retired_enqueued.is_some();
        if !active_lane && !restarting {
            self.0.disarm();
        }
        self.0
            .receiver
            .flush(
                &mut self.0.input,
                client,
                || {
                    if active_lane && !restarting {
                        current()
                    } else {
                        None
                    }
                },
                connected,
            )
            .await
    }

    pub fn report(&self) -> HandoffReport {
        HandoffReport {
            acquired: self.0.receiver.acquired,
            written: self.0.receiver.written,
            acquire_timeouts: self.0.receiver.acquire_timeouts,
            host_releases: self.0.receiver.host_releases,
            picture_refusals: self.0.receiver.picture_refusals,
            hover_resume_requests: self.0.receiver.hover_resume_requests,
            restart_hover_resumes: self.0.receiver.restart_hover_resumes,
            hover_resume_grants: self.0.receiver.hover_resume_grants,
            desktop_pauses: self.0.receiver.desktop_pauses,
            return_requests: self.0.receiver.return_requests,
            return_grants: self.0.receiver.return_grants,
            return_written: self.0.receiver.return_written,
            ..self.0.handoff
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interaction::interaction;
    use std::future::{pending, poll_fn};
    use tokio::time::{advance, sleep, timeout};
    use union_net::{InputLab, LogicalDesktop};

    #[test]
    fn fitted_image_edges_follow_resize_without_chrome_or_bars() {
        assert_eq!(image_point(800., 800., 640, 360, 20., 174.).hit, 0);
        let corner = image_point(800., 800., 640, 360, 800., 625.);
        assert_eq!((corner.hit, corner.x, corner.y), (1, 639, 359));
        assert_eq!(image_point(1280., 360., 640, 360, 319., 180.).hit, 0);
        let center = image_point(1280., 360., 640, 360, 640., 180.);
        assert_eq!((center.hit, center.x, center.y), (1, 319, 179));
        assert_eq!(image_point(f64::NAN, 800., 640, 360, 0., 0.).hit, 0);
    }

    #[test]
    fn native_drag_keeps_its_button_until_the_route_checks_ownership() {
        let drag = Edge {
            kind: 10,
            code: 1,
            x: 42,
            y: 53,
            ..Edge::default()
        };
        assert!(matches!(
            drag.event(),
            Some((
                _,
                Event::Drag {
                    button: MouseButton::Right,
                    x: 42,
                    y: 53
                }
            ))
        ));
        assert!(Edge { code: 5, ..drag }.event().is_none());
    }

    #[test]
    fn pointer_uses_current_video_pixels_after_aspect_and_resolution_change() {
        let point = |width, height, x, y| image_point(900., 900., width, height, x, y);
        assert_eq!(point(1920, 1080, 0., 150.).hit, 0);
        let origin = point(2496, 1664, 0., 150.);
        assert_eq!((origin.hit, origin.x, origin.y), (1, 0, 0));
        let corner = point(2496, 1664, 900., 750.);
        assert_eq!((corner.hit, corner.x, corner.y), (1, 2495, 1663));
        assert_eq!(point(0, 0, 450., 450.).hit, 0);
    }

    struct Sink(Cell<bool>);
    impl union_net::InteractiveInput for &Sink {
        fn eligible(&mut self) -> bool {
            true
        }
        fn suspended(&self) -> bool {
            self.0.get()
        }
        fn apply(&mut self, _: InputEvent, _: tokio::time::Instant) -> bool {
            panic!("no synthetic input on resume")
        }
        fn release(&mut self) -> bool {
            true
        }
    }

    fn owned(episode: u64) -> Batch {
        Batch {
            owned: episode,
            returning: 0,
            waiting: 0,
            count: 0,
            has_prior: 0,
            restore_attempted: 0,
            restore_requested: 0,
            resumed: 0,
            key_window_losses: 0,
            pause_cut: 0,
            events: [Edge::default(); 64],
        }
    }

    async fn flush_fresh(driver: &mut PairedInput, client: &mut ClientConnection) {
        driver
            .flush_image(client, true, || Some(Instant::now() + FRAME_AGE), || true)
            .await
            .unwrap();
    }

    async fn poll_input(driver: &mut PairedInput, client: &mut ClientConnection) {
        assert!(
            poll_fn(|cx| Poll::Ready(driver.poll_control(client, cx)))
                .await
                .is_pending()
        );
    }

    async fn acquire(driver: &mut PairedInput, client: &mut ClientConnection, episode: u64) {
        loop {
            flush_fresh(driver, client).await;
            poll_input(driver, client).await;
            if driver.0.ready() == episode {
                return;
            }
            sleep(Duration::from_millis(4)).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn clipboard_blocks_unacknowledged_paste_not_copy_and_never_replays_a_down() {
        struct Keys(RefCell<Vec<InputEvent>>);
        impl union_net::InteractiveInput for &Keys {
            fn eligible(&mut self) -> bool {
                true
            }
            fn apply(&mut self, event: InputEvent, _: Instant) -> bool {
                self.0.borrow_mut().push(event);
                true
            }
            fn release(&mut self) -> bool {
                true
            }
        }

        let lab = InputLab::new_interactive().unwrap();
        let (host, mut client) = lab.pair().await.unwrap();
        let keys = Keys(RefCell::default());
        let mut sink = &keys;
        let scenario = async {
            let mut driver = PairedInput(Routing::new(
                Input::paired(&client).unwrap(),
                Session::default(),
            ));
            driver.enable_clipboard(&client, Directions::default());
            assert!(driver.clipboard_stats().is_none());
            driver.0.accept(&owned(1), &client).unwrap();
            acquire(&mut driver, &mut client, 1).await;
            let edge = |kind, code, modifiers| Edge {
                kind,
                code,
                modifiers,
                ..Edge::default()
            };
            let batch = |events: &[Edge]| {
                let mut batch = owned(1);
                batch.count = events.len() as u32;
                batch.events[..events.len()].copy_from_slice(events);
                batch
            };
            // No text handshake and no native owner. Even if a receipt
            // arrives before the repeat/up, the down was never admitted.
            driver.0.sharing = Some(Sharing::new(None, true));
            let blocked = batch(&[
                edge(1, 0x3e, 8),
                edge(1, 0x08, 8),
                edge(2, 0x08, 8),
                edge(1, 0x09, 8),
            ]);
            driver.0.accept(&blocked, &client).unwrap();
            flush_fresh(&mut driver, &mut client).await;
            assert_eq!(driver.report().written, 3);
            driver.0.sharing = None;
            let fresh = batch(&[
                edge(3, 0x09, 8),
                edge(2, 0x3e, 0),
                edge(2, 0x09, 0),
                edge(1, 0x3b, 4),
                edge(1, 0x09, 4),
                edge(2, 0x09, 4),
                edge(2, 0x3b, 0),
            ]);
            driver.0.accept(&fresh, &client).unwrap();
            flush_fresh(&mut driver, &mut client).await;
            assert_eq!(driver.report().written, 8);
            while keys.0.borrow().len() < 8 {
                poll_input(&mut driver, &mut client).await;
                sleep(Duration::from_millis(1)).await;
            }
            let key = |code| HeldInput::Key(translate_ansi_key_code(code).unwrap());
            assert_eq!(
                *keys.0.borrow(),
                [
                    InputEvent::Down(key(0x3e)),
                    InputEvent::Down(key(0x08)),
                    InputEvent::Up(key(0x08)),
                    InputEvent::Up(key(0x3e)),
                    InputEvent::Down(key(0x3b)),
                    InputEvent::Down(key(0x09)),
                    InputEvent::Up(key(0x09)),
                    InputEvent::Up(key(0x3b)),
                ]
            );
            client.disconnect_view().await.unwrap();
        };
        let (result, ()) = timeout(Duration::from_secs(3), async {
            tokio::join!(host.run_desktop(pending(), || {}, &mut sink), scenario)
        })
        .await
        .unwrap();
        result.unwrap();
        lab.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn restart_hover_needs_the_verified_successor_picture_then_a_distinct_grant() {
        use union_core::wire::ViewFinished;

        for reset_first in [true, false] {
            let lab = InputLab::new_interactive().unwrap();
            let (host, mut client) = lab.pair().await.unwrap();
            let control = host.control();
            let terminal = ViewFinished {
                session: host.info().session,
                requested_seconds: 1,
                capture_elapsed_us: 1_000_000,
                frames_published: 2,
            };
            let sink = Sink(Cell::new(false));
            let mut receiver = &sink;
            let (finish, finished) = tokio::sync::oneshot::channel();
            let scenario = async {
                let mut driver = PairedInput(Routing::new(
                    Input::paired(&client).unwrap(),
                    Session::default(),
                ));
                let mut batch = owned(1);
                driver.0.accept(&batch, &client).unwrap();
                acquire(&mut driver, &mut client, 1).await;
                let old = client.presentation_authority().current_scope().unwrap();
                // Reset or notice can beat flush after the native turn.
                batch.count = 1;
                batch.events[0].kind = 6;
                driver.0.accept(&batch, &client).unwrap();
                if reset_first {
                    driver.0.retire_video(old, 12);
                    assert_eq!(driver.0.ready(), 0);
                    assert_eq!(
                        driver.0.restart_gate(old, Some(13)),
                        ImageGate::RestartWaiting
                    );
                    driver.0.waited(1);
                    driver
                        .flush_image(&mut client, false, || panic!("retired picture"), || true)
                        .await
                        .unwrap();
                    assert_eq!(client.lease_id(), None);
                }
                control.advance_generation().unwrap();
                assert_eq!(
                    poll_fn(|cx| driver.poll_control(&mut client, cx))
                        .await
                        .unwrap(),
                    ClientUpdate::GenerationChanged
                );
                assert_eq!(driver.0.input.paused_hover(), Some(LocalFocusEpisode(1)));
                assert_eq!(client.lease_id(), None);
                assert_eq!(driver.0.ready(), 0);
                assert_eq!(driver.0.restore(&client), 0);
                let next = client.presentation_authority().current_scope().unwrap();
                driver.0.retire_video(old, 12);
                if !reset_first {
                    // Even a prompt first display cannot skip native disarm.
                    assert_eq!(
                        driver.0.restart_gate(next, Some(13)),
                        ImageGate::RestartWaiting
                    );
                }
                for active in [false, false, true] {
                    // The worker can advance before the new renderer has a
                    // picture. An active lane alone must not start Acquire.
                    assert_eq!(driver.0.restart_gate(next, None), ImageGate::RestartWaiting);
                    driver.0.waited(1);
                    driver
                        .flush_image(&mut client, active, || panic!("not displayed"), || true)
                        .await
                        .unwrap();
                    assert_eq!(driver.0.input.requested_hover(), None);
                    assert_eq!(driver.0.ready(), 0);
                }
                assert_eq!(driver.report().restart_hover_waits, 1);
                assert_eq!(driver.report().restart_hover_resumes, 0);
                for invalid in [
                    VideoScope {
                        session_id: [0; 16],
                        ..next
                    },
                    VideoScope {
                        video_generation: old.video_generation,
                        ..next
                    },
                    VideoScope {
                        control_generation: next.control_generation + 1,
                        ..next
                    },
                ] {
                    assert_eq!(
                        driver.0.restart_gate(invalid, Some(13)),
                        ImageGate::Unavailable
                    );
                }
                assert_eq!(
                    driver.0.restart_gate(old, Some(13)),
                    ImageGate::RestartWaiting
                );
                assert_eq!(
                    driver.0.restart_gate(next, Some(12)),
                    ImageGate::RestartWaiting
                );
                assert_eq!(driver.0.restart_gate(next, Some(13)), ImageGate::Fresh);
                batch.owned = 2;
                batch.count = 0;
                batch.resumed = 1;
                driver.0.accept(&batch, &client).unwrap();
                assert_eq!(driver.report().restart_hover_resumes, 0);
                assert_eq!(driver.report().hover_resume_requests, 0);
                assert_eq!(driver.report().acquired, 1);
                assert_eq!(driver.0.ready(), 0);
                flush_fresh(&mut driver, &mut client).await;
                assert_eq!(driver.report().restart_hover_resumes, 1);
                assert_eq!(driver.report().hover_resume_requests, 1);
                assert_eq!(driver.report().hover_resume_grants, 0);
                acquire(&mut driver, &mut client, 2).await;
                assert_eq!(driver.report().hover_resume_grants, 1);
                assert_eq!(driver.report().acquired, 2);
                assert_eq!(driver.report().written, 0);

                driver.0.retire_video(next, 15);
                driver.0.waited(0); // The pointer left during removal.
                driver.0.retire_video(next, 15);
                assert_eq!(driver.report().hover_wait_vetoes, 1);
                assert_eq!(driver.0.input.paused_hover(), None);
                assert_eq!(
                    driver.0.restart_gate(next, Some(16)),
                    ImageGate::Unavailable
                );
                assert_eq!(driver.report().restart_hover_waits, 1);
                finish.send(terminal).unwrap();
                assert_eq!(
                    poll_fn(|cx| driver.poll_control(&mut client, cx))
                        .await
                        .unwrap(),
                    ClientUpdate::ViewFinished(terminal)
                );
                client.shutdown().await.unwrap();
            };
            let (result, ()) = timeout(Duration::from_secs(5), async {
                tokio::join!(
                    host.run_interactive(async { finished.await.ok() }, || {}, &mut receiver),
                    scenario
                )
            })
            .await
            .unwrap();
            result.unwrap();
            lab.shutdown().await.unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn quiet_hover_requires_a_new_picture_and_new_grant_without_an_exit() {
        use union_core::wire::ViewFinished;

        let lab = InputLab::new_interactive().unwrap();
        let (host, mut client) = lab.pair().await.unwrap();
        let terminal = ViewFinished {
            session: host.info().session,
            requested_seconds: 300,
            capture_elapsed_us: 300_000_000,
            frames_published: 4,
        };
        let sink = Sink(Cell::new(false));
        let mut receiver = &sink;
        let (finish, finished) = tokio::sync::oneshot::channel();
        let scenario = async {
            let mut driver = PairedInput(Routing::new(
                Input::paired(&client).unwrap(),
                Session::default(),
            ));
            let mut batch = owned(1);
            driver.0.accept(&batch, &client).unwrap();
            let mut last_lease = None;
            for picture in [1, 3, 4] {
                acquire(&mut driver, &mut client, batch.owned).await;
                assert_ne!(client.lease_id(), last_lease);
                last_lease = client.lease_id();
                if picture == 4 {
                    break;
                }
                batch.count = 2;
                batch.events[0].kind = 6;
                batch.events[1].kind = 9;
                batch.events[1].dy = 120;
                if picture == 1 {
                    // Host expiration can reach us between staging motion
                    // and flushing it. Neither record may reach the sink.
                    driver.0.accept(&batch, &client).unwrap();
                    sink.0.set(true);
                    while driver.0.ready() != 0 {
                        sleep(Duration::from_millis(5)).await;
                        assert!(
                            poll_fn(|cx| Poll::Ready(driver.poll_control(&mut client, cx)))
                                .await
                                .is_pending()
                        );
                    }
                    assert_eq!(
                        driver.0.image_gate(true, true, true, picture, picture),
                        ImageGate::Waiting
                    );
                    sink.0.set(false);
                } else {
                    // Local expiration must order a release even if the host
                    // still has a fresh frame.
                    batch.resumed = 0;
                    driver.0.expire_after_pump(&batch, &client).unwrap();
                    driver
                        .0
                        .receiver
                        .flush(&mut driver.0.input, &mut client, || None, || true)
                        .await
                        .unwrap();
                    assert_eq!(
                        driver.0.image_gate(true, false, true, picture, picture + 1),
                        ImageGate::Waiting
                    );
                }
                assert_eq!(driver.0.ready(), 0);
                if picture == 1 {
                    assert_eq!(
                        driver.0.image_gate(true, true, true, picture, picture),
                        ImageGate::Waiting
                    );
                }
                assert_eq!(
                    driver
                        .0
                        .image_gate(true, true, true, picture + 1, picture + 1),
                    ImageGate::Fresh
                );
                batch.owned += 1;
                batch.count = 0;
                batch.resumed = 1;
                driver.0.accept(&batch, &client).unwrap();
                assert_eq!(driver.0.ready(), 0, "fresh pixels alone cannot send input");
                if picture == 1 {
                    // Issue the renewed Acquire, but don't poll its ACK.
                    // A second gap must order its cancellation, even if the
                    // host has already granted it by the next control poll.
                    driver
                        .0
                        .receiver
                        .flush(
                            &mut driver.0.input,
                            &mut client,
                            || Some(Instant::now() + Duration::from_millis(250)),
                            || true,
                        )
                        .await
                        .unwrap();
                    assert_eq!(
                        driver.0.image_gate(true, false, false, 2, 2),
                        ImageGate::Waiting
                    );
                    driver
                        .0
                        .receiver
                        .flush(&mut driver.0.input, &mut client, || None, || true)
                        .await
                        .unwrap();
                    assert_eq!(
                        driver.0.image_gate(true, true, true, 2, 2),
                        ImageGate::Waiting
                    );
                    assert_eq!(
                        driver.0.image_gate(true, true, true, 2, 3),
                        ImageGate::Fresh
                    );
                    batch.owned += 1;
                    driver.0.accept(&batch, &client).unwrap();
                    assert_eq!(driver.0.ready(), 0);
                }
            }
            assert_eq!(driver.report().entries, 1);
            assert_eq!(driver.report().hover_resume_requests, 3);
            assert_eq!(driver.report().hover_resume_grants, 2);
            assert_eq!(driver.report().host_releases, 1);
            assert_eq!(driver.report().picture_refusals, 0);
            assert_eq!(driver.report().picture_waits, 3);
            assert_eq!(driver.report().acquired, 3);
            assert_eq!(driver.report().desktop_pauses, 0);
            assert_eq!(driver.report().hover_wait_vetoes, 0);
            assert_eq!(driver.report().acquire_timeouts, 0);
            driver.0.input.leave();
            assert_eq!(
                driver.0.image_gate(true, true, true, 4, 5),
                ImageGate::Unavailable,
                "a retired request must not strand an amber border or auto-retry"
            );
            finish.send(terminal).unwrap();
            assert_eq!(
                poll_fn(|cx| driver.poll_control(&mut client, cx))
                    .await
                    .unwrap(),
                ClientUpdate::ViewFinished(terminal)
            );
            client.shutdown().await.unwrap();
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(
                host.run_interactive(async { finished.await.ok() }, || {}, &mut receiver),
                scenario
            )
        })
        .await
        .unwrap();
        result.unwrap();
        lab.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn suspended_acquire_preserves_only_renewal_until_new_pixels_and_a_distinct_grant() {
        let lab = InputLab::new_interactive().unwrap();
        let (host, mut client) = lab.pair().await.unwrap();
        let sink = Sink(Cell::new(true));
        let mut receiver = &sink;
        let scenario = async {
            let mut driver = PairedInput(Routing::new(
                Input::paired(&client).unwrap(),
                Session::default(),
            ));

            // A first crossing into a suspended picture is not renewable.
            driver.0.accept(&owned(1), &client).unwrap();
            flush_fresh(&mut driver, &mut client).await;
            while driver.report().picture_refusals == 0 {
                sleep(Duration::from_millis(1)).await;
                poll_input(&mut driver, &mut client).await;
            }
            assert_eq!(driver.0.ready(), 0);
            assert_eq!(driver.0.input.paused_hover(), None);
            assert_eq!(
                driver.0.image_gate(true, true, true, 1, 2),
                ImageGate::Unavailable
            );
            driver.0.disarm();
            sink.0.set(false);
            let mut batch = owned(2);
            driver.0.accept(&batch, &client).unwrap();
            acquire(&mut driver, &mut client, 2).await;
            let old = client.lease_id().unwrap();

            // Drop even neutral movement rather than replaying it on recovery.
            batch.count = 1;
            batch.events[0].kind = 6;
            driver.0.accept(&batch, &client).unwrap();
            assert_eq!(
                driver.0.image_gate(true, false, false, 2, 2),
                ImageGate::Waiting
            );
            driver.0.waited(2);
            flush_fresh(&mut driver, &mut client).await;
            assert_eq!(client.lease_id(), None);
            assert_eq!(
                driver.0.image_gate(true, true, true, 2, 3),
                ImageGate::Fresh
            );

            // The replacement expires in AppKit dispatch. Advance its native
            // episode, but no request or grant may escape that turn.
            batch.owned = 3;
            batch.count = 0;
            batch.resumed = 1;
            driver.0.expire_after_pump(&batch, &client).unwrap();
            flush_fresh(&mut driver, &mut client).await;
            assert_eq!(driver.report().hover_resume_requests, 0);
            assert_eq!(driver.report().hover_resume_grants, 0);
            assert_eq!(
                driver.0.image_gate(true, true, true, 3, 3),
                ImageGate::Waiting
            );
            driver.0.waited(3);
            assert_eq!(
                driver.0.image_gate(true, true, true, 3, 4),
                ImageGate::Fresh
            );

            // The next picture is fresh here, but fenced on the host.
            sink.0.set(true);
            batch.owned = 4;
            driver.0.accept(&batch, &client).unwrap();
            flush_fresh(&mut driver, &mut client).await;
            while driver.report().picture_refusals == 1 {
                sleep(Duration::from_millis(1)).await;
                poll_input(&mut driver, &mut client).await;
            }
            assert_eq!(driver.report().hover_resume_requests, 1);
            assert_eq!(driver.report().hover_resume_grants, 0);
            assert_eq!(driver.0.ready(), 0);
            assert_eq!(driver.0.input.requested_hover(), None);
            assert_eq!(driver.0.input.paused_hover(), Some(LocalFocusEpisode(4)));
            assert_eq!(
                driver.0.image_gate(true, true, true, 4, 4),
                ImageGate::Waiting
            );
            driver.0.waited(4);
            sink.0.set(false);
            assert_eq!(
                driver.0.image_gate(true, true, true, 4, 4),
                ImageGate::Waiting
            );
            assert_eq!(
                driver.0.image_gate(true, true, true, 4, 5),
                ImageGate::Waiting,
                "fast pictures cannot cause a refusal loop"
            );
            driver.0.waited(4);
            flush_fresh(&mut driver, &mut client).await;
            assert_eq!(driver.report().hover_resume_requests, 1);
            advance(Duration::from_millis(100)).await;
            assert_eq!(
                driver.0.image_gate(true, true, true, 5, 5),
                ImageGate::Fresh
            );
            batch.owned = 5;
            driver.0.accept(&batch, &client).unwrap();
            flush_fresh(&mut driver, &mut client).await;
            assert_eq!(driver.0.ready(), 0);
            assert_eq!(driver.report().hover_resume_requests, 2);
            assert_eq!(driver.report().hover_resume_grants, 0);
            acquire(&mut driver, &mut client, 5).await;
            assert_ne!(client.lease_id().unwrap(), old);
            let report = driver.report();
            assert_eq!(report.acquired, 2);
            assert_eq!(report.hover_resume_grants, 1);
            assert_eq!(report.host_releases, 0);
            assert_eq!(report.picture_refusals, 2);
            assert_eq!(report.acquire_timeouts, 0);
            assert_eq!(report.written, 0);
            client.disconnect_view().await.unwrap();
        };
        let (result, ()) = timeout(Duration::from_secs(3), async {
            tokio::join!(host.run_desktop(pending(), || {}, &mut receiver), scenario)
        })
        .await
        .unwrap();
        result.unwrap();
        lab.shutdown().await.unwrap();
    }

    // Only the validated physical Shift effect is admitted. The test
    // receiver has no native handles and a one-key pressed ledger.
    #[derive(Default)]
    struct Receiver {
        held: Cell<bool>,
        releases: Cell<u32>,
        desktop: Cell<bool>,
        interruptions: Cell<Option<u64>>,
    }
    impl union_net::InteractiveInput for &Receiver {
        fn eligible(&mut self) -> bool {
            true
        }
        fn suspended(&self) -> bool {
            self.desktop.get()
        }
        fn desktop_paused(&self) -> bool {
            self.desktop.get()
        }
        fn desktop_interruptions(&self) -> Option<u64> {
            self.interruptions.get()
        }
        fn apply(&mut self, event: InputEvent, cutoff: Instant) -> bool {
            assert!(Instant::now() < cutoff);
            assert_eq!(
                event,
                InputEvent::Down(HeldInput::Key(Key {
                    scan: 0x2a,
                    extended: false,
                }))
            );
            !self.held.replace(true)
        }
        fn release(&mut self) -> bool {
            if self.held.replace(false) {
                self.releases.set(self.releases.get() + 1);
            }
            true
        }
    }

    #[tokio::test(start_paused = true)]
    async fn desktop_return_requires_new_grant_before_pointer_and_text_reach_host() {
        #[derive(Default)]
        struct Sink {
            paused: Cell<bool>,
            events: RefCell<Vec<InputEvent>>,
        }
        impl union_net::InteractiveInput for &Sink {
            fn eligible(&mut self) -> bool {
                true
            }
            fn suspended(&self) -> bool {
                self.paused.get()
            }
            fn desktop_paused(&self) -> bool {
                self.paused.get()
            }
            fn apply(&mut self, event: InputEvent, _: Instant) -> bool {
                assert!(!self.paused.get());
                self.events.borrow_mut().push(event);
                true
            }
            fn release(&mut self) -> bool {
                true
            }
        }

        let lab = InputLab::new_interactive().unwrap();
        let (host, mut client) = lab.pair().await.unwrap();
        let sink = Sink::default();
        let mut owner = &sink;
        let scenario = async {
            let mut driver = PairedInput(Routing::new(
                Input::paired(&client).unwrap(),
                Session::default(),
            ));
            driver.0.accept(&owned(1), &client).unwrap();
            acquire(&mut driver, &mut client, 1).await;
            for episode in 2..=3 {
                let prior = client.lease_id().unwrap();
                sink.paused.set(true);
                while driver.report().desktop_pauses < episode as u32 - 1 {
                    poll_input(&mut driver, &mut client).await;
                    sleep(Duration::from_millis(5)).await;
                }
                assert_eq!(driver.report().return_written, 0);
                assert_eq!(driver.report().return_grants, 0);
                assert_eq!(
                    driver.0.desktop_gate(1, None),
                    Some(ImageGate::DesktopPaused)
                );
                // Let the memory transport deliver pending ACKs during the
                // pause, rather than advancing its RTT by the entire gap.
                sleep(Duration::from_millis(2785)).await;
                sink.paused.set(false);
                assert_eq!(
                    driver
                        .0
                        .desktop_gate(2, Some((2, Instant::now() + FRAME_AGE))),
                    Some(ImageGate::Fresh)
                );
                driver.0.desktop_pause = None;
                let mut batch = owned(episode);
                batch.count = 1;
                batch.events[0] = Edge {
                    kind: 4,
                    scalar: 'z' as u32,
                    ..Edge::default()
                };
                driver.0.accept(&batch, &client).unwrap();
                acquire(&mut driver, &mut client, episode).await;
                assert_ne!(client.lease_id().unwrap(), prior);
                assert!(sink.events.borrow().is_empty());
                batch.count = 2;
                batch.events[0] = Edge {
                    kind: 6,
                    x: 34,
                    y: 57,
                    ..Edge::default()
                };
                batch.events[1] = Edge {
                    kind: 4,
                    scalar: 'a' as u32,
                    ..Edge::default()
                };
                driver.0.accept(&batch, &client).unwrap();
                flush_fresh(&mut driver, &mut client).await;
                while sink.events.borrow().len() < 2 {
                    sleep(Duration::from_millis(5)).await;
                }
                assert_eq!(
                    sink.events.take(),
                    [InputEvent::Pointer { x: 34, y: 57 }, InputEvent::Text('a')]
                );
                let report = driver.report();
                assert_eq!(
                    (
                        report.return_requests,
                        report.return_grants,
                        report.return_written
                    ),
                    (1, 1, 2)
                );
            }
            client.disconnect_view().await.unwrap();
        };
        let (result, ()) = timeout(Duration::from_secs(8), async {
            tokio::join!(host.run_desktop(pending(), || {}, &mut owner), scenario)
        })
        .await
        .unwrap();
        result.unwrap();
        lab.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn desktop_pause_overrides_held_input_quiet_hover_and_racing_leaves() {
        enum Cut {
            Held,
            Neutral,
            Waiting,
            Renewing,
            Returning,
        }
        let lab = InputLab::new_interactive().unwrap();
        let (host, mut client) = lab.pair().await.unwrap();
        let mut status = host.control().status();
        let receiver = Receiver::default();
        let mut sink = &receiver;
        let scenario = async {
            let owner = client.info();
            let mut driver = PairedInput(Routing::new(
                Input::paired(&client).unwrap(),
                Session::default(),
            ));
            let mut episode = 0;
            let mut previous = None;
            for cut in [
                Cut::Held,
                Cut::Neutral,
                Cut::Waiting,
                Cut::Renewing,
                Cut::Returning,
            ] {
                episode += 1;
                let mut batch = owned(episode);
                driver.0.accept(&batch, &client).unwrap();
                acquire(&mut driver, &mut client, episode).await;
                let lease = client.lease_id().unwrap();
                assert_ne!(previous.replace(lease), Some(lease));
                if matches!(cut, Cut::Held) {
                    batch.count = 1;
                    batch.events[0] = Edge {
                        kind: 1,
                        code: 0x38,
                        modifiers: 1,
                        ..Edge::default()
                    };
                    driver.0.accept(&batch, &client).unwrap();
                    flush_fresh(&mut driver, &mut client).await;
                    while !receiver.held.get() {
                        sleep(Duration::from_millis(1)).await;
                    }
                    // A successful renewal can be queued immediately ahead
                    // of the pause. It must not outlive the revoked lease.
                    advance(Duration::from_millis(
                        union_core::lease::LEASE_TIMEOUT_MS / 3,
                    ))
                    .await;
                    flush_fresh(&mut driver, &mut client).await;
                    status.wait_for(|s| s.heartbeats != 0).await.unwrap();
                    // This queued motion must be discarded along with Shift.
                    batch.events[0].kind = 6;
                    driver.0.accept(&batch, &client).unwrap();
                }

                receiver.desktop.set(true);
                // Leave the authenticated receipt unread until after an
                // optional ordinary gap, ordered cleanup or local renewal.
                status.wait_for(|s| s.lease_id.is_none()).await.unwrap();
                assert!(!receiver.held.get());
                if matches!(cut, Cut::Waiting | Cut::Renewing) {
                    assert_eq!(
                        driver.0.image_gate(true, false, false, 8, 8),
                        ImageGate::Waiting
                    );
                    driver.0.waited(episode);
                    flush_fresh(&mut driver, &mut client).await;
                    assert_eq!(
                        driver.0.input.paused_hover(),
                        Some(LocalFocusEpisode(episode))
                    );
                    if matches!(cut, Cut::Renewing) {
                        assert_eq!(
                            driver.0.image_gate(true, true, true, 8, 9),
                            ImageGate::Fresh
                        );
                        episode += 1;
                        batch.owned = episode;
                        batch.resumed = 1;
                        driver.0.accept(&batch, &client).unwrap();
                        assert_eq!(
                            driver.0.input.requested_hover(),
                            Some(LocalFocusEpisode(episode))
                        );
                    }
                } else if matches!(cut, Cut::Returning) {
                    batch.owned = 0;
                    batch.returning = episode;
                    driver.0.accept(&batch, &client).unwrap();
                    flush_fresh(&mut driver, &mut client).await;
                    assert_eq!(
                        driver.0.input.ordered_release(),
                        Some((LocalFocusEpisode(episode), lease))
                    );
                }

                let pauses = driver.report().desktop_pauses;
                loop {
                    poll_input(&mut driver, &mut client).await;
                    if driver.report().desktop_pauses != pauses {
                        break;
                    }
                    sleep(Duration::from_millis(1)).await;
                }
                assert_eq!(driver.report().desktop_pauses, pauses + 1);
                assert_eq!(driver.0.ready(), 0);
                assert_eq!(driver.0.restore(&client), 0);
                assert_eq!(driver.0.input.ordered_release(), None);
                assert_eq!(driver.0.input.requested_hover(), None);
                assert_eq!(driver.0.input.paused_hover(), None);
                assert_eq!(driver.0.returning, None);
                assert!(client.input_scope().is_none());
                assert_eq!(client.last_interactive_release(), None);

                let masked = Some(ImageGate::DesktopPaused);
                let displayed = |n| Some((n, Instant::now() + FRAME_AGE));
                assert_eq!(driver.0.desktop_gate(12, displayed(10)), masked);
                advance(Duration::from_millis(249)).await;
                let queued = displayed(13);
                assert_eq!(driver.0.desktop_gate(13, queued), masked);
                advance(Duration::from_millis(2)).await;
                let lane = client.presentation_authority().current_scope().unwrap();
                driver.0.retire_video(lane, 13);
                driver.0.disarm();
                assert_eq!(driver.0.desktop_gate(13, None), masked);
                assert_eq!(driver.0.desktop_gate(13, displayed(12)), masked);
                assert_eq!(driver.0.desktop_gate(13, queued), masked);
                receiver.desktop.set(false);
                assert_eq!(
                    driver.0.desktop_gate(14, displayed(14)),
                    Some(ImageGate::Fresh)
                );
                // Dispatch can still expire the proposed reveal.
                assert_eq!(driver.0.desktop_gate(14, None), masked);
                driver.0.desktop_pause = None; // successful native commit
                driver.0.accept(&owned(0), &client).unwrap();
                flush_fresh(&mut driver, &mut client).await;
                assert_eq!(client.live_info(), Some(owner));
                assert_eq!(client.lease_id(), None);
                assert_eq!(driver.0.input.requested_hover(), None);
                assert_eq!(driver.report().acquired, u64::from(pauses + 1));
                assert_eq!(driver.report().written, 1);
            }
            assert_eq!(receiver.releases.get(), 1);
            assert_eq!(driver.report().hover_resume_requests, 0);
            assert_eq!(driver.report().hover_resume_grants, 0);
            assert_eq!(driver.report().picture_refusals, 0);
            assert_eq!(driver.report().host_releases, 0);
            assert_eq!(driver.report().hover_wait_vetoes, 0);
            assert_eq!(driver.report().acquire_timeouts, 0);
            client.disconnect_view().await.unwrap();
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(host.run_desktop(pending(), || {}, &mut sink), scenario)
        })
        .await
        .unwrap();
        result.unwrap();
        lab.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn queued_interruptions_count_each_notice_but_keep_the_latest_cut() {
        let lab = InputLab::new_interactive().unwrap();
        let (host, mut client) = lab.pair().await.unwrap();
        let receiver = Receiver::default();
        receiver.interruptions.set(Some(0));
        let mut sink = &receiver;
        let scenario = async {
            let mut driver = PairedInput(Routing::new(
                Input::paired(&client).unwrap(),
                Session::default(),
            ));
            for count in 1..=2 {
                receiver.interruptions.set(Some(count));
                sleep(Duration::from_millis(150)).await;
            }
            poll_input(&mut driver, &mut client).await;
            assert_eq!(driver.report().desktop_pauses, 2);
            assert_eq!(
                driver.0.desktop_gate(2, None),
                Some(ImageGate::DesktopPaused)
            );
            assert!(client.lease_id().is_none());
            client.disconnect_view().await.unwrap();
        };
        let (result, ()) = tokio::join!(host.run_desktop(pending(), || {}, &mut sink), scenario);
        result.unwrap();
        lab.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn unleased_desktop_notice_cancels_a_crossed_hover_request() {
        let lab = InputLab::new_interactive().unwrap();
        let (host, mut client) = lab.pair().await.unwrap();
        let receiver = Receiver::default();
        receiver.interruptions.set(Some(0));
        let mut sink = &receiver;
        let scenario = async {
            let mut driver = PairedInput(Routing::new(
                Input::paired(&client).unwrap(),
                Session::default(),
            ));
            receiver.desktop.set(true);
            receiver.interruptions.set(Some(1));
            driver.0.accept(&owned(1), &client).unwrap();
            flush_fresh(&mut driver, &mut client).await;
            while driver.report().desktop_pauses == 0 {
                poll_input(&mut driver, &mut client).await;
                sleep(Duration::from_millis(1)).await;
            }
            flush_fresh(&mut driver, &mut client).await;
            assert!(driver.0.input.requested_hover().is_none());
            assert_eq!(
                driver.0.desktop_gate(1, None),
                Some(ImageGate::DesktopPaused)
            );
            receiver.desktop.set(false);
            advance(FRAME_AGE + Duration::from_millis(1)).await;
            assert_eq!(
                driver
                    .0
                    .desktop_gate(2, Some((2, Instant::now() + FRAME_AGE))),
                Some(ImageGate::Fresh)
            );
            driver.0.desktop_pause = None; // successful native commit
            driver.0.accept(&owned(2), &client).unwrap();
            acquire(&mut driver, &mut client, 2).await;
            assert_eq!(driver.report().acquired, 1);
            client.disconnect_view().await.unwrap();
        };
        let (result, ()) = timeout(Duration::from_secs(3), async {
            tokio::join!(host.run_desktop(pending(), || {}, &mut sink), scenario)
        })
        .await
        .unwrap();
        result.unwrap();
        lab.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn missing_or_late_acquire_ack_is_counted_once_and_never_retried() {
        for (poll_first, renewal) in [(true, false), (false, false), (true, true), (false, true)] {
            let lab = InputLab::new_interactive().unwrap();
            let (host, mut client) = lab.pair().await.unwrap();
            let mut status = host.control().status();
            let receiver = Receiver::default();
            let mut sink = &receiver;
            let scenario = async {
                let mut driver = PairedInput(Routing::new(
                    Input::paired(&client).unwrap(),
                    Session::default(),
                ));
                driver.0.accept(&owned(1), &client).unwrap();
                let mut prior = None;
                if renewal {
                    acquire(&mut driver, &mut client, 1).await;
                    prior = client.lease_id();
                    assert_eq!(
                        driver.0.image_gate(true, false, false, 1, 1),
                        ImageGate::Waiting
                    );
                    driver.0.waited(1);
                    flush_fresh(&mut driver, &mut client).await;
                    assert_eq!(
                        driver.0.image_gate(true, true, true, 1, 2),
                        ImageGate::Fresh
                    );
                    let mut batch = owned(2);
                    batch.resumed = 1;
                    driver.0.accept(&batch, &client).unwrap();
                }
                flush_fresh(&mut driver, &mut client).await;
                status
                    .wait_for(|s| s.lease_id.is_some() && s.lease_id != prior)
                    .await
                    .unwrap();
                // The ACK can arrive after the local cutoff or after the
                // corresponding cancellation. Neither can authorize control.
                // Stall the viewer, not QUIC: let the ACK reach the receive
                // queue without jumping over the transport's own timers.
                sleep(Duration::from_millis(union_core::lease::LEASE_TIMEOUT_MS)).await;
                if poll_first {
                    poll_input(&mut driver, &mut client).await;
                    assert_eq!(driver.report().acquire_timeouts, 1);
                }
                flush_fresh(&mut driver, &mut client).await;
                poll_input(&mut driver, &mut client).await;
                flush_fresh(&mut driver, &mut client).await;
                assert_eq!(driver.0.ready(), 0);
                assert_eq!(
                    driver.0.image_gate(true, true, true, 1, 2),
                    ImageGate::Unavailable
                );
                assert_eq!(driver.report().acquire_timeouts, 1);
                assert_eq!(driver.report().acquired, u64::from(renewal));
                assert_eq!(driver.report().hover_resume_requests, u32::from(renewal));
                assert_eq!(driver.report().hover_resume_grants, 0);
                assert_eq!(driver.report().picture_refusals, 0);
                client.disconnect_view().await.unwrap();
            };
            let (result, ()) = timeout(Duration::from_secs(3), async {
                tokio::join!(host.run_desktop(pending(), || {}, &mut sink), scenario)
            })
            .await
            .expect("late acquire scenario did not settle");
            result.unwrap();
            lab.shutdown().await.unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn paired_cursor_renews_matches_release_and_retires_input_before_video_finish() {
        use union_core::wire::ViewFinished;

        let lab = InputLab::new_interactive().unwrap();
        let (host, mut client) = lab.pair().await.unwrap();
        let control = host.control();
        let mut status = control.status();
        let terminal = ViewFinished {
            session: host.info().session,
            requested_seconds: 1,
            capture_elapsed_us: 1_000_000,
            frames_published: 1,
        };
        let receiver = Receiver::default();
        let (finish, finished) = tokio::sync::oneshot::channel();
        let scenario = async {
            let mut driver = PairedInput(Routing::new(
                Input::paired(&client).unwrap(),
                Session::default(),
            ));
            let mut batch = Batch {
                owned: 1,
                returning: 0,
                waiting: 0,
                count: 1,
                has_prior: 1,
                restore_attempted: 0,
                restore_requested: 0,
                resumed: 0,
                key_window_losses: 0,
                pause_cut: 0,
                events: [Edge::default(); 64],
            };
            batch.events[0] = Edge {
                kind: 1,
                code: 0x38,
                modifiers: 1,
                ..Edge::default()
            };
            // Pump the very same scheduler edge as the viewer, without a
            // renderer. An input receipt never reaches video recovery.
            let mut send_finish = Some(finish);
            let mut step = 0;
            loop {
                let update = poll_fn(|cx| Poll::Ready(driver.poll_control(&mut client, cx))).await;
                let route = &mut driver.0;
                match update {
                    Poll::Ready(Ok(ClientUpdate::ViewFinished(view))) => {
                        assert_eq!(step, 7);
                        assert_eq!(view, terminal);
                        assert!(!receiver.held.get());
                        assert_eq!(receiver.releases.get(), 3);
                        assert!(!route.input.ready());
                        assert_eq!(route.restore(&client), 0);
                        batch.owned = 5;
                        assert!(route.accept(&batch, &client).is_err());
                        assert!(
                            client.live_info().is_some(),
                            "video owner must still drain EOF"
                        );
                        break;
                    }
                    Poll::Ready(Ok(ClientUpdate::GenerationChanged)) => {
                        assert_eq!(step, 5);
                        assert!(!receiver.held.get());
                        assert_eq!(receiver.releases.get(), 2);
                        assert_eq!(route.ready(), 0);
                        assert_eq!(route.restore(&client), 0);
                        batch.owned = 3;
                        route.accept(&batch, &client).unwrap();
                        step = 6;
                    }
                    Poll::Ready(other) => panic!("unexpected video update: {other:?}"),
                    Poll::Pending => match step {
                        0 => {
                            route.accept(&batch, &client).unwrap();
                            assert_eq!(route.ready(), 0);
                            step = 1;
                        }
                        1 if route.ready() == 1 => {
                            assert!(!receiver.held.get());
                            route.accept(&batch, &client).unwrap();
                            step = 2;
                        }
                        2 if status.snapshot().heartbeats >= 4 => {
                            assert!(receiver.held.get());
                            assert_eq!(route.ready(), 1);
                            batch.owned = 0;
                            batch.returning = 1;
                            route.accept(&batch, &client).unwrap();
                            assert_eq!(route.restore(&client), 0);
                            step = 3;
                        }
                        3 if route.restore(&client) == 1 => {
                            assert!(!receiver.held.get());
                            assert_eq!(receiver.releases.get(), 1);
                            batch.returning = 0;
                            batch.owned = 2;
                            route.accept(&batch, &client).unwrap();
                            assert_eq!(route.restore(&client), 0);
                            step = 4;
                        }
                        4 if route.ready() == 2 && !receiver.held.get() => {
                            route.accept(&batch, &client).unwrap();
                        }
                        4 if receiver.held.get() => {
                            control.advance_generation().unwrap();
                            step = 5;
                        }
                        6 if route.ready() == 3 => {
                            // The observed image expires at the first send
                            // eligibility check, before reserving a frame.
                            route.accept(&batch, &client).unwrap();
                            route
                                .receiver
                                .flush(
                                    &mut route.input,
                                    &mut client,
                                    || Some(Instant::now()),
                                    || true,
                                )
                                .await
                                .unwrap();
                            assert_eq!(route.ready(), 0);
                            assert_eq!(route.receiver.written, 2);
                            assert_eq!(route.restore(&client), 0);
                            batch.owned = 4;
                            route.accept(&batch, &client).unwrap();
                        }
                        6 if route.ready() == 4 && !receiver.held.get() => {
                            route.accept(&batch, &client).unwrap();
                        }
                        6 if receiver.held.get() => {
                            send_finish.take().unwrap().send(terminal).unwrap();
                            step = 7;
                        }
                        _ => {}
                    },
                }
                route
                    .receiver
                    .flush(
                        &mut route.input,
                        &mut client,
                        || Some(Instant::now() + Duration::from_millis(250)),
                        || true,
                    )
                    .await
                    .unwrap();
                if step == 3 {
                    assert_eq!(route.restore(&client), 0, "local write is not a host ACK");
                }
                sleep(Duration::from_millis(4)).await;
            }
            assert_eq!(driver.report().acquired, 4);
            assert_eq!(driver.report().written, 3);
            client.shutdown().await.unwrap();
        };
        let mut sink = &receiver;
        let (host, ()) = timeout(Duration::from_secs(6), async {
            tokio::join!(
                host.run_interactive(async { finished.await.ok() }, || {}, &mut sink),
                scenario
            )
        })
        .await
        .unwrap();
        host.unwrap();
        lab.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn viewer_turns_require_matching_receiver_release_before_return() {
        let lab = InputLab::new().unwrap();
        let (host, client) = lab.pair().await.unwrap();
        let control = host.control();
        let other_lab = InputLab::new().unwrap();
        let (other_host, other_client) = other_lab.pair().await.unwrap();
        let (input, driver) = interaction(client).unwrap();
        let mut desktop = LogicalDesktop::default();
        let receiver = desktop.observer();
        let mut route = Routing::new(input, receiver);
        let mut batch = Batch {
            owned: 1,
            returning: 0,
            waiting: 0,
            count: 0,
            has_prior: 1,
            restore_attempted: 0,
            restore_requested: 0,
            resumed: 0,
            key_window_losses: 0,
            pause_cut: 0,
            events: [Edge::default(); 64],
        };
        let mut step = 0;
        let viewer = driver.run_viewer(|client| {
            assert!(route.input.belongs_to(client));
            let state = route.receiver.snapshot();
            match step {
                0 => {
                    route.accept(&batch, client).unwrap();
                    assert_eq!(route.ready(), 0);
                    step = 1;
                }
                1 if route.ready() == 1 => {
                    batch.count = 4;
                    batch.events[0] = Edge {
                        kind: 4,
                        scalar: 'é' as u32,
                        ..Edge::default()
                    };
                    batch.events[1] = Edge {
                        kind: 9,
                        dx: -120,
                        dy: 5,
                        x: 42,
                        y: 32,
                        ..Edge::default()
                    };
                    batch.events[2] = Edge {
                        kind: 7,
                        x: 9,
                        y: 4,
                        ..Edge::default()
                    };
                    batch.events[3] = Edge {
                        kind: 1,
                        code: 0x38,
                        modifiers: 1,
                        ..Edge::default()
                    };
                    route.accept(&batch, client).unwrap();
                    step = 2;
                }
                2 if state.held_count() == 2 => {
                    assert_eq!(state.last_button_position, Some((9, 4)));
                    assert_eq!(state.wheel, (-120, 5));
                    assert_eq!(state.text_scalars, 1);
                    batch.count = 0;
                    batch.owned = 0;
                    batch.returning = 1;
                    route.accept(&batch, client).unwrap();
                    assert_eq!(route.ready(), 0);
                    assert_eq!(route.restore(client), 0);
                    step = 3;
                }
                3 if route.restore(client) == 1 => {
                    assert_eq!(state.held_count(), 0);
                    assert_eq!(state.cleanup_releases, 2);
                    assert_eq!(
                        route.restore(&other_client),
                        0,
                        "same numeric lease, different admission"
                    );
                    control.advance_generation().unwrap();
                    step = 6;
                }
                6 if client.info().generation == 2 => {
                    assert_eq!(route.restore(client), 0);
                    assert_eq!(route.input.ordered_release(), None);
                    batch.returning = 0;
                    batch.owned = 2;
                    route.accept(&batch, client).unwrap();
                    assert_eq!(route.restore(client), 0);
                    step = 4;
                }
                4 if route.ready() == 2 => {
                    batch.owned = 0;
                    route.accept(&batch, client).unwrap();
                    step = 5;
                }
                5 if state.last_release == Some((client.info(), 2)) => {
                    assert_eq!(route.restore(client), 0);
                    return false;
                }
                _ => (),
            }
            true
        });
        let (host, result) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(host.run_logical(&mut desktop, pending(), || true), viewer)
        })
        .await
        .unwrap();
        result.unwrap();
        host.unwrap();
        assert_eq!(step, 5);
        assert_eq!(route.handoff.entries, 2);
        assert_eq!(route.handoff.with_prior, 2);
        assert_eq!(route.handoff.exits, 1);
        other_client.shutdown().await.unwrap();
        drop(other_host);
        other_lab.shutdown().await.unwrap();
        lab.shutdown().await.unwrap();
    }
}
