//! Text the server supplied (a release name, its notes) is untrusted: it is bounded, and
//! control, bidi and invisible characters are written out (`\u{202e}`) instead of drawn, so it
//! can neither hide or reorder what is shown nor carry a terminal sequence. It is only ever shown
//! as plain text: never as markup, never as a link.

/// Longest release title kept, in characters.
pub const TITLE_MAX: usize = 80;
/// Longest release notes kept, in characters (after writing characters out).
pub const NOTES_MAX: usize = 8_000;
/// Most lines of notes kept.
pub const NOTES_MAX_LINES: usize = 200;
/// How much of the input is looked at at all, in characters: a hostile megabyte is cut here.
const SCAN_MAX: usize = 24_000;

fn is_unsafe(c: char) -> bool {
    c.is_control() || crate::stream::text::is_hidden_char(c)
}

/// `c` written as text (`\u{202e}`, `\0`, `\u{1b}`).
fn written_out(c: char, out: &mut String) {
    out.extend(c.escape_default());
}

/// One line for a title: line breaks and tabs become spaces, other unsafe characters are written
/// out, at most `max` characters (an ellipsis marks a cut).
pub fn title(s: &str, max: usize) -> String {
    let mut out = String::new();
    let mut n = 0usize;
    let mut cut = false;
    for c in s.chars().take(SCAN_MAX) {
        let mut piece = String::new();
        if matches!(c, '\n' | '\r' | '\t') {
            piece.push(' ');
        } else if is_unsafe(c) {
            written_out(c, &mut piece);
        } else {
            piece.push(c);
        }
        let len = piece.chars().count();
        if n + len > max {
            cut = true;
            break;
        }
        out.push_str(&piece);
        n += len;
    }
    if !cut && s.chars().nth(SCAN_MAX).is_some() {
        cut = true;
    }
    let mut out = out.trim().to_string();
    if cut {
        out.push('\u{2026}');
    }
    out
}

/// Multi-line plain text for the notes: `\n` and `\r\n` end a line, a tab is four spaces, every
/// other control, bidi or invisible character is written out. At most [`NOTES_MAX`] characters
/// and [`NOTES_MAX_LINES`] lines; a cut ends with a visible line saying so.
pub fn notes(s: &str) -> String {
    let mut out = String::new();
    let mut chars = 0usize;
    let mut lines = 1usize;
    let mut cut = false;
    let mut it = s.chars().take(SCAN_MAX).peekable();
    while let Some(c) = it.next() {
        let mut piece = String::new();
        match c {
            '\r' if it.peek() == Some(&'\n') => continue,
            '\n' | '\r' => {
                if lines >= NOTES_MAX_LINES {
                    cut = true;
                    break;
                }
                lines += 1;
                piece.push('\n');
            }
            '\t' => piece.push_str("    "),
            c if is_unsafe(c) => written_out(c, &mut piece),
            c => piece.push(c),
        }
        let len = piece.chars().count();
        if chars + len > NOTES_MAX {
            cut = true;
            break;
        }
        out.push_str(&piece);
        chars += len;
    }
    if !cut && s.chars().nth(SCAN_MAX).is_some() {
        cut = true;
    }
    let mut out = out.trim_end().to_string();
    if cut {
        out.push_str("\n[The rest of the notes is not shown.]");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_and_bidi_are_written_out() {
        let t = notes("a\u{1b}[31mred\u{202e}txt\u{200b}\u{7}\0b");
        assert!(!t.chars().any(|c| c.is_control() && c != '\n'));
        assert!(!t.contains('\u{202e}') && !t.contains('\u{200b}'));
        assert!(t.contains("\\u{1b}") && t.contains("\\u{202e}") && t.contains("\\u{200b}"));
        assert!(t.contains("\\u{7}") && t.contains("\\u{0}"));
    }

    #[test]
    fn lines_survive_and_are_bounded() {
        assert_eq!(notes("one\r\ntwo\rthree\nfour"), "one\ntwo\nthree\nfour");
        let many = "x\n".repeat(10_000);
        let t = notes(&many);
        assert!(t.lines().count() <= NOTES_MAX_LINES + 1);
        assert!(t.ends_with("[The rest of the notes is not shown.]"));
    }

    #[test]
    fn a_megabyte_is_cut() {
        let t = notes(&"\u{202e}".repeat(1_000_000));
        assert!(t.chars().count() <= NOTES_MAX + 40);
        let t = notes(&"a".repeat(1_000_000));
        assert!(t.chars().count() <= NOTES_MAX + 40);
        assert!(t.contains("not shown"));
    }

    #[test]
    fn titles_are_one_bounded_line() {
        assert_eq!(title("A\nB\tC", 80), "A B C");
        let t = title(&"z".repeat(500), 80);
        assert_eq!(t.chars().count(), 81);
        assert!(t.ends_with('\u{2026}'));
        assert!(title("x\u{202e}y", 80).contains("\\u{202e}"));
    }
}
