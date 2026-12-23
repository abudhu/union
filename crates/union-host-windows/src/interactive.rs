//! Synchronous insertion and cleanup for the opted-in control session only.
//! The ledger tracks accepted INPUT records, not delivery to an application.
#![cfg(any(test, all(windows, target_arch = "aarch64")))]

use union_core::{
    geometry::{NormalizedPointer, PixelBounds, normalize_host_pointer},
    lease::{HeldInput, Key, MouseButton},
    session::InputEvent,
};
use union_host_windows::{
    consent::Input,
    elevated::{Action, WHEEL, supported},
};

#[cfg(all(windows, target_arch = "aarch64"))]
mod native;
#[cfg(all(windows, target_arch = "aarch64"))]
pub(crate) use native::{Desktop, ordinary_process};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layout {
    monitor: PixelBounds,
    desktop: PixelBounds,
}

impl Layout {
    fn point(self, x: i32, y: i32) -> Option<NormalizedPointer> {
        normalize_host_pointer(
            self.monitor,
            self.desktop,
            (
                self.monitor.left.checked_add(x)?,
                self.monitor.top.checked_add(y)?,
            ),
        )
    }
}

// Compare on the existing eligibility tick, not inline with SendInput:
// Windows can consume the newly inserted record asynchronously. Only a
// short-lived latest target, never a history or an input delivery permit.
#[derive(Default)]
struct ReturnProbe {
    epoch: u64,
    target: Option<(NormalizedPointer, tokio::time::Instant)>,
    consecutive_misses: u8,
    effects: crate::report::ReturnEffects,
}

impl ReturnProbe {
    fn begin(&mut self, epoch: u64) {
        if self.epoch != epoch {
            *self = Self {
                epoch,
                ..Self::default()
            };
        }
    }

    fn release(&mut self) {
        self.target = None;
        self.consecutive_misses = 0;
    }

    fn unconfirmed(&self) -> bool {
        self.consecutive_misses >= 3
    }

    fn inserted(&mut self, record: Record) {
        if self.epoch & 1 != 0 {
            return;
        }
        match record {
            Record::Move(point) => {
                self.effects.moves += 1;
                self.target = Some((point, tokio::time::Instant::now()));
            }
            Record::Physical {
                input: HeldInput::Button(_),
                down: true,
                ..
            } => self.effects.button_downs += 1,
            Record::Physical {
                input: HeldInput::Key(_),
                down: true,
                ..
            }
            | Record::Unicode { down: true, .. } => self.effects.keyboard_downs += 1,
            _ => (),
        }
    }

    fn sample(
        &mut self,
        bounds: PixelBounds,
        now: tokio::time::Instant,
        position: impl FnOnce() -> Option<(i32, i32)>,
    ) {
        let Some((point, sent)) = self.target else {
            return;
        };
        let age = now.duration_since(sent);
        if age < std::time::Duration::from_millis(16) {
            return;
        }
        self.target = None;
        if age >= std::time::Duration::from_micros(union_core::video::FRAME_AGE_LIMIT_US) {
            return;
        }
        let Some((x, y)) = position() else {
            self.effects.cursor_unavailable += 1;
            return;
        };
        // The virtual-desktop bin model can differ from Windows rounding.
        let near = |actual: i32, normalized: u16, low: i32, high: i32| {
            let offset = i64::from(normalized) * (i64::from(high) - i64::from(low)) / 65536;
            (i64::from(actual) - i64::from(low) - offset).abs() <= 2
        };
        if near(x, point.x, bounds.left, bounds.right)
            && near(y, point.y, bounds.top, bounds.bottom)
        {
            self.effects.cursor_near += 1;
            self.consecutive_misses = 0;
        } else {
            self.effects.cursor_elsewhere += 1;
            self.consecutive_misses = self.consecutive_misses.saturating_add(1);
        }
    }
}

fn modifier(input: HeldInput) -> bool {
    matches!(
        input,
        HeldInput::Key(Key {
            scan: 0x1d | 0x2a | 0x36 | 0x38,
            ..
        })
    )
}

