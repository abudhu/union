//! Local contract between the ordinary host and the optional LocalSystem
//! input helper on the ordinary desktop. Windows drops the host's own input
//! while an elevated window has focus. The helper inserts the same records
//! that the host would, one at a time, and nothing else: no window, program,
//! file, clipboard or command.
use union_core::{
    geometry::NormalizedPointer,
    lease::{HeldInput, Key, MouseButton},
};

pub const PIPE: &str = r"\\.\pipe\UnionElevated";

/// The largest wheel step the host inserts at once.
pub const WHEEL: i16 = 12_000;

/// Only the client's physical ANSI make codes, not arbitrary wire u16s,
/// embedded prefixes/breaks, system keys, or multi-record scan sequences.
pub fn supported(key: Key) -> bool {
    match key.extended {
        false => matches!(key.scan, 0x01..=0x36 | 0x38..=0x39),
        true => matches!(
            key.scan,
            0x1d | 0x38 | 0x47..=0x49 | 0x4b | 0x4d | 0x4f..=0x51 | 0x53
        ),
    }
}

/// Exactly one INPUT record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Move(NormalizedPointer),
    Wheel {
        at: NormalizedPointer,
        horizontal: bool,
        delta: i16,
    },
    Key {
        key: Key,
        down: bool,
    },
    /// Only a release may come without a position.
    Button {
        button: MouseButton,
        down: bool,
        at: Option<NormalizedPointer>,
    },
    Unicode {
        unit: u16,
        down: bool,
    },
}

/// Each request gets one byte back: 1 for yes, anything else for no.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    Insert(Action),
    /// Is this input up? The host cannot tell while an elevated window has
    /// focus, because its own key state then always reads as up.
    Available(HeldInput),
}

const BUTTONS: [MouseButton; 5] = [
    MouseButton::Left,
    MouseButton::Right,
    MouseButton::Middle,
    MouseButton::X1,
    MouseButton::X2,
];

fn index(button: MouseButton) -> i16 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::X1 => 3,
        MouseButton::X2 => 4,
    }
}

impl Request {
    /// Kind, flags, two unsigned operands and one signed.
    pub const LEN: usize = 8;

    pub fn encode(self) -> [u8; Self::LEN] {
        let bits = |low: bool, high: bool| u8::from(low) | u8::from(high) << 1;
        let (kind, flags, a, b, c) = match self {
            Self::Insert(Action::Move(at)) => (0, 0, at.x, at.y, 0),
            Self::Insert(Action::Wheel {
                at,
                horizontal,
                delta,
            }) => (1, bits(horizontal, false), at.x, at.y, delta),
            Self::Insert(Action::Key { key, down }) => {
                (2, bits(down, key.extended), key.scan, 0, 0)
            }
            Self::Insert(Action::Button { button, down, at }) => {
                let point = at.unwrap_or(NormalizedPointer { x: 0, y: 0 });
                let flags = bits(down, at.is_some());
                (3, flags, point.x, point.y, index(button))
            }
            Self::Insert(Action::Unicode { unit, down }) => (4, bits(down, false), unit, 0, 0),
            Self::Available(HeldInput::Key(key)) => (5, bits(false, key.extended), key.scan, 0, 0),
            Self::Available(HeldInput::Button(button)) => (6, 0, 0, 0, index(button)),
        };
        let mut out = [kind, flags, 0, 0, 0, 0, 0, 0];
        out[2..4].copy_from_slice(&a.to_le_bytes());
        out[4..6].copy_from_slice(&b.to_le_bytes());
        out[6..].copy_from_slice(&c.to_le_bytes());
        out
    }

    /// Accepts only what `encode` produces for an input the host supports.
    pub fn decode(bytes: [u8; Self::LEN]) -> Option<Self> {
        let [kind, flags, a, b, c, d, e, f] = bytes;
        let (low, high) = (flags & 1 != 0, flags & 2 != 0);
        let at = NormalizedPointer {
            x: u16::from_le_bytes([a, b]),
            y: u16::from_le_bytes([c, d]),
        };
        let signed = i16::from_le_bytes([e, f]);
        let key = Key {
            scan: at.x,
            extended: high,
        };
        let button = || BUTTONS.get(usize::try_from(signed).ok()?).copied();
        let request = match kind {
            0 => Self::Insert(Action::Move(at)),
            1 if signed != 0 && signed.unsigned_abs() <= WHEEL.unsigned_abs() => {
                Self::Insert(Action::Wheel {
                    at,
                    horizontal: low,
                    delta: signed,
                })
            }
            2 if supported(key) => Self::Insert(Action::Key { key, down: low }),
            3 if high || !low => Self::Insert(Action::Button {
                button: button()?,
                down: low,
                at: high.then_some(at),
            }),
            4 => Self::Insert(Action::Unicode {
                unit: at.x,
                down: low,
            }),
            5 if supported(key) => Self::Available(HeldInput::Key(key)),
            6 => Self::Available(HeldInput::Button(button()?)),
            _ => return None,
        };
        // Any bit without a meaning for this kind is malformed.
        (request.encode() == bytes).then_some(request)
    }
}

/// What one caller holds down, in case it disappears without releasing it.
#[derive(Default)]
pub struct Held {
    inputs: Vec<HeldInput>,
    unit: Option<u16>,
}

impl Held {
    pub fn note(&mut self, action: Action) {
        let (input, down) = match action {
            Action::Move(_) | Action::Wheel { .. } => return,
            Action::Unicode { unit, down } => {
                self.unit = down.then_some(unit);
                return;
            }
            Action::Key { key, down } => (HeldInput::Key(key), down),
            Action::Button { button, down, .. } => (HeldInput::Button(button), down),
        };
        self.settle(input);
        if down {
            self.inputs.push(input);
        }
    }

