//! Physical ANSI positions only; never characters, text, or target-layout keys.
//!
//! Sources: Apple's HIToolbox Events.h virtual-keycode tables and Microsoft's
//! "About Keyboard Input" Scan 1 Make table. See the frozen handoff references
//! and mapping-evidence.json for the exact source digests and per-key rows.
//!
//! The caller must intercept the local pause chord
//! (including its paired repeat/up) BEFORE ordinary translation. This function
//! has no event access, modifier-state policy, authority check, or native effect.
//! Command policy is undecided. Fn, Caps Lock, keypad/function/media/system keys,
//! ISO/JIS-only positions and multi-sequence keys are deliberately unsupported.

use union_core::lease::Key;

pub(super) const fn translate_ansi_key_code(key_code: u16) -> Option<Key> {
    // E0 is represented by extended; scan contains only the make-code byte.
    let (scan, extended) = match key_code {
        0x00 => (0x1e, false), // kVK_ANSI_A
        0x01 => (0x1f, false), // kVK_ANSI_S
        0x02 => (0x20, false), // kVK_ANSI_D
        0x03 => (0x21, false), // kVK_ANSI_F
        0x04 => (0x23, false), // kVK_ANSI_H
        0x05 => (0x22, false), // kVK_ANSI_G
        0x06 => (0x2c, false), // kVK_ANSI_Z
        0x07 => (0x2d, false), // kVK_ANSI_X
        0x08 => (0x2e, false), // kVK_ANSI_C
        0x09 => (0x2f, false), // kVK_ANSI_V
        0x0b => (0x30, false), // kVK_ANSI_B
        0x0c => (0x10, false), // kVK_ANSI_Q
        0x0d => (0x11, false), // kVK_ANSI_W
        0x0e => (0x12, false), // kVK_ANSI_E
        0x0f => (0x13, false), // kVK_ANSI_R
        0x10 => (0x15, false), // kVK_ANSI_Y
        0x11 => (0x14, false), // kVK_ANSI_T
        0x12 => (0x02, false), // kVK_ANSI_1
        0x13 => (0x03, false), // kVK_ANSI_2
        0x14 => (0x04, false), // kVK_ANSI_3
        0x15 => (0x05, false), // kVK_ANSI_4
        0x16 => (0x07, false), // kVK_ANSI_6
        0x17 => (0x06, false), // kVK_ANSI_5
        0x18 => (0x0d, false), // kVK_ANSI_Equal
        0x19 => (0x0a, false), // kVK_ANSI_9
        0x1a => (0x08, false), // kVK_ANSI_7
        0x1b => (0x0c, false), // kVK_ANSI_Minus
        0x1c => (0x09, false), // kVK_ANSI_8
        0x1d => (0x0b, false), // kVK_ANSI_0
        0x1e => (0x1b, false), // kVK_ANSI_RightBracket
        0x1f => (0x18, false), // kVK_ANSI_O
        0x20 => (0x16, false), // kVK_ANSI_U
        0x21 => (0x1a, false), // kVK_ANSI_LeftBracket
        0x22 => (0x17, false), // kVK_ANSI_I
        0x23 => (0x19, false), // kVK_ANSI_P
        0x24 => (0x1c, false), // kVK_Return
        0x25 => (0x26, false), // kVK_ANSI_L
        0x26 => (0x24, false), // kVK_ANSI_J
        0x27 => (0x28, false), // kVK_ANSI_Quote
        0x28 => (0x25, false), // kVK_ANSI_K
        0x29 => (0x27, false), // kVK_ANSI_Semicolon
        0x2a => (0x2b, false), // kVK_ANSI_Backslash
        0x2b => (0x33, false), // kVK_ANSI_Comma
        0x2c => (0x35, false), // kVK_ANSI_Slash
        0x2d => (0x31, false), // kVK_ANSI_N
        0x2e => (0x32, false), // kVK_ANSI_M
        0x2f => (0x34, false), // kVK_ANSI_Period
        0x30 => (0x0f, false), // kVK_Tab
        0x31 => (0x39, false), // kVK_Space
        0x32 => (0x29, false), // kVK_ANSI_Grave
        0x33 => (0x0e, false), // kVK_Delete
        0x35 => (0x01, false), // kVK_Escape
        0x38 => (0x2a, false), // kVK_Shift
        0x3a => (0x38, false), // kVK_Option
        0x3b => (0x1d, false), // kVK_Control
        0x3c => (0x36, false), // kVK_RightShift
        0x3d => (0x38, true),  // kVK_RightOption
        0x3e => (0x1d, true),  // kVK_RightControl
        0x73 => (0x47, true),  // kVK_Home
        0x74 => (0x49, true),  // kVK_PageUp
        0x75 => (0x53, true),  // kVK_ForwardDelete
        0x77 => (0x4f, true),  // kVK_End
        0x79 => (0x51, true),  // kVK_PageDown
        0x7b => (0x4b, true),  // kVK_LeftArrow
        0x7c => (0x4d, true),  // kVK_RightArrow
        0x7d => (0x50, true),  // kVK_DownArrow
        0x7e => (0x48, true),  // kVK_UpArrow
        _ => return None,
    };
    Some(Key { scan, extended })
}

