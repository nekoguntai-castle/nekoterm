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

/// Most combining marks kept in a row on one base character; further ones are written out. A
/// run of thousands of them piles up into a smear that covers the lines around it ("zalgo").
pub const MAX_MARK_RUN: usize = 3;

fn is_unsafe(c: char) -> bool {
    c.is_control() || crate::stream::text::is_hidden_char(c)
}

/// A combining mark (the blocks that stack above or below the letter before them).
fn is_combining(c: char) -> bool {
    matches!(c,
        '\u{0300}'..='\u{036F}' | '\u{0483}'..='\u{0489}' | '\u{0591}'..='\u{05BD}'
        | '\u{0610}'..='\u{061A}' | '\u{064B}'..='\u{065F}' | '\u{1AB0}'..='\u{1AFF}'
        | '\u{1DC0}'..='\u{1DFF}' | '\u{20D0}'..='\u{20FF}' | '\u{FE20}'..='\u{FE2F}')
}

/// Counts the marks in a row; says when one is over [`MAX_MARK_RUN`].
#[derive(Default)]
struct MarkRun(usize);

impl MarkRun {
    fn too_many(&mut self, c: char) -> bool {
        if is_combining(c) {
            self.0 += 1;
            self.0 > MAX_MARK_RUN
        } else {
            self.0 = 0;
            false
        }
    }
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
    let mut marks = MarkRun::default();
    for c in s.chars().take(SCAN_MAX) {
        let mut piece = String::new();
        let many = marks.too_many(c);
        if matches!(c, '\n' | '\r' | '\t') {
            piece.push(' ');
        } else if is_unsafe(c) || many {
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
    let mut marks = MarkRun::default();
    while let Some(c) = it.next() {
        let mut piece = String::new();
        let many = marks.too_many(c);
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
            c if is_unsafe(c) || many => written_out(c, &mut piece),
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
    fn invisible_and_blank_characters_are_written_out() {
        for c in [
            '\u{00AD}', '\u{034F}', '\u{115F}', '\u{1160}', '\u{3164}', '\u{FFA0}',
        ] {
            let n = notes(&format!("a{c}b"));
            let t = title(&format!("a{c}b"), 80);
            for out in [n, t] {
                assert!(!out.contains(c), "{c:?} shown raw");
                assert!(
                    out.contains(&format!("\\u{{{:x}}}", c as u32)),
                    "{c:?}: {out}"
                );
            }
        }
    }

    #[test]
    fn runs_of_combining_marks_are_bounded() {
        let zalgo = format!("e{}x", "\u{0301}".repeat(500));
        for out in [notes(&zalgo), title(&zalgo, 80)] {
            // Three marks stay, the rest is written out, and the next letter still follows.
            assert!(
                out.starts_with("e\u{0301}\u{0301}\u{0301}\\u{301}"),
                "{out}"
            );
            assert_eq!(
                out.chars().filter(|c| *c == '\u{0301}').count(),
                MAX_MARK_RUN
            );
        }
        // A mark after each of many letters is fine: it is the run that is bounded.
        let ok = "e\u{0301}".repeat(50);
        assert_eq!(notes(&ok), ok);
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
