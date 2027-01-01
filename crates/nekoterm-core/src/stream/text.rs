//! Text from outside (device names, remote prompts) made safe to show on one line.
//!
//! The hidden-character rule is the one the SSH prompter's `Untrusted` type uses (bidi
//! embedding/override/isolate controls, zero-width characters, BOM, line and paragraph
//! separators, interlinear annotation and tag characters). `ssh/` is not touched from here, so
//! the rule is repeated; a test under the `ssh` feature checks that the two agree.

/// Characters that change how text is laid out or hide themselves, dropped from untrusted text.
pub fn is_hidden_char(c: char) -> bool {
    matches!(c,
        '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}'
        | '\u{2028}' | '\u{2029}' | '\u{061C}' | '\u{180E}' | '\u{FFF9}'..='\u{FFFB}' | '\u{E0000}'..='\u{E007F}'
        // Soft hyphen, combining grapheme joiner and the Hangul fillers: invisible, or blank.
        | '\u{00AD}' | '\u{034F}' | '\u{115F}' | '\u{1160}' | '\u{3164}' | '\u{FFA0}')
}

/// One line of untrusted text: whitespace controls become spaces, other control and hidden
/// characters are removed, at most `max_chars` characters (then an ellipsis), trimmed.
pub fn clean_line(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut n = 0;
    for c in raw.chars() {
        let c = if c == '\n' || c == '\r' || c == '\t' {
            ' '
        } else {
            c
        };
        if c.is_control() || is_hidden_char(c) {
            continue;
        }
        if n >= max_chars {
            out.push('\u{2026}');
            break;
        }
        out.push(c);
        n += 1;
    }
    out.trim().to_string()
}

/// Strip terminal escape sequences (CSI, OSC, DCS/SOS/PM/APC, 2-byte/nF ESC), C0/C1 controls
/// (preserving `\n` and `\t`, normalizing `\r\n` to `\n`), and BiDi / invisible formatting
/// characters so untrusted terminal or SSH output is safe for display, diffing, and exports.
pub fn strip_ansi_and_sanitize(raw: &str) -> String {
    #[derive(Clone, Copy)]
    enum State {
        Normal,
        Esc,
        EscInterm,
        Csi,
        Osc,
        OscEsc,
        StringSeq,
        StringSeqEsc,
    }

    let mut out = String::with_capacity(raw.len());
    let mut state = State::Normal;
    let mut chars = raw.chars().peekable();

    while let Some(c) = chars.next() {
        match state {
            State::Normal => match c {
                '\x1b' => state = State::Esc,
                '\u{009b}' => state = State::Csi,
                '\u{009d}' => state = State::Osc,
                '\u{0090}' | '\u{0098}' | '\u{009e}' | '\u{009f}' => state = State::StringSeq,
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        let _ = chars.next();
                        out.push('\n');
                    }
                }
                '\n' | '\t' => out.push(c),
                _ if c.is_control() || is_hidden_char(c) => {}
                _ => out.push(c),
            },
            State::Esc => match c {
                '[' => state = State::Csi,
                ']' => state = State::Osc,
                'P' | 'X' | '^' | '_' => state = State::StringSeq,
                '\x20'..='\x2f' => state = State::EscInterm,
                '\x30'..='\x7e' => state = State::Normal,
                '\x1b' => state = State::Esc,
                _ => state = State::Normal,
            },
            State::EscInterm => match c {
                '\x20'..='\x2f' => {}
                '\x30'..='\x7e' => state = State::Normal,
                '\x1b' => state = State::Esc,
                _ => state = State::Normal,
            },
            State::Csi => match c {
                '\x40'..='\x7e' => state = State::Normal,
                '\x1b' => state = State::Esc,
                _ => {}
            },
            State::Osc => match c {
                '\x07' | '\u{009c}' => state = State::Normal,
                '\x1b' => state = State::OscEsc,
                _ => {}
            },
            State::OscEsc => match c {
                '\\' => state = State::Normal,
                '\x1b' => state = State::OscEsc,
                _ => state = State::Osc,
            },
            State::StringSeq => match c {
                '\u{009c}' | '\x07' => state = State::Normal,
                '\x1b' => state = State::StringSeqEsc,
                _ => {}
            },
            State::StringSeqEsc => match c {
                '\\' => state = State::Normal,
                '\x1b' => state = State::StringSeqEsc,
                _ => state = State::StringSeq,
            },
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invisible_fillers_are_hidden_characters() {
        for c in [
            '\u{00AD}', '\u{034F}', '\u{115F}', '\u{1160}', '\u{3164}', '\u{FFA0}',
        ] {
            assert!(is_hidden_char(c), "{c:?}");
            assert_eq!(clean_line(&format!("a{c}b"), 64), "ab");
        }
    }

    /// The SSH prompter keeps its own copy of the rule (`ssh/` is not touched from here).
    #[cfg(feature = "ssh")]
    #[test]
    fn the_prompter_rule_agrees_with_this_one() {
        for n in 0..=0x10FFFFu32 {
            if let Some(c) = char::from_u32(n) {
                assert_eq!(
                    is_hidden_char(c),
                    crate::ssh::prompter::is_hidden_char(c),
                    "{n:#x}"
                );
            }
        }
    }

    #[test]
    fn controls_and_bidi_are_removed() {
        assert_eq!(
            clean_line("a\u{202e}b\x1b[31mc\nd\u{200b}", 64),
            "ab[31mc d"
        );
        assert_eq!(
            clean_line(&"x".repeat(100), 10),
            format!("{}\u{2026}", "x".repeat(10))
        );
    }

    #[cfg(feature = "ssh")]
    #[test]
    fn agrees_with_the_ssh_untrusted_type() {
        for raw in [
            "plain",
            "a\u{202e}b",
            "tab\there\nnl",
            "zero\u{200b}width\u{feff}",
            "tag\u{e0041}x",
            "\u{2028}sep\u{2029}",
            "\u{61c}x\u{180e}y",
            "ctl\x07\x1b[0mend",
        ] {
            assert_eq!(
                clean_line(raw, 80),
                crate::ssh::Untrusted::line(raw, 80).as_str(),
                "{raw:?}"
            );
        }
        for c in ('\u{0}'..='\u{ffff}').chain('\u{e0000}'..='\u{e0080}') {
            let s = format!("a{c}b");
            assert_eq!(
                clean_line(&s, 80),
                crate::ssh::Untrusted::line(&s, 80).as_str(),
                "U+{:04X}",
                c as u32
            );
        }
    }
}