fn control(input: HeldInput) -> bool {
    matches!(input, HeldInput::Key(Key { scan: 0x1d, .. }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Record {
    /// A request to the shell, not an INPUT record. It owes no release.
    Start,
    Move(NormalizedPointer),
    Wheel {
        at: NormalizedPointer,
        horizontal: bool,
        delta: i16,
    },
    Physical {
        input: HeldInput,
        down: bool,
        repeat: bool,
        at: Option<NormalizedPointer>,
    },
    Unicode {
        unit: u16,
        down: bool,
    },
}

impl Record {
    /// The INPUT record to insert, unless it is a request to the shell.
    fn action(self) -> Option<Action> {
        Some(match self {
            Self::Start => return None,
            Self::Move(at) => Action::Move(at),
            Self::Wheel {
                at,
                horizontal,
                delta,
            } => Action::Wheel {
                at,
                horizontal,
                delta,
            },
            Self::Physical {
                input: HeldInput::Key(key),
                down,
                ..
            } => Action::Key { key, down },
            Self::Physical {
                input: HeldInput::Button(button),
                down,
                at,
                ..
            } => Action::Button { button, down, at },
            Self::Unicode { unit, down } => Action::Unicode { unit, down },
        })
    }
}

/// Everything else is dropped before the ledger sees it.
fn answers_prompt(event: InputEvent) -> bool {
    match event {
        InputEvent::Pointer { .. }
        | InputEvent::Down(HeldInput::Button(MouseButton::Left))
        | InputEvent::Up(HeldInput::Button(MouseButton::Left)) => true,
        InputEvent::Down(HeldInput::Key(key)) | InputEvent::Up(HeldInput::Key(key)) => {
            Input::key(key, true).is_some()
        }
        _ => false,
    }
}

/// Cleanup has no position of its own. Let go in the corner: a lease that
/// ends mid-press must not complete a click on whatever is under the pointer.
fn prompt_input(record: Record, layout: Layout) -> Option<Input> {
    match record {
        Record::Move(at) => Some(Input::Move(at)),
        Record::Physical {
            input: HeldInput::Button(MouseButton::Left),
            down,
            at,
            ..
        } => Some(Input::Left {
            at: at.or_else(|| layout.point(0, 0))?,
            down,
        }),
        Record::Physical {
            input: HeldInput::Key(key),
            down,
            ..
        } => Input::key(key, down),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Delivery {
    Accepted,
    Suspended,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    Ready,
    Paused,
    // A layout or insertion failure permits only coordinate-free cleanup
    // on the same, still-interactive desktop. Lost forbids even that.
    Stopped,
    Lost,
}

impl Access {
    fn terminal(self) -> bool {
        matches!(self, Self::Stopped | Self::Lost)
    }

    fn check(
        &mut self,
        input: Option<bool>,
        cleanup: bool,
        layout_matches: impl FnOnce() -> bool,
    ) -> Delivery {
        if *self == Self::Lost || (!cleanup && self.terminal()) {
            return Delivery::Failed;
        }
        if cleanup && *self == Self::Paused {
            return Delivery::Suspended;
        }
        match input {
            // A switch during cleanup vetoes every remaining up, even after
            // a quick return. `settle` then defers that debt.
            Some(true) if cleanup => return Delivery::Accepted,
            Some(false) if cleanup && *self == Self::Ready => {
                *self = Self::Paused;
                return Delivery::Suspended;
            }
            Some(active) if !cleanup && layout_matches() => {
                if active {
                    *self = Self::Ready;
                    return Delivery::Accepted;
                }
                *self = Self::Paused;
                return Delivery::Suspended;
            }
            Some(true) => *self = Self::Stopped,
            Some(false) | None => *self = Self::Lost,
        }
        Delivery::Failed
    }

    // Sample at the last possible point for *each* cleanup record, even on
    // the cancellation/drop path. Default can be interactive again by now.
    fn cleanup_current(&mut self, switched: bool) -> bool {
        if switched {
            *self = if self.terminal() {
                Self::Lost
            } else {
                Self::Paused
            };
        }
        !matches!(self, Self::Paused | Self::Lost)
    }

    // A refused edge may follow an accepted prefix of a compound event.
    // Decide against the ledger *after* that prefix, never before it.
    fn settle(&mut self, outcome: Delivery, ledger: &mut Ledger) -> bool {
        if outcome == Delivery::Failed && *self != Self::Lost {
            *self = Self::Stopped;
        }
        if *self == Self::Paused && !ledger.defer() {
            *self = Self::Lost;
        }
        !self.terminal()
    }
}

const V: HeldInput = HeldInput::Key(Key {
    scan: 0x2f,
    extended: false,
});
const ESCAPE: HeldInput = HeldInput::Key(Key {
    scan: 0x01,
    extended: false,
});

/// Repeats share a physical press. In particular, a refused V down must
/// never become an ordinary V when Control is released or a copy arrives.
#[derive(Default)]
pub(crate) enum PastePress {
    #[default]
    Idle,
    Stamped(union_core::wire::PasteStamp),
    Blocked,
}

impl PastePress {
    pub(crate) fn admit(&mut self, event: InputEvent, current: impl FnOnce() -> bool) -> bool {
        match event {
            InputEvent::Up(V) => {
                // Always let the native ledger settle an earlier accepted down.
                *self = Self::Idle;
                true
            }
            InputEvent::Paste(stamp) => {
                if (matches!(self, Self::Idle)
                    || matches!(self, Self::Stamped(first) if *first == stamp))
                    && current()
                {
                    *self = Self::Stamped(stamp);
                    true
                } else {
                    *self = Self::Blocked;
                    false
                }
            }
            InputEvent::Down(V) => matches!(self, Self::Idle),
            _ => true,
        }
    }
}

#[derive(Default)]
struct Ledger {
    // Unique, in press order, bounded by the allowed scans and five buttons.
    held: Vec<HeldInput>,
    // Released, but Windows may have dropped the up. Unique, same bound.
    released: Vec<HeldInput>,
    repeated: u64,
    packet: Option<u16>,
    pointer: Option<NormalizedPointer>,
    // The physical Escape that requested Start has not come up yet.
    starting: bool,
    starts: u64,
    inserted: u64,
    cleaned: u64,
}

impl Ledger {
    fn counts(&self) -> (u64, u64, usize) {
        (
            self.inserted,
            self.cleaned,
            self.held.len() + usize::from(self.packet.is_some()),
        )
    }

    /// Releases repeated, and those Windows has not been seen to apply.
    fn releases(&self) -> (u64, usize) {
        (self.repeated, self.released.len())
    }

    /// The keys that open or answer a prompt can still be down when Windows
    /// switches desktops. Their ups cannot follow. Leave them to `confirm`,
    /// which acts only on the ordinary desktop and only if they read as down.
    /// Half a Unicode unit has no key state to read, so it stays a failure.
    fn defer(&mut self) -> bool {
        self.pointer = None;
        for input in std::mem::take(&mut self.held) {
            self.note_release(input);
        }
        self.packet.is_none()
    }

    fn note_release(&mut self, input: HeldInput) {
        if !self.released.contains(&input) {
            self.released.push(input);
        }
    }

    /// Settle releases once input and key state are both usable. Never
    /// repeats a press, and touches only inputs this session released.
    fn confirm(
        &mut self,
        reachable: impl Fn() -> bool,
        down: impl Fn(HeldInput) -> bool,
        mut insert: impl FnMut(Record) -> bool,
    ) {
        if self.released.is_empty() || !reachable() {
            return;
        }
        for &input in &self.released {
            if down(input) {
                if !insert(Record::Physical {
                    input,
                    down: false,
                    repeat: false,
                    at: None,
                }) {
                    return;
                }
                self.repeated += 1;
            }
        }
        // Focus can move during the pass, so both samples must agree.
        if reachable() {
            self.released.clear();
        }
    }

    fn apply_guarded(
        &mut self,
        event: InputEvent,
        layout: Layout,
        mut insert: impl FnMut(Record) -> Delivery,
    ) -> Delivery {
        // Preserve the precise cause at the refused edge. Sampling the
        // media fence after a native failure could hide a real failure.
        let mut suspended = false;
        if self.apply(event, layout, |record| {
            let outcome = insert(record);
            suspended = outcome == Delivery::Suspended;
            outcome == Delivery::Accepted
        }) {
            Delivery::Accepted
        } else if suspended {
            Delivery::Suspended
        } else {
            Delivery::Failed
        }
    }

    // Submit one record at a time. A short multi-record SendInput result
    // wouldn't identify the exact UTF-16 unit or wheel axis that succeeded.
    fn apply(
        &mut self,
        event: InputEvent,
        layout: Layout,
        mut insert: impl FnMut(Record) -> bool,
    ) -> bool {
        // The viewer precedes every button/wheel event with its own point.
        // Anchor the action in the same native record, never at an arbitrary
        // current cursor position, and never reuse a previous action's point.
        let pointer = self.pointer.take();
        // Windows' own Start shortcut. Injected, it never reaches the shell
        // while an elevated window has focus. Request Start once instead;
        // the rest of that press must not arrive as an Escape and close it.
        if self.starting && matches!(event, InputEvent::Down(ESCAPE) | InputEvent::Up(ESCAPE)) {
            self.starting = event == InputEvent::Down(ESCAPE);
            return true;
        }
        if event == InputEvent::Down(ESCAPE)
            && !self.held.is_empty()
            && self.held.iter().copied().all(control)
        {
            self.starting = insert(Record::Start);
            self.starts += u64::from(self.starting);
            return self.starting;
        }
        let mut send = |record| {
            let accepted = insert(record);
            self.inserted += u64::from(accepted);
            accepted
        };
        let event = match event {
            InputEvent::Paste(_) => {
                if !self.held.iter().copied().any(control) {
                    return true;
                }
                InputEvent::Down(V)
            }
            other => other,
        };
        match event {
            InputEvent::Paste(_) => unreachable!("physical paste normalized above"),
            InputEvent::Pointer { x, y } => {
                let Some(at) = layout.point(x, y) else {
                    return false;
                };
                if !send(Record::Move(at)) {
                    return false;
                }
                self.pointer = Some(at);
            }
            InputEvent::Down(input) | InputEvent::Up(input) => {
                let down = matches!(event, InputEvent::Down(_));
                let held = self.held.iter().position(|&key| key == input);
                let repeat = down && held.is_some();
                if (!down && held.is_none())
                    || (repeat && (modifier(input) || matches!(input, HeldInput::Button(_))))
                {
                    return true;
                }
                let at = match input {
                    HeldInput::Key(key) if supported(key) => None,
                    HeldInput::Button(_) if pointer.is_some() => pointer,
                    _ => return false,
                };
                if held.is_none() {
                    // Do not allocate between an accepted down and recording it.
                    self.held.reserve(1);
                } else if !down {
                    self.released.reserve(1);
                }
                // A key still down only because its up was lost is ours, not
                // a local hold that must refuse this press.
                let ours = repeat || self.released.contains(&input);
                if !send(Record::Physical {
                    input,
                    down,
                    repeat: ours,
                    at,
                }) {
                    return false;
                }
                if let Some(index) = held {
                    if !down {
                        self.held.remove(index);
                        self.note_release(input);
                    }
                } else {
                    self.held.push(input);
                    self.released.retain(|&released| released != input);
                }
            }
            InputEvent::Text(ch) => {
                if ch.is_control() {
                    return false;
                }
                for &unit in ch.encode_utf16(&mut [0; 2]).iter() {
                    if !send(Record::Unicode { unit, down: true }) {
                        return false;
                    }
                    self.packet = Some(unit);
                    if !send(Record::Unicode { unit, down: false }) {
                        return false;
                    }
                    self.packet = None;
                }
            }
            InputEvent::Wheel { dx, dy } => {
                let Some(at) = pointer else {
                    return false;
                };
                let step = |delta| {
                    i16::try_from(delta)
                        .ok()
                        .filter(|step| step.unsigned_abs() <= WHEEL.unsigned_abs())
                };
                let (Some(dx), Some(dy)) = (step(dx), step(dy)) else {
                    return false;
                };
                if (dx, dy) == (0, 0) {
                    return false;
                }
                for (horizontal, delta) in [(false, dy), (true, dx)] {
                    if delta != 0
                        && !send(Record::Wheel {
                            at,
                            horizontal,
                            delta,
                        })
                    {
                        return false;
                    }
                }
            }
        }
        true
    }

    fn release(&mut self, mut insert: impl FnMut(Record) -> bool) -> bool {
        self.pointer = None;
        self.starting = false;
        self.released.reserve(self.held.len());
        if let Some(unit) = self.packet
            && insert(Record::Unicode { unit, down: false })
        {
            self.packet = None;
            self.cleaned += 1;
        }
        // Reverse press order within each group, with modifiers last even if
        // pressed mid-drag. Keep failed obligations; try every other safe up.
        for modifiers in [false, true] {
            for index in (0..self.held.len()).rev() {
                let input = self.held[index];
                if modifier(input) == modifiers
                    && insert(Record::Physical {
                        input,
                        down: false,
                        repeat: false,
                        at: None,
                    })
                {
                    self.held.remove(index);
                    self.note_release(input);
                    self.cleaned += 1;
                }
            }
        }
        self.packet.is_none() && self.held.is_empty()
    }
}

#[cfg(test)]
mod tests;
