//! Portable decisions used by the isolated Windows native probe.
#[derive(Clone, Copy)]
pub(super) enum Edge {
    Press,
    Motion,
    Lost,
}

/// The native caller supplies only events from the test window's live queue.
#[derive(Default)]
pub(super) struct Press(Option<(i32, i32)>);
impl Press {
    pub(super) fn observe(&mut self, edge: Edge, xy: (i32, i32), left_only: bool) -> bool {
        match (edge, left_only, self.0) {
            (Edge::Press, true, _) => self.0 = Some(xy),
            (Edge::Motion, true, Some(start))
                if xy.0.abs_diff(start.0) >= 4 || xy.1.abs_diff(start.1) >= 4 =>
            {
                self.0 = None;
                return true;
            }
            (Edge::Motion, true, _) => (),
            _ => self.0 = None,
        }
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CancelReason {
    Escape,
    SourceClosed,
    Deadline,
    ConflictingInput,
    NoCopyFeedback,
    CopyFeedbackLost,
    TargetUnavailable,
    TargetChanged,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Continue {
    Tracking,
    Drop,
    Cancel(CancelReason),
}

pub(super) fn continuation(
    interruption: Option<CancelReason>,
    held: bool,
    same_copy_target: Result<(), CancelReason>,
) -> Continue {
    if let Some(reason) = interruption {
        Continue::Cancel(reason)
    } else if held {
        Continue::Tracking
    } else {
        match same_copy_target {
            Ok(()) => Continue::Drop,
            Err(reason) => Continue::Cancel(reason),
        }
    }
}

/// SCROLL is an orthogonal OLE hint. Never treat MOVE, LINK or unknown bits
/// as COPY even if COPY is also present in the feedback.
pub(super) fn copy_feedback(effect: u32, copy: u32, scroll: u32) -> bool {
    effect & !scroll == copy
}

#[test]
fn requires_a_fresh_owned_press_after_lost_gesture() {
    use Edge::*;
    let mut press = self::Press::default();
    assert!(!press.observe(Motion, (200, 200), true));
    assert!(!press.observe(Press, (10, 10), true));
    assert!(!press.observe(Motion, (13, 13), true));
    assert!(!press.observe(Lost, (13, 13), true));
    assert!(!press.observe(Motion, (20, 20), true));
    assert!(!press.observe(Press, (10, 10), false));
    assert!(!press.observe(Motion, (20, 20), true));
    assert!(!press.observe(Press, (10, 10), true));
    assert!(press.observe(Motion, (20, 20), true));
    assert!(!press.observe(Motion, (30, 30), true));
}

#[test]
fn release_never_drops_after_cancellation_or_change_of_copy_target() {
    use CancelReason::*;
    use Continue::*;
    assert_eq!(continuation(None, true, Err(NoCopyFeedback)), Tracking);
    assert_eq!(continuation(None, false, Ok(())), Drop);
    for reason in [
        NoCopyFeedback,
        CopyFeedbackLost,
        TargetUnavailable,
        TargetChanged,
    ] {
        assert_eq!(continuation(None, false, Err(reason)), Cancel(reason));
    }
    for reason in [Escape, SourceClosed, Deadline, ConflictingInput] {
        assert_eq!(continuation(Some(reason), false, Ok(())), Cancel(reason));
    }
}

#[test]
fn scroll_feedback_preserves_only_an_unambiguous_copy() {
    const COPY: u32 = 1;
    const MOVE: u32 = 2;
    const LINK: u32 = 4;
    const SCROLL: u32 = 0x8000_0000;
    for effect in [COPY, COPY | SCROLL] {
        assert!(copy_feedback(effect, COPY, SCROLL));
    }
    for effect in [
        0,
        SCROLL,
        MOVE,
        LINK,
        COPY | MOVE | SCROLL,
        COPY | LINK,
        COPY | 8,
    ] {
        assert!(!copy_feedback(effect, COPY, SCROLL));
    }
}
