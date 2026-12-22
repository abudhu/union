//! The paired window is the only pasteboard driver. No timer, task or callback
//! retains the control client, window, input lease or a previous text sample.
use crate::{clipboard::Pasteboard, image_pasteboard::ImagePasteboard};
use std::time::Duration;
use tokio::time::Instant;
use union_core::{
    clipboard::Directions,
    clipboard_image::Pixels,
    wire::{MAX_CLIPBOARD_TEXT_BYTES, PasteStamp},
};
use union_net::{
    ClipboardLink,
    image::{ImageLink, ImageSync, NativeImage},
    text::{NativeText, TextStats, TextSync},
};

// The launcher or presentation owner can retire during a synchronous call,
// including while another app materializes promised data. Borrow the guard
// for this turn only; loss of the image pauses sharing until a fresh baseline.
struct Board<'a> {
    owner: &'a mut Option<Pasteboard>,
    connected: &'a dyn Fn() -> bool,
}

impl NativeText for Board<'_> {
    fn active(&self) -> bool {
        (self.connected)()
    }

    fn begin(&mut self, directions: Directions) -> Option<u64> {
        let (board, baseline) = Pasteboard::connect(
            (self.connected)(),
            directions.send,
            directions.receive,
            MAX_CLIPBOARD_TEXT_BYTES as usize,
        )?;
        *self.owner = Some(board);
        (self.connected)().then_some(baseline)
    }

    fn stop(&mut self) {
        *self.owner = None;
    }

    fn counter(&self) -> Option<u64> {
        let count = self.owner.as_ref()?.counter()?;
        (self.connected)().then_some(count)
    }

    fn snapshot(&mut self) -> Option<(u64, Option<String>)> {
        if !(self.connected)() {
            return None;
        }
        let sample = self.owner.as_mut()?.snapshot()?;
        (self.connected)().then_some(sample)
    }

    fn write(&mut self, expected: u64, text: &str, allowed: &dyn Fn() -> bool) -> Option<u64> {
        let connected = self.connected;
        let permitted = || allowed() && connected();
        self.owner.as_mut()?.write(expected, text, &permitted)
    }
}

struct ImageBoard<'a> {
    owner: &'a mut Option<ImagePasteboard>,
    connected: &'a dyn Fn() -> bool,
}

impl NativeImage for ImageBoard<'_> {
    fn active(&self) -> bool {
        (self.connected)()
    }

    fn begin(&mut self, _directions: Directions) -> Option<u64> {
        if !self.active() {
            return None;
        }
        let (board, baseline) = ImagePasteboard::connect()?;
        *self.owner = Some(board);
        self.active().then_some(baseline)
    }

    fn stop(&mut self) {
        *self.owner = None;
    }

    fn counter(&self) -> Option<u64> {
        self.active()
            .then(|| self.owner.as_ref()?.counter())
            .flatten()
    }

    fn snapshot(&mut self) -> Option<(u64, Option<Vec<u8>>)> {
        if !self.active() {
            return None;
        }
        let sample = self.owner.as_mut()?.snapshot()?;
        self.active().then_some(sample)
    }

    fn write(
        &mut self,
        expected: u64,
        png: &[u8],
        _pixels: Pixels,
        allowed: &dyn Fn() -> bool,
    ) -> Option<u64> {
        let connected = self.connected;
        self.owner
            .as_mut()?
            .write(expected, png, &|| connected() && allowed() && connected())
    }
}

// Video can pump at 1 ms intervals. Poll the independent text lane at most once
// per 16 ms, except authority transitions, focus edges and a physical paste.
const PERIOD: Duration = Duration::from_millis(16);

#[derive(Default)]
struct Turns {
    next: Option<Instant>,
    active: Option<u64>,
    focus: Option<u64>,
    paused: bool,
}

impl Turns {
    fn due(
        &mut self,
        now: Instant,
        active: Option<u64>,
        focus: Option<u64>,
        pause: bool,
        paste: bool,
    ) -> bool {
        // A clean exit merely rearms AppKit. After Escape only a new grant
        // can resume sharing, not a menu, cursor motion or desktop reveal.
        if pause {
            self.paused = true;
        } else if active.is_some() && focus.is_some() {
            self.paused = false;
        }
        let active = active.filter(|_| !self.paused);
        let focus = active.and(focus);
        if self.active == active
            && self.focus == focus
            && !paste
            && self.next.is_some_and(|at| now < at)
        {
            return false;
        }
        self.active = active;
        self.focus = focus;
        self.next = Some(now + PERIOD);
        true
    }
}

pub(super) struct Sharing {
    sync: Option<TextSync>,
    board: Option<Pasteboard>,
    images: Option<ImageSync>,
    image_board: Option<ImagePasteboard>,
    report_text: bool,
    turns: Turns,
    send: bool,
    final_stats: TextStats,
}

