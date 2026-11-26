//! Key press to terminal byte sequence mapping (xterm conventions).

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl Mods {
    /// xterm modifier parameter: 1 + shift + 2*alt + 4*ctrl; 1 means none.
    fn param(self) -> u8 {
        1 + u8::from(self.shift) + 2 * u8::from(self.alt) + 4 * u8::from(self.ctrl)
    }

    fn any(self) -> bool {
        self.ctrl || self.alt || self.shift
    }
}

/// Keypad operator keys by their gpui names (X11 reports `KP_Add` as "add" and so on)
/// with the final byte of their application-keypad (DECKPAM) sequence `ESC O <byte>`
/// and the character they type in numeric keypad mode.
fn keypad_operator(key: &str) -> Option<(u8, &'static str)> {
    Some(match key {
        "multiply" => (b'j', "*"),
        "add" => (b'k', "+"),
        "separator" => (b'l', ","),
        "subtract" => (b'm', "-"),
        "decimal" => (b'n', "."),
        "divide" => (b'o', "/"),
        "equal" => (b'X', "="),
        _ => return None,
    })
}

/// Translate a key press. `key` is the gpui key name ("a", "enter", "f5", ...),
/// `key_char` the text the key would insert (already shifted), `app_cursor`
/// DECCKM, `app_keypad` DECKPAM. Returns `None` for keys that produce nothing
/// (bare modifiers, ...).
///
/// Application keypad: gpui does not tell the keypad digits and Enter from the
/// main row's (`KP_5` and `5` both arrive as key "5"), so only the keypad
/// operator keys (+ - * / . , =) switch to their `ESC O x` sequences.
pub fn key_to_bytes(
    key: &str,
    key_char: Option<&str>,
    m: Mods,
    app_cursor: bool,
    app_keypad: bool,
) -> Option<Vec<u8>> {
    // Cursor keys and Home/End: CSI (or SS3 in application mode) + letter.
    let cursor_letter = match key {
        "up" => Some('A'),
        "down" => Some('B'),
        "right" => Some('C'),
        "left" => Some('D'),
        "home" => Some('H'),
        "end" => Some('F'),
        _ => None,
    };
    if let Some(l) = cursor_letter {
        return Some(if m.any() {
            format!("\x1b[1;{}{l}", m.param()).into_bytes()
        } else if app_cursor {
            format!("\x1bO{l}").into_bytes()
        } else {
            format!("\x1b[{l}").into_bytes()
        });
    }
    // Tilde keys.
    let tilde = match key {
        "insert" => Some(2),
        "delete" => Some(3),
        "pageup" => Some(5),
        "pagedown" => Some(6),
        "f5" => Some(15),
        "f6" => Some(17),
        "f7" => Some(18),
        "f8" => Some(19),
        "f9" => Some(20),
        "f10" => Some(21),
        "f11" => Some(23),
        "f12" => Some(24),
        "f13" => Some(25),
        "f14" => Some(26),
        "f15" => Some(28),
        "f16" => Some(29),
        "f17" => Some(31),
        "f18" => Some(32),
        "f19" => Some(33),
        "f20" => Some(34),
        _ => None,
    };
    if let Some(n) = tilde {
        return Some(if m.any() {
            format!("\x1b[{n};{}~", m.param()).into_bytes()
        } else {
            format!("\x1b[{n}~").into_bytes()
        });
    }
    // F1-F4: SS3 P..S, CSI 1;m P..S with modifiers.
    let ss3 = match key {
        "f1" => Some('P'),
        "f2" => Some('Q'),
        "f3" => Some('R'),
        "f4" => Some('S'),
        _ => None,
    };
    if let Some(l) = ss3 {
        return Some(if m.any() {
            format!("\x1b[1;{}{l}", m.param()).into_bytes()
        } else {
            format!("\x1bO{l}").into_bytes()
        });
    }

    if let Some((fin, typed)) = keypad_operator(key) {
        if app_keypad {
            return Some(if m.any() {
                format!("\x1bO{}{}", m.param(), fin as char).into_bytes()
            } else {
                vec![0x1b, b'O', fin]
            });
        }
        let text = key_char.filter(|s| !s.is_empty()).unwrap_or(typed);
        let mut v = text.as_bytes().to_vec();
        if m.alt {
            v.insert(0, 0x1b);
        }
        return Some(v);
    }

    let alt_prefix = |mut v: Vec<u8>| {
        if m.alt {
            v.insert(0, 0x1b);
        }
        v
    };
    match key {
        "enter" => return Some(alt_prefix(vec![b'\r'])),
        "escape" => return Some(alt_prefix(vec![0x1b])),
        "tab" => {
            // Shift+Tab is CSI Z; Alt adds the ESC prefix to either form.
            return Some(alt_prefix(if m.shift {
                b"\x1b[Z".to_vec()
            } else {
                vec![b'\t']
            }));
        }
        "backspace" => {
            return Some(alt_prefix(vec![if m.ctrl { 0x08 } else { 0x7f }]));
        }
        "space" => {
            return Some(alt_prefix(if m.ctrl { vec![0] } else { vec![b' '] }));
        }
        _ => {}
    }

    // Single-character keys.
    let mut chars = key.chars();
    let base = match (chars.next(), chars.next()) {
        (Some(c), None) => c,
        _ => {
            // Not a single-character key name (shift, control, capslock, ...).
            return None;
        }
    };

    if m.ctrl {
        let b = match base.to_ascii_lowercase() {
            c @ 'a'..='z' => Some(c as u8 - b'a' + 1),
            '@' | '2' | ' ' => Some(0),
            '[' | '3' => Some(0x1b),
            '\\' | '4' => Some(0x1c),
            ']' | '5' => Some(0x1d),
            '^' | '6' => Some(0x1e),
            '_' | '/' | '7' => Some(0x1f),
            '8' | '?' => Some(0x7f),
            _ => None,
        };
        if let Some(b) = b {
            return Some(alt_prefix(vec![b]));
        }
        // Ctrl + something with no control code: send it as typed.
    }

    let text = match key_char {
        Some(s) if !s.is_empty() => s,
        _ => {
            // No text (for example Alt-modified on some layouts): fall back to the key itself.
            let mut s = String::new();
            s.push(if m.shift {
                base.to_ascii_uppercase()
            } else {
                base
            });
            return Some(alt_prefix(s.into_bytes()));
        }
    };
    Some(alt_prefix(text.as_bytes().to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Mods = Mods {
        ctrl: false,
        alt: false,
        shift: false,
    };
    const CTRL: Mods = Mods {
        ctrl: true,
        alt: false,
        shift: false,
    };
    const ALT: Mods = Mods {
        ctrl: false,
        alt: true,
        shift: false,
    };
    const SHIFT: Mods = Mods {
        ctrl: false,
        alt: false,
        shift: true,
    };

    fn k(key: &str, ch: Option<&str>, m: Mods) -> Vec<u8> {
        key_to_bytes(key, ch, m, false, false).expect("mapped")
    }

    #[test]
    fn printable() {
        assert_eq!(k("a", Some("a"), NONE), b"a");
        assert_eq!(k("a", Some("A"), SHIFT), b"A");
        assert_eq!(k("1", Some("!"), NONE), b"!");
        assert_eq!(k("e", Some("é"), NONE), "é".as_bytes());
        assert_eq!(k("space", Some(" "), NONE), b" ");
    }

    #[test]
    fn editing_keys() {
        assert_eq!(k("enter", None, NONE), b"\r");
        assert_eq!(k("tab", None, NONE), b"\t");
        assert_eq!(k("tab", None, SHIFT), b"\x1b[Z");
        assert_eq!(k("backspace", None, NONE), b"\x7f");
        assert_eq!(k("backspace", None, ALT), b"\x1b\x7f");
        assert_eq!(k("escape", None, NONE), b"\x1b");
        assert_eq!(k("delete", None, NONE), b"\x1b[3~");
        assert_eq!(k("insert", None, NONE), b"\x1b[2~");
    }

    #[test]
    fn arrows_respect_application_mode() {
        assert_eq!(
            key_to_bytes("up", None, NONE, false, false).unwrap(),
            b"\x1b[A"
        );
        assert_eq!(
            key_to_bytes("up", None, NONE, true, false).unwrap(),
            b"\x1bOA"
        );
        assert_eq!(
            key_to_bytes("left", None, NONE, true, false).unwrap(),
            b"\x1bOD"
        );
        assert_eq!(
            key_to_bytes("home", None, NONE, false, false).unwrap(),
            b"\x1b[H"
        );
        assert_eq!(
            key_to_bytes("end", None, NONE, true, false).unwrap(),
            b"\x1bOF"
        );
        // Modified arrows always use the CSI 1;m form.
        assert_eq!(
            key_to_bytes("right", None, CTRL, true, false).unwrap(),
            b"\x1b[1;5C"
        );
        assert_eq!(
            key_to_bytes("left", None, ALT, false, false).unwrap(),
            b"\x1b[1;3D"
        );
        assert_eq!(
            key_to_bytes("up", None, SHIFT, false, false).unwrap(),
            b"\x1b[1;2A"
        );
    }

    #[test]
    fn paging_and_function_keys() {
        assert_eq!(k("pageup", None, NONE), b"\x1b[5~");
        assert_eq!(k("pagedown", None, NONE), b"\x1b[6~");
        assert_eq!(k("pageup", None, CTRL), b"\x1b[5;5~");
        assert_eq!(k("f1", None, NONE), b"\x1bOP");
        assert_eq!(k("f4", None, NONE), b"\x1bOS");
        assert_eq!(k("f1", None, SHIFT), b"\x1b[1;2P");
        assert_eq!(k("f5", None, NONE), b"\x1b[15~");
        assert_eq!(k("f12", None, NONE), b"\x1b[24~");
        assert_eq!(k("f5", None, CTRL), b"\x1b[15;5~");
    }

    #[test]
    fn control_combinations() {
        assert_eq!(k("c", None, CTRL), vec![3]);
        assert_eq!(k("a", None, CTRL), vec![1]);
        assert_eq!(k("z", None, CTRL), vec![26]);
        assert_eq!(k("[", None, CTRL), vec![0x1b]);
        assert_eq!(k("\\", None, CTRL), vec![0x1c]);
        assert_eq!(k("space", None, CTRL), vec![0]);
        assert_eq!(k("/", None, CTRL), vec![0x1f]);
        assert_eq!(k("backspace", None, CTRL), vec![8]);
    }

    #[test]
    fn alt_combinations() {
        assert_eq!(k("x", Some("x"), ALT), b"\x1bx");
        assert_eq!(k("x", None, ALT), b"\x1bx");
        assert_eq!(k("enter", None, ALT), b"\x1b\r");
        let ctrl_alt = Mods {
            ctrl: true,
            alt: true,
            shift: false,
        };
        assert_eq!(k("b", None, ctrl_alt), vec![0x1b, 2]);
    }

    #[test]
    fn alt_and_shift_combinations() {
        let alt_shift = Mods {
            ctrl: false,
            alt: true,
            shift: true,
        };
        // The ESC prefix of Alt must not be lost on Shift+Tab (Alacritty and xterm send ESC ESC [ Z).
        assert_eq!(k("tab", None, alt_shift), b"\x1b\x1b[Z");
        assert_eq!(k("tab", None, ALT), b"\x1b\t");
        assert_eq!(k("tab", None, SHIFT), b"\x1b[Z");
        assert_eq!(k("a", Some("A"), alt_shift), b"\x1bA");
        assert_eq!(k("enter", None, alt_shift), b"\x1b\r");
        assert_eq!(k("backspace", None, alt_shift), b"\x1b\x7f");
        assert_eq!(k("left", None, alt_shift), b"\x1b[1;4D");
        assert_eq!(k("f5", None, alt_shift), b"\x1b[15;4~");
        let all = Mods {
            ctrl: true,
            alt: true,
            shift: true,
        };
        assert_eq!(k("up", None, all), b"\x1b[1;8A");
        assert_eq!(k("1", Some("!"), alt_shift), b"\x1b!");
    }

    #[test]
    fn keypad_operators_follow_the_keypad_mode() {
        let numeric = |key: &str| key_to_bytes(key, None, NONE, false, false).unwrap();
        let application = |key: &str| key_to_bytes(key, None, NONE, false, true).unwrap();
        for (key, typed, app) in [
            ("add", "+", "\x1bOk"),
            ("subtract", "-", "\x1bOm"),
            ("multiply", "*", "\x1bOj"),
            ("divide", "/", "\x1bOo"),
            ("decimal", ".", "\x1bOn"),
            ("separator", ",", "\x1bOl"),
            ("equal", "=", "\x1bOX"),
        ] {
            assert_eq!(
                numeric(key),
                typed.as_bytes(),
                "{key} in numeric mode types the character"
            );
            assert_eq!(
                application(key),
                app.as_bytes(),
                "{key} in application mode"
            );
        }
        // The text the platform reports wins in numeric mode.
        assert_eq!(
            key_to_bytes("add", Some("+"), NONE, false, false).unwrap(),
            b"+"
        );
        // With a modifier: ESC O <param> <final>.
        assert_eq!(
            key_to_bytes("add", None, CTRL, false, true).unwrap(),
            b"\x1bO5k"
        );
        // Alt in numeric mode prefixes ESC.
        assert_eq!(
            key_to_bytes("add", None, ALT, false, false).unwrap(),
            b"\x1b+"
        );
        // Ordinary keys do not change with the keypad mode.
        assert_eq!(
            key_to_bytes("a", Some("a"), NONE, false, true).unwrap(),
            b"a"
        );
        assert_eq!(
            key_to_bytes("5", Some("5"), NONE, false, true).unwrap(),
            b"5"
        );
    }

    #[test]
    fn modifier_keys_produce_nothing() {
        assert!(key_to_bytes("shift", None, SHIFT, false, false).is_none());
        assert!(key_to_bytes("control", None, CTRL, false, false).is_none());
        assert!(key_to_bytes("capslock", None, NONE, false, false).is_none());
    }
}
