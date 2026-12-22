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

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Continue {
    Tracking,
    Drop,
    Cancel,
}

pub(super) fn continuation(
    live: bool,
    conflicting: bool,
    held: bool,
    same_copy_target: bool,
) -> Continue {
    if !live || conflicting {
        Continue::Cancel
    } else if held {
        Continue::Tracking
    } else if same_copy_target {
        Continue::Drop
    } else {
        Continue::Cancel
    }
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
    use Continue::*;
    assert_eq!(continuation(true, false, true, true), Tracking);
    assert_eq!(continuation(true, false, false, true), Drop);
    assert_eq!(continuation(true, false, false, false), Cancel);
    assert_eq!(continuation(false, false, false, true), Cancel);
    assert_eq!(continuation(true, true, false, true), Cancel);
}
