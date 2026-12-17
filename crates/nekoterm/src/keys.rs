//! Key press to terminal byte sequence mapping (xterm conventions and Kitty keyboard protocol).

use alacritty_terminal::term::TermMode;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
}

impl Mods {
    /// xterm / Kitty modifier parameter: 1 + shift(1) + alt(2) + ctrl(4) + super(8); 1 means none.
    fn param(self) -> u8 {
        1 + u8::from(self.shift)
            + 2 * u8::from(self.alt)
            + 4 * u8::from(self.ctrl)
            + 8 * u8::from(self.super_key)
    }

    fn any(self) -> bool {
        self.ctrl || self.alt || self.shift || self.super_key
    }

    fn any_non_shift(self) -> bool {
        self.ctrl || self.alt || self.super_key
    }
}

fn csi_u(codepoint: u32, m: Mods) -> Vec<u8> {
    if m.any() {
        format!("\x1b[{codepoint};{}u", m.param()).into_bytes()
    } else {
        format!("\x1b[{codepoint}u").into_bytes()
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
#[cfg(test)]
pub fn key_to_bytes(
    key: &str,
    key_char: Option<&str>,
    m: Mods,
    app_cursor: bool,
    app_keypad: bool,
) -> Option<Vec<u8>> {
    let mut mode = TermMode::NONE;
    mode.set(TermMode::APP_CURSOR, app_cursor);
    mode.set(TermMode::APP_KEYPAD, app_keypad);
    key_to_bytes_with_mode(key, key_char, m, mode)
}

/// The character an AltGr key press types, when the platform reported AltGr as Ctrl+Alt.
///
/// Windows reports AltGr (Right Alt, which also sends a Left Ctrl) as Ctrl+Alt for keyboard
/// layouts gpui does not know to use it (Danish, Italian, Swiss, Belgian, Brazilian, ...); the
/// key's text is then still the character the layout gives (`{` on AltGr+7, `@` on AltGr+Q), but
/// encoded as a chord it would reach the program as ESC and a control code. A Ctrl+Alt key whose
/// text is one printable character other than the key's own name (compared without case, so
/// Ctrl+Alt+Shift+A with text "A" stays a chord) is that character. `windows` is false on the
/// platforms where Ctrl+Alt is a real chord, so nothing changes there.
pub fn altgr_text<'a>(
    key: &str,
    key_char: Option<&'a str>,
    m: Mods,
    windows: bool,
) -> Option<&'a str> {
    if !windows || !(m.ctrl && m.alt) || m.super_key {
        return None;
    }
    let text = key_char?;
    let mut chars = text.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else {
        return None;
    };
    (!c.is_control() && !c.is_whitespace() && text.to_lowercase() != key.to_lowercase())
        .then_some(text)
}

