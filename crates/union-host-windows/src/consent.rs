//! Local contract between the ordinary host and the optional consent helper,
//! which runs as LocalSystem. The helper decodes with this module, so what it
//! cannot express here the host cannot ask for: no text, no letters or digits
//! (a password cannot pass), no other button, no wheel and no commands.
use union_core::{geometry::NormalizedPointer, lease::Key};

pub const PIPE: &str = r"\\.\pipe\UnionConsent";
/// The only program the service answers, from its own install directory.
pub const HOST: &str = "union-host.exe";
/// Offset of the first BGRA row in the shared picture.
pub const PIXELS: usize = 64;

/// The part of the desktop the session already streams, in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

impl Area {
    pub const LEN: usize = 16;

    pub fn encode(self) -> [u8; Self::LEN] {
        let mut out = [0; Self::LEN];
        for (to, value) in
            out.chunks_exact_mut(4)
                .zip([self.left, self.top, self.width, self.height])
        {
            to.copy_from_slice(&value.to_le_bytes());
        }
        out
    }

    pub fn decode(bytes: [u8; Self::LEN]) -> Option<Self> {
        let at = |i: usize| i32::from_le_bytes(bytes[i..i + 4].try_into().expect("four bytes"));
        let area = Self {
            left: at(0),
            top: at(4),
            width: at(8),
            height: at(12),
        };
        let side = 1..=16_384;
        (side.contains(&area.width)
            && side.contains(&area.height)
            && area.left.checked_add(area.width).is_some()
            && area.top.checked_add(area.height).is_some())
        .then_some(area)
    }

    pub fn pitch(self) -> usize {
        self.width as usize * 4
    }

    pub fn shared_len(self) -> usize {
        PIXELS + self.pitch() * self.height as usize
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Refusal {
    /// Not the installed host in the signed-in console session.
    Caller = 1,
    /// Windows refused to start the helper.
    Launch = 2,
    /// The helper could not prepare its desktop or the picture.
    Setup = 3,
}

/// Handle values already duplicated into the host process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Handles {
    pub picture: u64,
    pub want: u64,
    pub done: u64,
}

/// The first reply, from the service on refusal and otherwise the helper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    Ready(Handles),
    /// The second field is a Win32 or HRESULT code for the report.
    Refused(u32, u32),
}

impl Reply {
    pub const LEN: usize = 32;

    pub fn encode(self) -> [u8; Self::LEN] {
        let mut out = [0; Self::LEN];
        match self {
            Self::Ready(handles) => {
                for (to, value) in
                    out[8..]
                        .chunks_exact_mut(8)
                        .zip([handles.picture, handles.want, handles.done])
                {
                    to.copy_from_slice(&value.to_le_bytes());
                }
            }
            Self::Refused(why, code) => {
                out[..4].copy_from_slice(&why.to_le_bytes());
                out[4..8].copy_from_slice(&code.to_le_bytes());
            }
        }
        out
    }

    pub fn decode(bytes: [u8; Self::LEN]) -> Self {
        let word = |i: usize| u32::from_le_bytes(bytes[i..i + 4].try_into().expect("four bytes"));
        let long = |i: usize| u64::from_le_bytes(bytes[i..i + 8].try_into().expect("eight bytes"));
        match word(0) {
            0 => Self::Ready(Handles {
                picture: long(8),
                want: long(16),
                done: long(24),
            }),
            why => Self::Refused(why, word(4)),
        }
    }
}

/// Everything the host can ask of a prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    Move(NormalizedPointer),
    Left { at: NormalizedPointer, down: bool },
    Key { key: Key, down: bool },
}

// Escape, Tab, Enter, both Shifts and the arrow keys. Not Space: it presses a
// button on its way up, so letting go after a disconnect would answer.
fn navigation(key: Key) -> bool {
    match key.extended {
        false => matches!(key.scan, 0x01 | 0x0f | 0x1c | 0x2a | 0x36),
        true => matches!(key.scan, 0x48 | 0x4b | 0x4d | 0x50),
    }
}

impl Input {
    /// Prompt, kind, flags and two operands.
    pub const LEN: usize = 10;

    pub fn key(key: Key, down: bool) -> Option<Self> {
        navigation(key).then_some(Self::Key { key, down })
    }