    /// This input was seen up, so a later down belongs to someone else.
    pub fn settle(&mut self, input: HeldInput) {
        self.inputs.retain(|&held| held != input);
    }

    pub fn is_empty(&self) -> bool {
        self.inputs.is_empty() && self.unit.is_none()
    }

    /// Newest first, so that modifiers usually outlast what they modify, and
    /// only what still reads as `down`. Half a character has no key state.
    pub fn releases(self, down: impl Fn(HeldInput) -> bool) -> impl Iterator<Item = Action> {
        let unit = self.unit.map(|unit| Action::Unicode { unit, down: false });
        let inputs = self.inputs.into_iter().rev();
        unit.into_iter().chain(
            inputs
                .filter(move |&input| down(input))
                .map(|input| match input {
                    HeldInput::Key(key) => Action::Key { key, down: false },
                    HeldInput::Button(button) => Action::Button {
                        button,
                        down: false,
                        at: None,
                    },
                }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: NormalizedPointer = NormalizedPointer { x: 513, y: 65535 };
    const SHIFT: Key = Key {
        scan: 0x2a,
        extended: false,
    };

    fn button(down: bool, at: Option<NormalizedPointer>) -> Action {
        Action::Button {
            button: MouseButton::X2,
            down,
            at,
        }
    }

    #[test]
    fn every_supported_record_survives_and_nothing_else_decodes() {
        let mut valid = vec![
            Request::Insert(Action::Move(AT)),
            Request::Insert(button(true, Some(AT))),
            Request::Insert(button(false, Some(AT))),
            Request::Insert(button(false, None)),
        ];
        for delta in [-WHEEL, -1, 1, WHEEL] {
            for horizontal in [false, true] {
                valid.push(Request::Insert(Action::Wheel {
                    at: AT,
                    horizontal,
                    delta,
                }));
            }
        }
        for down in [false, true] {
            valid.push(Request::Insert(Action::Unicode { unit: 0xd83d, down }));
            valid.push(Request::Insert(Action::Key { key: SHIFT, down }));
        }
        valid.extend(BUTTONS.map(|button| Request::Available(HeldInput::Button(button))));
        valid.push(Request::Available(HeldInput::Key(SHIFT)));
        for request in valid {
            assert_eq!(Request::decode(request.encode()), Some(request));
            // Unused flag bits never pass as something close to the request.
            let mut raw = request.encode();
            raw[1] |= 4;
            assert_eq!(Request::decode(raw), None, "{request:?}");
        }
        for scan in 0..=0x1ff {
            for extended in [false, true] {
                let key = Key { scan, extended };
                for request in [
                    Request::Insert(Action::Key { key, down: true }),
                    Request::Available(HeldInput::Key(key)),
                ] {
                    assert_eq!(
                        Request::decode(request.encode()),
                        supported(key).then_some(request)
                    );
                }
            }
        }
        for bad in [
            Request::Insert(button(true, None)).encode(),
            Request::Insert(Action::Wheel {
                at: AT,
                horizontal: false,
                delta: 0,
            })
            .encode(),
            Request::Insert(Action::Wheel {
                at: AT,
                horizontal: false,
                delta: i16::MIN,
            })
            .encode(),
            [3, 0, 0, 0, 0, 0, 5, 0],       // no such button
            [3, 0, 0, 0, 0, 0, 0xff, 0xff], // negative button
            [3, 0, 1, 0, 0, 0, 0, 0],       // a position that is not flagged
            [0, 0, 0, 0, 0, 0, 1, 0],       // trailing operand
            [2, 1, 0x2a, 0, 1, 0, 0, 0],
            [6, 1, 0, 0, 0, 0, 0, 0],
            [7, 0, 0, 0, 0, 0, 0, 0],
            [255; 8],
        ] {
            assert_eq!(Request::decode(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_vanished_host_leaves_exactly_its_own_unreleased_inputs() {
        let key = |scan, down| Action::Key {
            key: Key {
                scan,
                extended: false,
            },
            down,
        };
        let mut held = Held::default();
        for action in [
            key(0x2a, true),
            key(0x1e, true),
            key(0x1e, true), // a repeat owes one release
            Action::Move(AT),
            button(true, Some(AT)),
            key(0x1f, true),
            key(0x1f, false),
            key(0x20, true), // reads as up by the time the host is gone
            Action::Unicode {
                unit: 0xe9,
                down: true,
            },
        ] {
            held.note(action);
        }
        assert!(!held.is_empty());
        let down = |input| !matches!(input, HeldInput::Key(Key { scan: 0x20, .. }));
        assert_eq!(
            held.releases(down).collect::<Vec<_>>(),
            [
                Action::Unicode {
                    unit: 0xe9,
                    down: false
                },
                button(false, None),
                key(0x1e, false),
                key(0x2a, false),
            ]
        );
        let mut settled = Held::default();
        for down in [true, false] {
            settled.note(Action::Unicode { unit: 0xe9, down });
            settled.note(button(down, Some(AT)));
        }
        assert!(settled.is_empty());
        // Seen up after a prompt took its release: the next down is local.
        settled.note(key(0x2a, true));
        settled.note(key(0x1c, true));
        settled.settle(HeldInput::Key(Key {
            scan: 0x1c,
            extended: false,
        }));
        assert_eq!(
            settled.releases(|_| true).collect::<Vec<_>>(),
            [key(0x2a, false)]
        );
    }
}
