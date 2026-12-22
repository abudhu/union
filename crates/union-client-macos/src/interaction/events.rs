use super::*;
use crate::physical_key::translate_ansi_key_code;
use std::collections::{BTreeSet, VecDeque};
use union_core::lease::{HeldInput, MouseButton};

/// Exact sided physical modifier state *after* this local event. Use `|` to
/// combine flags. Unknown or unsupported flags must not be stripped.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Modifiers(u8);

impl Modifiers {
    pub const NONE: Self = Self(0);
    pub const LEFT_SHIFT: Self = Self(1);
    pub const RIGHT_SHIFT: Self = Self(2);
    pub const LEFT_CONTROL: Self = Self(4);
    pub const RIGHT_CONTROL: Self = Self(8);
    pub const LEFT_OPTION: Self = Self(16);
    pub const RIGHT_OPTION: Self = Self(32);
    pub const UNSUPPORTED: Self = Self(64);

    pub(crate) fn from_native(bits: u8) -> Self {
        Self(bits)
    }

    fn for_code(code: u16) -> Self {
        match code {
            0x38 => Self::LEFT_SHIFT,
            0x3c => Self::RIGHT_SHIFT,
            0x3b => Self::LEFT_CONTROL,
            0x3e => Self::RIGHT_CONTROL,
            0x3a => Self::LEFT_OPTION,
            0x3d => Self::RIGHT_OPTION,
            _ => Self::default(),
        }
    }

    fn control(self) -> bool {
        self.0 & (Self::LEFT_CONTROL | Self::RIGHT_CONTROL).0 != 0
    }

    fn pause(self) -> bool {
        self.control() && self.0 & (Self::LEFT_OPTION | Self::RIGHT_OPTION).0 != 0
    }
}

impl std::ops::BitOr for Modifiers {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// Mapped pixels, physical shortcuts and committed text are distinct events.
/// Never present a repeat as a fresh down, including across an ownership cut.
#[derive(Clone, Copy)]
pub enum Event {
    Text(char),
    Wheel {
        x: i32,
        y: i32,
        dx: i32,
        dy: i32,
    },
    Pointer {
        x: i32,
        y: i32,
    },
    Drag {
        button: MouseButton,
        x: i32,
        y: i32,
    },
    Button {
        button: MouseButton,
        pressed: bool,
        x: i32,
        y: i32,
    },
    Key {
        code: u16,
        pressed: bool,
    },
    Repeat {
        code: u16,
    },
}

impl Event {
    pub(crate) fn paste(self, modifiers: Modifiers) -> bool {
        // Physical ANSI V only. AppKit never translates Command into Control.
        matches!(
            self,
            Self::Key {
                code: 0x09,
                pressed: true,
            } | Self::Repeat { code: 0x09 }
        ) && modifiers.control()
    }

    pub(super) fn pause(self, modifiers: Modifiers) -> bool {
        matches!(
            self,
            Self::Key { code: 0x35, .. } | Self::Repeat { code: 0x35 }
        ) && modifiers.pause()
    }
}

pub(super) const CAPACITY: usize = 64;

/// Includes queued transitions, so a fast pair is legal even while a write
/// is suspended. An interrupted write never transfers this ledger forward.
#[derive(Default)]
pub(super) struct Queue {
    pub(super) pending: VecDeque<InputEvent>,
    held: BTreeSet<HeldInput>,
    modifiers: Modifiers,
}

impl Queue {
    pub(super) fn motion_only(event: &InputEvent) -> bool {
        matches!(event, InputEvent::Pointer { .. } | InputEvent::Wheel { .. })
    }

    pub(super) fn neutral_hover(&self) -> bool {
        self.held.is_empty()
            && self.modifiers == Modifiers::NONE
            && self.pending.iter().all(Self::motion_only)
    }

    pub(super) fn clear(&mut self) {
        self.pending.clear();
        self.held.clear();
        self.modifiers = Modifiers::default();
    }

    fn push(&mut self, event: InputEvent) -> Result<(), ()> {
        if matches!(event, InputEvent::Pointer { .. })
            && let Some(tail @ InputEvent::Pointer { .. }) = self.pending.back_mut()
        {
            *tail = event;
            return Ok(());
        }
        if self.pending.len() >= CAPACITY {
            return Err(());
        }
        self.pending.push_back(event);
        Ok(())
    }

    /// An unmatched edge is local only. Losing an edge or modifier agreement
    /// instead invalidates the whole route, including any pending prefix.
    pub(super) fn submit(
        &mut self,
        modifiers: Modifiers,
        event: Event,
        paste: Option<PasteStamp>,
    ) -> Result<bool, ()> {
        let expected = match event {
            Event::Key { code, pressed } => {
                let flag = Modifiers::for_code(code);
                if pressed {
                    self.modifiers | flag
                } else {
                    Modifiers(self.modifiers.0 & !flag.0)
                }
            }
            _ => self.modifiers,
        };
        if modifiers != expected || (paste.is_some() && !event.paste(modifiers)) {
            return Err(());
        }
        let (input, pressed, flag) = match event {
            Event::Text(ch) => {
                if ch.is_control() {
                    return Err(());
                }
                self.push(InputEvent::Text(ch))?;
                return Ok(true);
            }
            Event::Wheel { x, y, dx, dy } => {
                if (dx, dy) == (0, 0) || dx.unsigned_abs().max(dy.unsigned_abs()) > 12_000 {
                    return Err(());
                }
                self.push(InputEvent::Pointer { x, y })?;
                self.push(InputEvent::Wheel { dx, dy })?;
                return Ok(true);
            }
            // A press before the grant was never sent. Its drag must not
            // become an ordinary movement eligible for automatic renewal.
            Event::Drag { button, .. } if !self.held.contains(&HeldInput::Button(button)) => {
                return Err(());
            }
            Event::Pointer { x, y } | Event::Drag { x, y, .. } => {
                self.push(InputEvent::Pointer { x, y })?;
                return Ok(true);
            }
            Event::Button {
                button, pressed, ..
            } => (HeldInput::Button(button), pressed, Modifiers::default()),
            Event::Key { code, .. } | Event::Repeat { code } => {
                let key = translate_ansi_key_code(code).ok_or(())?;
                let pressed = !matches!(event, Event::Key { pressed: false, .. });
                (HeldInput::Key(key), pressed, Modifiers::for_code(code))
            }
        };
        if matches!(event, Event::Repeat { .. }) {
            if !self.held.contains(&input) || flag != Modifiers::default() {
                return Ok(false);
            }
        } else if pressed {
            if !self.held.insert(input) {
                return Ok(false);
            }
        } else if !self.held.remove(&input) {
            return Ok(false);
        }
        if let Event::Button { x, y, .. } = event {
            self.push(InputEvent::Pointer { x, y })?;
        }
        self.modifiers = modifiers;
        // Only the wire event changes. The physical V is still held once,
        // repeats need a matching down, and the real V release clears it.
        self.push(if let Some(stamp) = paste {
            InputEvent::Paste(stamp)
        } else if pressed {
            InputEvent::Down(input)
        } else {
            InputEvent::Up(input)
        })?;
        Ok(true)
    }
}