#[cfg(test)]
mod tests {
    use super::translate_ansi_key_code;
    use std::collections::BTreeSet;
    use union_core::lease::Key;

    fn assert_plain(cases: &[(u16, u16)]) {
        for &(apple, scan) in cases {
            assert_eq!(
                translate_ansi_key_code(apple),
                Some(Key {
                    scan,
                    extended: false
                }),
                "physical Apple code {apple:#06x}"
            );
        }
    }

    #[test]
    fn letters_are_ansi_positions_not_character_codes() {
        assert_plain(&[
            (0x00, 0x1e),
            (0x0b, 0x30),
            (0x08, 0x2e),
            (0x02, 0x20),
            (0x0e, 0x12),
            (0x03, 0x21),
            (0x05, 0x22),
            (0x04, 0x23),
            (0x22, 0x17),
            (0x26, 0x24),
            (0x28, 0x25),
            (0x25, 0x26),
            (0x2e, 0x32),
            (0x2d, 0x31),
            (0x1f, 0x18),
            (0x23, 0x19),
            (0x0c, 0x10),
            (0x0f, 0x13),
            (0x01, 0x1f),
            (0x11, 0x14),
            (0x20, 0x16),
            (0x09, 0x2f),
            (0x0d, 0x11),
            (0x07, 0x2d),
            (0x10, 0x15),
            (0x06, 0x2c),
        ]);
        assert_eq!(translate_ansi_key_code(u16::from(b'A')), None);
    }

    #[test]
    fn digits_are_top_row_not_keypad() {
        assert_plain(&[
            (0x12, 0x02),
            (0x13, 0x03),
            (0x14, 0x04),
            (0x15, 0x05),
            (0x17, 0x06),
            (0x16, 0x07),
            (0x1a, 0x08),
            (0x1c, 0x09),
            (0x19, 0x0a),
            (0x1d, 0x0b),
        ]);
    }

    #[test]
    fn punctuation_uses_ansi_physical_positions() {
        assert_plain(&[
            (0x18, 0x0d),
            (0x1b, 0x0c),
            (0x1e, 0x1b),
            (0x21, 0x1a),
            (0x27, 0x28),
            (0x29, 0x27),
            (0x2a, 0x2b),
            (0x2b, 0x33),
            (0x2c, 0x35),
            (0x2f, 0x34),
            (0x32, 0x29),
        ]);
    }

    #[test]
    fn ordinary_controls_include_backspace_and_bare_escape() {
        assert_plain(&[
            (0x24, 0x1c),
            (0x30, 0x0f),
            (0x31, 0x39),
            (0x33, 0x0e),
            (0x35, 0x01),
        ]);
    }

    #[test]
    fn left_and_right_modifiers_keep_distinct_scan_extended_pairs() {
        let cases = [
            (0x38, 0x2a, false),
            (0x3c, 0x36, false),
            (0x3b, 0x1d, false),
            (0x3e, 0x1d, true),
            (0x3a, 0x38, false),
            (0x3d, 0x38, true),
        ];
        let mut distinct = BTreeSet::new();
        for (apple, scan, extended) in cases {
            let expected = Key { scan, extended };
            assert_eq!(translate_ansi_key_code(apple), Some(expected));
            assert!(distinct.insert(expected));
        }
    }

    #[test]
    fn navigation_stores_only_the_scan_byte_and_e0_as_extended() {
        for (apple, scan) in [
            (0x73, 0x47),
            (0x74, 0x49),
            (0x75, 0x53),
            (0x77, 0x4f),
            (0x79, 0x51),
            (0x7b, 0x4b),
            (0x7c, 0x4d),
            (0x7d, 0x50),
            (0x7e, 0x48),
        ] {
            assert_eq!(
                translate_ansi_key_code(apple),
                Some(Key {
                    scan,
                    extended: true
                })
            );
        }
        assert_ne!(translate_ansi_key_code(0x33), translate_ansi_key_code(0x75));
    }

    #[test]
    fn unsupported_unknown_and_large_codes_never_fall_back_or_truncate() {
        for apple in [
            0x0a,
            0x34,
            0x36,
            0x37,
            0x39,
            0x3f,
            0x40,
            0x41,
            0x43,
            0x45,
            0x47,
            0x48,
            0x49,
            0x4a,
            0x4b,
            0x4c,
            0x4e,
            0x51,
            0x52,
            0x5d,
            0x5e,
            0x5f,
            0x66,
            0x68,
            0x69,
            0x6b,
            0x72,
            0x7a,
            0x7f,
            0x80,
            0xff,
            0x100,
            0x135,
            0xe01d,
            u16::MAX,
        ] {
            assert_eq!(translate_ansi_key_code(apple), None, "{apple:#06x}");
        }
    }

    #[test]
    fn accepted_pairs_are_unique_and_the_allowlist_is_bounded() {
        let mut pairs = BTreeSet::new();
        for apple in 0..=u16::MAX {
            if let Some(key) = translate_ansi_key_code(apple) {
                assert!((1..=0x7f).contains(&key.scan));
                assert!(pairs.insert(key), "alias at Apple code {apple:#06x}");
            }
        }
        assert_eq!(pairs.len(), 67);
    }
}