impl Sharing {
    pub(super) fn new(link: Option<ClipboardLink>, send: bool) -> Self {
        Self {
            final_stats: TextStats {
                failed: link.is_none(),
                ..TextStats::default()
            },
            sync: link.map(TextSync::new),
            board: None,
            images: None,
            image_board: None,
            report_text: true,
            turns: Turns::default(),
            send,
        }
    }

    pub(super) fn without_text() -> Self {
        Self {
            report_text: false,
            ..Self::new(None, false)
        }
    }

    pub(super) fn enable_images(&mut self, link: ImageLink) {
        self.images = Some(ImageSync::new(link));
    }

    pub(super) fn stats(&self) -> Option<TextStats> {
        self.report_text
            .then(|| self.sync.as_ref().map_or(self.final_stats, TextSync::stats))
    }

    // Decide once for this edge. Loss of a shared revision must never turn
    // a blocked paste into an ordinary Windows key press.
    pub(super) fn paste(&self) -> Option<Option<PasteStamp>> {
        if !self.send {
            return Some(None);
        }
        self.sync.as_ref()?.paste()
    }

    pub(super) fn finish(&mut self) {
        self.images = None;
        self.image_board = None;
        self.finish_text();
    }

    fn finish_text(&mut self) {
        // The terminal control update retires the link. Don't turn a normal
        // video drain into a failed text report by polling a closed stream.
        if let Some(sync) = self.sync.take() {
            self.final_stats = sync.stats();
        }
        self.board = None;
    }

    pub(super) fn suspend(&mut self) {
        if self.turns.active.is_some() {
            self.tick(None, None, false, false, &|| false);
        }
    }

    pub(super) fn tick(
        &mut self,
        active: Option<u64>,
        focus: Option<u64>,
        pause: bool,
        paste: bool,
        connected: &dyn Fn() -> bool,
    ) -> bool {
        if self.sync.is_none() && self.images.is_none() {
            return false;
        }
        if !self.turns.due(Instant::now(), active, focus, pause, paste) {
            return false;
        }
        let had_owner = self.board.is_some() || self.image_board.is_some();
        // Pause cancels a promised read without waiting for the provider.
        // Don't rebaseline or touch the board again until it has returned.
        if let Some(sync) = &mut self.sync {
            let active = self
                .turns
                .active
                .filter(|_| self.board.is_some() || Pasteboard::idle());
            sync.tick(
                active,
                self.turns.focus,
                &mut Board {
                    owner: &mut self.board,
                    connected,
                },
            );
            if sync.stats().failed {
                self.finish_text();
            }
        }
        if let Some(sync) = &mut self.images {
            let active = self
                .turns
                .active
                .filter(|_| self.image_board.is_some() || ImagePasteboard::idle());
            sync.tick(
                active,
                &mut ImageBoard {
                    owner: &mut self.image_board,
                    connected,
                },
            );
            if sync.failed() {
                self.images = None;
            }
        }
        had_owner || self.board.is_some() || self.image_board.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_turns_bound_idle_work_but_not_paste_focus_or_desktop_cuts() {
        let mut turns = Turns::default();
        let now = Instant::now();
        let lane = Some(1);
        assert!(turns.due(now, lane, None, false, false));
        assert_eq!(turns.active, lane);
        assert!(!turns.due(now, lane, None, false, false));
        assert!(turns.due(now + PERIOD, lane, None, false, false));
        let now = now + PERIOD;
        assert!(turns.due(now, lane, Some(8), false, false));
        assert!(!turns.due(now, lane, Some(8), false, false));
        assert!(turns.due(now, lane, Some(8), false, true));
        assert!(turns.due(now, lane, None, false, false));
        assert_eq!(turns.active, lane, "copy in another Mac app stays live");
        assert!(turns.due(now, None, None, false, false));
        assert_eq!(turns.active, None);
        assert!(turns.due(now, lane, None, false, false));
        assert!(turns.due(now, Some(2), None, false, false));
        assert_eq!(turns.active, Some(2));
    }

    #[test]
    fn clipboard_escape_survives_clean_exit_desktop_reveal_and_generation_change() {
        let mut turns = Turns::default();
        let now = Instant::now();
        assert!(turns.due(now, Some(1), Some(4), false, false));
        assert!(turns.due(now, Some(1), None, true, false));
        assert_eq!((turns.active, turns.focus), (None, None));
        for lane in [Some(1), None, Some(2)] {
            assert!(turns.due(turns.next.unwrap(), lane, None, false, false));
            assert_eq!(turns.active, None);
        }
        assert!(turns.due(turns.next.unwrap(), Some(2), Some(5), false, false));
        assert_eq!((turns.active, turns.focus), (Some(2), Some(5)));
    }
}