/// Translate a key press using full terminal mode flags (legacy xterm plus Kitty keyboard
/// protocol when `DISAMBIGUATE_ESC_CODES` or `REPORT_ALL_KEYS_AS_ESC` is active).
pub fn key_to_bytes_with_mode(
    key: &str,
    key_char: Option<&str>,
    m: Mods,
    mode: TermMode,
) -> Option<Vec<u8>> {
    // AltGr (reported as Ctrl+Alt) types its character: text, not ESC and a control code.
    if let Some(text) = altgr_text(key, key_char, m, cfg!(windows)) {
        return Some(text.as_bytes().to_vec());
    }
    let app_cursor = mode.contains(TermMode::APP_CURSOR);
    let app_keypad = mode.contains(TermMode::APP_KEYPAD);
    let kitty =
        mode.intersects(TermMode::DISAMBIGUATE_ESC_CODES | TermMode::REPORT_ALL_KEYS_AS_ESC);
    let report_all = mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC);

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
        } else if app_cursor && !report_all {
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
    // F1-F4: SS3 P..S, CSI 1;m P..S with modifiers (Kitty encodes F3 as tilde 13 and uses
    // CSI P/Q/S instead of SS3 when REPORT_ALL_KEYS_AS_ESC is active).
    if key == "f3" && kitty {
        return Some(if m.any() {
            format!("\x1b[13;{}~", m.param()).into_bytes()
        } else if report_all {
            b"\x1b[13~".to_vec()
        } else {
            b"\x1bOR".to_vec()
        });
    }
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
        } else if kitty && report_all {
            format!("\x1b[{l}").into_bytes()
        } else {
            format!("\x1bO{l}").into_bytes()
        });
    }

    if let Some((fin, typed)) = keypad_operator(key) {
        if kitty
            && (m.any_non_shift() || (report_all && !app_keypad))
            && let Some(ch) = typed.chars().next()
        {
            return Some(csi_u(ch as u32, m));
        }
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
        "enter" => {
            if kitty && (m.any() || report_all) {
                return Some(csi_u(13, m));
            }
            return Some(alt_prefix(vec![b'\r']));
        }
        "escape" => {
            if kitty {
                return Some(csi_u(27, m));
            }
            return Some(alt_prefix(vec![0x1b]));
        }
        "tab" => {
            if kitty && (m.any() || report_all) {
                return Some(csi_u(9, m));
            }
            // Shift+Tab is CSI Z; Alt adds the ESC prefix to either form.
            return Some(alt_prefix(if m.shift {
                b"\x1b[Z".to_vec()
            } else {
                vec![b'\t']
            }));
        }
        "backspace" => {
            if kitty && (m.any() || report_all) {
                return Some(csi_u(127, m));
            }
            return Some(alt_prefix(vec![if m.ctrl { 0x08 } else { 0x7f }]));
        }
        "space" => {
            if kitty && (m.any_non_shift() || report_all) {
                return Some(csi_u(32, m));
            }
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

    if kitty && (m.any_non_shift() || report_all) {
        let mut lower = base.to_lowercase();
        let unshifted = match (lower.next(), lower.next()) {
            (Some(c), None) => c,
            _ => base,
        };
        return Some(csi_u(unshifted as u32, m));
    }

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
        super_key: false,
    };
    const CTRL: Mods = Mods {
        ctrl: true,
        alt: false,
        shift: false,
        super_key: false,
    };
    const ALT: Mods = Mods {
        ctrl: false,
        alt: true,
        shift: false,
        super_key: false,
    };
    const SHIFT: Mods = Mods {
        ctrl: false,
        alt: false,
        shift: true,
        super_key: false,
    };
    const SUPER: Mods = Mods {
        ctrl: false,
        alt: false,
        shift: false,
        super_key: true,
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
            super_key: false,
        };
        assert_eq!(k("b", None, ctrl_alt), vec![0x1b, 2]);
    }

    const CTRL_ALT: Mods = Mods {
        ctrl: true,
        alt: true,
        shift: false,
        super_key: false,
    };

    #[test]
    fn altgr_text_is_the_character_only_for_ctrl_alt_with_a_printable_other_character() {
        // German AltGr+7 and AltGr+Q as Windows delivers them on a layout it reports as Ctrl+Alt.
        assert_eq!(altgr_text("7", Some("{"), CTRL_ALT, true), Some("{"));
        assert_eq!(altgr_text("q", Some("@"), CTRL_ALT, true), Some("@"));
        assert_eq!(
            altgr_text("e", Some("\u{20ac}"), CTRL_ALT, true),
            Some("\u{20ac}")
        );
        // AltGr+Shift+A on a Polish layout.
        let with_shift = Mods {
            shift: true,
            ..CTRL_ALT
        };
        assert_eq!(
            altgr_text("a", Some("\u{104}"), with_shift, true),
            Some("\u{104}")
        );
        // A real chord: no text, the key's own text, a control character, several characters.
        assert_eq!(altgr_text("7", None, CTRL_ALT, true), None);
        assert_eq!(altgr_text("7", Some("7"), CTRL_ALT, true), None);
        assert_eq!(altgr_text("a", Some("A"), with_shift, true), None);
        assert_eq!(altgr_text("q", Some("\u{11}"), CTRL_ALT, true), None);
        assert_eq!(altgr_text("q", Some(""), CTRL_ALT, true), None);
        assert_eq!(altgr_text("q", Some("ab"), CTRL_ALT, true), None);
        assert_eq!(altgr_text("space", Some(" "), CTRL_ALT, true), None);
        // Other modifiers, or only one of Ctrl and Alt.
        assert_eq!(altgr_text("7", Some("{"), CTRL, true), None);
        assert_eq!(altgr_text("7", Some("{"), ALT, true), None);
        let with_super = Mods {
            super_key: true,
            ..CTRL_ALT
        };
        assert_eq!(altgr_text("7", Some("{"), with_super, true), None);
        // Not Windows: Ctrl+Alt is a chord.
        assert_eq!(altgr_text("7", Some("{"), CTRL_ALT, false), None);
    }

    #[cfg(windows)]
    #[test]
    fn altgr_characters_reach_the_pty_as_text_not_as_control_codes() {
        // Each row is a keystroke as gpui 0.2.2 delivers it on Windows for a layout it does not
        // list as using AltGr: Ctrl+Alt held, the key named by its unmodified character and the
        // layout's AltGr character as the text.
        for (key, text) in [
            ("7", "{"),
            ("8", "["),
            ("9", "]"),
            ("0", "}"),
            ("q", "@"),
            ("e", "\u{20ac}"),
            ("2", "@"),
            ("4", "$"),
            ("\\", "|"),
            ("\u{b4}", "~"),
        ] {
            assert_eq!(k(key, Some(text), CTRL_ALT), text.as_bytes(), "AltGr {key}");
        }
        // The Polish AltGr+Shift+letter.
        let with_shift = Mods {
            shift: true,
            ..CTRL_ALT
        };
        assert_eq!(k("a", Some("\u{104}"), with_shift), "\u{104}".as_bytes());
        // Also with the Kitty keyboard protocol on: a typed character is text.
        let kitty = TermMode::DISAMBIGUATE_ESC_CODES | TermMode::REPORT_ALL_KEYS_AS_ESC;
        assert_eq!(
            key_to_bytes_with_mode("7", Some("{"), CTRL_ALT, kitty).unwrap(),
            b"{"
        );
        // A chord without a character stays a chord (US layout, Ctrl+Alt+B).
        assert_eq!(k("b", None, CTRL_ALT), vec![0x1b, 2]);
        assert_eq!(k("b", Some("b"), CTRL_ALT), vec![0x1b, 2]);
    }

    #[cfg(not(windows))]
    #[test]
    fn ctrl_alt_with_a_character_stays_a_chord_off_windows() {
        assert_eq!(k("7", Some("{"), CTRL_ALT), vec![0x1b, 0x1f]);
    }

    #[test]
    fn alt_and_shift_combinations() {
        let alt_shift = Mods {
            ctrl: false,
            alt: true,
            shift: true,
            super_key: false,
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
            super_key: false,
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

    #[test]
    fn kitty_disambiguate_esc_codes() {
        let mode = TermMode::DISAMBIGUATE_ESC_CODES;
        let kd = |key: &str, ch: Option<&str>, m: Mods| {
            key_to_bytes_with_mode(key, ch, m, mode).expect("mapped")
        };

        // Escape is always CSI 27 u.
        assert_eq!(kd("escape", None, NONE), b"\x1b[27u");
        assert_eq!(kd("escape", None, ALT), b"\x1b[27;3u");

        // Disambiguated Ctrl combos that legacy mode collides with Tab / Enter / Esc.
        assert_eq!(kd("i", None, CTRL), b"\x1b[105;5u");
        assert_eq!(kd("m", None, CTRL), b"\x1b[109;5u");
        assert_eq!(kd("[", None, CTRL), b"\x1b[91;5u");

        // Ctrl+Shift+a uses unshifted codepoint 'a' (97) with modifier 1 + 1 + 4 = 6.
        let ctrl_shift = Mods {
            ctrl: true,
            shift: true,
            alt: false,
            super_key: false,
        };
        assert_eq!(kd("a", Some("A"), ctrl_shift), b"\x1b[97;6u");
        assert_eq!(kd("A", Some("A"), ctrl_shift), b"\x1b[97;6u");
        assert_eq!(kd("a", None, SUPER), b"\x1b[97;9u");

        // Plain printable and Shift-only text remain plain text when only DISAMBIGUATE is set.
        assert_eq!(kd("a", Some("a"), NONE), b"a");
        assert_eq!(kd("a", Some("A"), SHIFT), b"A");
        assert_eq!(kd("space", Some(" "), NONE), b" ");
        assert_eq!(kd("space", None, CTRL), b"\x1b[32;5u");

        // Enter / Tab / Backspace: unmodified stay legacy, modified become CSI u.
        assert_eq!(kd("enter", None, NONE), b"\r");
        assert_eq!(kd("enter", None, SHIFT), b"\x1b[13;2u");
        assert_eq!(kd("enter", None, CTRL), b"\x1b[13;5u");
        assert_eq!(kd("tab", None, NONE), b"\t");
        assert_eq!(kd("tab", None, SHIFT), b"\x1b[9;2u");
        assert_eq!(kd("tab", None, CTRL), b"\x1b[9;5u");
        assert_eq!(kd("backspace", None, NONE), b"\x7f");
        assert_eq!(kd("backspace", None, CTRL), b"\x1b[127;5u");
        assert_eq!(kd("backspace", None, ALT), b"\x1b[127;3u");

        // Arrows, Home/End, PageUp/PageDown, F1-F12 with modifiers.
        assert_eq!(kd("up", None, NONE), b"\x1b[A");
        assert_eq!(kd("up", None, CTRL), b"\x1b[1;5A");
        assert_eq!(kd("home", None, SHIFT), b"\x1b[1;2H");
        assert_eq!(kd("end", None, SUPER), b"\x1b[1;9F");
        assert_eq!(kd("pageup", None, CTRL), b"\x1b[5;5~");
        assert_eq!(kd("pagedown", None, ALT), b"\x1b[6;3~");
        assert_eq!(kd("f1", None, NONE), b"\x1bOP");
        assert_eq!(kd("f1", None, CTRL), b"\x1b[1;5P");
        assert_eq!(kd("f3", None, NONE), b"\x1bOR");
        assert_eq!(kd("f3", None, CTRL), b"\x1b[13;5~");
        assert_eq!(kd("f12", None, SHIFT), b"\x1b[24;2~");
        // Unicode uppercase key uses its lowercase codepoint in CSI u.
        assert_eq!(kd("É", None, CTRL), b"\x1b[233;5u");

        // Bare modifiers still return None.
        assert!(key_to_bytes_with_mode("shift", None, SHIFT, mode).is_none());
    }

    #[test]
    fn kitty_report_all_keys_encodes_unmodified_keys() {
        let mode = TermMode::DISAMBIGUATE_ESC_CODES | TermMode::REPORT_ALL_KEYS_AS_ESC;
        let ka = |key: &str, ch: Option<&str>, m: Mods| {
            key_to_bytes_with_mode(key, ch, m, mode).expect("mapped")
        };
        assert_eq!(ka("a", Some("a"), NONE), b"\x1b[97u");
        assert_eq!(ka("a", Some("A"), SHIFT), b"\x1b[97;2u");
        assert_eq!(ka("É", Some("É"), SHIFT), b"\x1b[233;2u");
        assert_eq!(ka("enter", None, NONE), b"\x1b[13u");
        assert_eq!(ka("tab", None, NONE), b"\x1b[9u");
        assert_eq!(ka("backspace", None, NONE), b"\x1b[127u");
        assert_eq!(ka("space", Some(" "), NONE), b"\x1b[32u");
        assert_eq!(ka("f1", None, NONE), b"\x1b[P");
        assert_eq!(ka("f3", None, NONE), b"\x1b[13~");
        assert_eq!(ka("f3", None, CTRL), b"\x1b[13;5~");
        // Legacy mode remains untouched when Kitty flags are 0.
        assert_eq!(
            key_to_bytes_with_mode("escape", None, NONE, TermMode::NONE).unwrap(),
            b"\x1b"
        );
        assert_eq!(
            key_to_bytes_with_mode("i", None, CTRL, TermMode::NONE).unwrap(),
            vec![9]
        );
    }
}