    pub fn encode(self, prompt: u32) -> [u8; Self::LEN] {
        let (kind, flags, a, b) = match self {
            Self::Move(at) => (0, 0, at.x, at.y),
            Self::Left { at, down } => (1, u8::from(down), at.x, at.y),
            Self::Key { key, down } => {
                (2, u8::from(down) | u8::from(key.extended) << 1, key.scan, 0)
            }
        };
        let mut out = [0; Self::LEN];
        out[..4].copy_from_slice(&prompt.to_le_bytes());
        out[4] = kind;
        out[5] = flags;
        out[6..8].copy_from_slice(&a.to_le_bytes());
        out[8..].copy_from_slice(&b.to_le_bytes());
        out
    }

    pub fn decode(bytes: [u8; Self::LEN]) -> Option<(u32, Self)> {
        let prompt = u32::from_le_bytes(bytes[..4].try_into().expect("four bytes"));
        let a = u16::from_le_bytes([bytes[6], bytes[7]]);
        let b = u16::from_le_bytes([bytes[8], bytes[9]]);
        let at = NormalizedPointer { x: a, y: b };
        let input = match (bytes[4], bytes[5]) {
            (0, 0) => Self::Move(at),
            (1, flags @ 0..=1) => Self::Left {
                at,
                down: flags == 1,
            },
            (2, flags @ 0..=3) if b == 0 => Self::key(
                Key {
                    scan: a,
                    extended: flags & 2 != 0,
                },
                flags & 1 != 0,
            )?,
            _ => return None,
        };
        (prompt != 0).then_some((prompt, input))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: NormalizedPointer = NormalizedPointer { x: 513, y: 65535 };

    #[test]
    fn only_pointer_left_button_and_navigation_keys_survive_the_boundary() {
        let enter = Key {
            scan: 0x1c,
            extended: false,
        };
        let left = Key {
            scan: 0x4b,
            extended: true,
        };
        for input in [
            Input::Move(AT),
            Input::Left { at: AT, down: true },
            Input::Left {
                at: AT,
                down: false,
            },
            Input::key(enter, true).unwrap(),
            Input::key(left, false).unwrap(),
        ] {
            assert_eq!(Input::decode(input.encode(77)), Some((77, input)));
            assert_eq!(Input::decode(input.encode(0)), None, "no prompt");
        }
        // Letters, digits, Space, Control, Alt, Windows and keypad Enter.
        for scan in 0..=0xff {
            for extended in [false, true] {
                let key = Key { scan, extended };
                let mut raw = Input::Key { key, down: true }.encode(77);
                let allowed = Input::key(key, true);
                assert_eq!(Input::decode(raw).map(|(_, input)| input), allowed);
                raw[8] = 1;
                assert_eq!(Input::decode(raw), None, "trailing operand");
            }
        }
        assert_eq!(
            (0..=0xff)
                .flat_map(|scan| [false, true].map(|extended| Key { scan, extended }))
                .filter(|&key| Input::key(key, true).is_some())
                .count(),
            9
        );
        for (kind, flags) in [(0, 1), (1, 2), (2, 4), (3, 0), (255, 255)] {
            let mut raw = Input::Move(AT).encode(77);
            (raw[4], raw[5]) = (kind, flags);
            assert_eq!(Input::decode(raw), None, "{kind} {flags}");
        }
    }

    #[test]
    fn area_bounds_the_shared_picture_before_any_allocation() {
        let area = Area {
            left: -2496,
            top: 0,
            width: 2496,
            height: 1664,
        };
        assert_eq!(Area::decode(area.encode()), Some(area));
        assert_eq!(area.shared_len(), 64 + 2496 * 1664 * 4);
        for bad in [
            Area { width: 0, ..area },
            Area { height: -1, ..area },
            Area {
                width: 16_385,
                ..area
            },
            Area {
                left: i32::MAX,
                ..area
            },
        ] {
            assert_eq!(Area::decode(bad.encode()), None, "{bad:?}");
        }
    }

    #[test]
    fn reply_distinguishes_handles_from_a_refusal() {
        let ready = Reply::Ready(Handles {
            picture: 0x1_0000_0004,
            want: 8,
            done: 12,
        });
        let refused = Reply::Refused(Refusal::Launch as u32, 5);
        assert_eq!(Reply::decode(ready.encode()), ready);
        assert_eq!(Reply::decode(refused.encode()), refused);
    }
}
