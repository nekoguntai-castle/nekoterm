//! The question before a multi-line paste: when it is asked, what the preview shows, and the
//! setting that turns it off. Pure decisions and text here; the dialog is `paste_dialog.rs`.
//!
//! One funnel: every user paste (Ctrl+Shift+V, Shift+Insert, the right-click Paste, the menu)
//! reaches `Root::paste_in`, which asks [`plan`]. Quick commands and other programmatic sends
//! call `TerminalView::paste_text` directly and never come here.

use nekoterm_store::settings::AppSettings;
use std::ops::Range;

/// Stored under the generic `ui.*` settings keys: absent means on.
pub const KEY: &str = "ui.paste_confirm";

/// Is the question on for a multi-line paste into one pane? (Absent or unreadable: on.)
pub fn enabled(s: &AppSettings) -> bool {
    s.extra.get(KEY).and_then(|v| v.as_bool()).unwrap_or(true)
}

/// Turn the question on (the key is removed: absent means on) or off (stored as `false`).
pub fn set_enabled(s: &mut AppSettings, on: bool) {
    if on {
        s.extra.remove(KEY);
    } else {
        s.extra.insert(KEY.to_string(), false.into());
    }
}

/// What to do with a paste.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    /// Straight through.
    Send,
    /// Ask first. `preview` is false when the text is a secret (a hidden prompt): then the dialog
    /// shows only the counts.
    Ask { preview: bool },
}

/// Is `c` a line break in pasted text (`\r\n` counts once, see [`lines`])?
fn is_break(c: char) -> bool {
    c == '\n' || c == '\r'
}

/// Number of lines a paste has (at least one): a trailing line break does not start another, and
/// `\r\n` is one break.
pub fn lines(text: &str) -> usize {
    let mut n = 0usize;
    let mut open = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if is_break(c) {
            if c == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            n += 1;
            open = false;
        } else {
            open = true;
        }
    }
    (n + usize::from(open)).max(1)
}

/// Decide for `text` going to `receivers` panes. `setting_on` is [`enabled`].
///
/// Several receivers (a broadcast): the old question stays, for any line break, a trailing one
/// included, whatever the setting. One receiver: two or more lines, when the setting is on. A
/// secret (`hidden`) is never shown, so it is never asked about for one pane.
pub fn plan(text: &str, hidden: bool, setting_on: bool, receivers: usize) -> Plan {
    if receivers > 1 {
        return if crate::ui::broadcast::paste_needs_question(text, receivers) {
            Plan::Ask { preview: !hidden }
        } else {
            Plan::Send
        };
    }
    if hidden || !setting_on || lines(text) < 2 {
        Plan::Send
    } else {
        Plan::Ask { preview: true }
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The dialog title.
pub fn title(lines: usize, panes: usize) -> String {
    let l = plural(lines, "line", "lines");
    if panes > 1 {
        format!("Paste {l} into {panes} panes?")
    } else {
        format!("Paste {l}?")
    }
}

/// The sentence above the preview.
pub fn question(lines: usize, bytes: usize, panes: usize) -> String {
    let what = format!("{} ({})", plural(lines, "line", "lines"), size_text(bytes));
    if panes > 1 {
        format!(
            "Paste {what} into {panes} panes? Each is sent to every one of them, and a line break runs it."
        )
    } else {
        format!("Paste {what}? A line break runs a line, so read it first.")
    }
}

/// "812 bytes", "3.4 KB", "1.2 MB".
pub fn size_text(bytes: usize) -> String {
    const KB: f64 = 1024.0;
    if bytes < 1024 {
        return plural(bytes, "byte", "bytes");
    }
    let b = bytes as f64;
    if b < KB * KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{:.1} MB", b / (KB * KB))
    }
}

/// The pasted text made safe to read: every character shown, control ones as visible marks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    /// What is drawn, line breaks as `\n` (each preceded by a dim mark).
    pub text: String,
    /// Byte ranges of `text` drawn dim: the marks that stand for characters.
    pub dim: Vec<Range<usize>>,
    pub lines: usize,
    pub bytes: usize,
}

/// Build the preview of the WHOLE text: nothing is cut (the dialog scrolls). The text is
/// untrusted: control characters, hidden and direction-changing characters never reach the screen
/// as themselves.
pub fn preview(text: &str) -> Preview {
    let mut out = String::with_capacity(text.len() + text.len() / 8);
    let mut dim: Vec<Range<usize>> = Vec::new();
    let mut mark = |out: &mut String, s: &str| {
        let start = out.len();
        out.push_str(s);
        dim.push(start..out.len());
    };
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' | '\n' => {
                if c == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                mark(&mut out, "\u{21B5}");
                out.push('\n');
            }
            '\t' => mark(&mut out, "\u{2192}"),
            '\u{7f}' => mark(&mut out, "\u{2421}"),
            '\0'..='\u{1f}' => {
                // The Unicode control pictures sit at U+2400 + the code.
                let pic = char::from_u32(0x2400 + c as u32).unwrap_or('\u{FFFD}');
                mark(&mut out, &pic.to_string());
            }
            '\u{80}'..='\u{9f}' | '\u{2028}' | '\u{2029}' => {
                mark(&mut out, &format!("<U+{:04X}>", c as u32))
            }
            c if crate::ui::display::is_hidden_format_char(c) => {
                mark(&mut out, &format!("<U+{:04X}>", c as u32))
            }
            c => out.push(c),
        }
    }
    Preview {
        text: out,
        dim,
        lines: lines(text),
        bytes: text.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn slice<'a>(p: &'a Preview, r: &Range<usize>) -> &'a str {
        &p.text[r.clone()]
    }

    #[test]
    fn one_line_goes_straight_through() {
        assert_eq!(plan("ls -la", false, true, 1), Plan::Send);
        // A trailing newline is still one line.
        assert_eq!(plan("ls -la\n", false, true, 1), Plan::Send);
        assert_eq!(plan("ls -la\r\n", false, true, 1), Plan::Send);
        assert_eq!(plan("", false, true, 1), Plan::Send);
    }

    #[test]
    fn two_or_more_lines_ask_when_the_setting_is_on() {
        assert_eq!(plan("a\nb", false, true, 1), Plan::Ask { preview: true });
        assert_eq!(
            plan("a\r\nb\r\n", false, true, 1),
            Plan::Ask { preview: true }
        );
        assert_eq!(plan("a\rb", false, true, 1), Plan::Ask { preview: true });
        assert_eq!(plan("a\n\nb", false, true, 1), Plan::Ask { preview: true });
    }

    #[test]
    fn the_setting_off_pastes_multi_line_text_without_asking() {
        assert_eq!(plan("a\nb\nc", false, false, 1), Plan::Send);
    }

    #[test]
    fn a_broadcast_asks_once_even_with_the_setting_off() {
        // The old question stays: any line break to several panes, a trailing one included.
        assert_eq!(plan("a\nb", false, false, 3), Plan::Ask { preview: true });
        assert_eq!(plan("ONE\n", false, false, 3), Plan::Ask { preview: true });
        assert_eq!(plan("a\nb", false, true, 3), Plan::Ask { preview: true });
        // No line break: no question.
        assert_eq!(plan("ls", false, true, 3), Plan::Send);
    }

    #[test]
    fn a_secret_is_never_previewed() {
        assert_eq!(plan("a\nb", true, true, 1), Plan::Send);
        assert_eq!(plan("a\nb", true, true, 2), Plan::Ask { preview: false });
    }

    #[test]
    fn the_title_says_how_many_lines() {
        assert_eq!(title(12, 1), "Paste 12 lines?");
        assert_eq!(title(2, 1), "Paste 2 lines?");
        assert_eq!(title(1, 3), "Paste 1 line into 3 panes?");
        assert_eq!(title(12, 3), "Paste 12 lines into 3 panes?");
    }

    #[test]
    fn the_question_names_lines_size_and_panes() {
        let q = question(12, 3481, 1);
        assert!(q.contains("12 lines") && q.contains("3.4 KB"), "{q}");
        let q = question(2, 10, 3);
        assert!(q.contains("3 panes") && q.contains("10 bytes"), "{q}");
    }

    #[test]
    fn sizes_read_plainly() {
        assert_eq!(size_text(0), "0 bytes");
        assert_eq!(size_text(1), "1 byte");
        assert_eq!(size_text(1023), "1023 bytes");
        assert_eq!(size_text(1024), "1.0 KB");
        assert_eq!(size_text(3481), "3.4 KB");
        assert_eq!(size_text(5 * 1024 * 1024 + 1024 * 200), "5.2 MB");
    }

    #[test]
    fn the_preview_counts_lines_and_bytes() {
        let p = preview("one\ntwo\r\nthree\n");
        assert_eq!(p.lines, 3);
        assert_eq!(p.bytes, 15);
        assert_eq!(preview("h\u{e9}llo\nx").bytes, "h\u{e9}llo\nx".len());
        assert_eq!(preview("a").lines, 1);
    }

    #[test]
    fn the_preview_keeps_every_line_whole() {
        let long = "x".repeat(300);
        let text: String = (0..5000).map(|i| format!("line {i} {long}\n")).collect();
        let p = preview(&text);
        assert_eq!(p.lines, 5000);
        for i in [0usize, 1, 2499, 4999] {
            assert!(p.text.contains(&format!("line {i} {long}")), "{i}");
        }
        assert_eq!(p.text.matches('\n').count(), 5000);
    }

    #[test]
    fn line_breaks_are_marked_and_end_the_line() {
        let p = preview("a\r\nb\rc\n");
        assert_eq!(p.text, "a\u{21B5}\nb\u{21B5}\nc\u{21B5}\n");
        assert_eq!(p.dim.len(), 3);
        assert!(p.dim.iter().all(|r| slice(&p, r) == "\u{21B5}"));
    }

    #[test]
    fn control_characters_are_visible_and_dim() {
        let p = preview("a\x1b[31mred\x07\x00\x7f\ttab\nz");
        assert!(
            !p.text.chars().any(|c| c.is_control() && c != '\n'),
            "{:?}",
            p.text
        );
        assert!(p.text.contains('\u{241B}'), "ESC shown as the symbol");
        assert!(p.text.contains('\u{2407}'), "BEL");
        assert!(p.text.contains('\u{2400}'), "NUL");
        assert!(p.text.contains('\u{2421}'), "DEL");
        assert!(
            p.text.contains("\u{2192}tab"),
            "tab as an arrow: {:?}",
            p.text
        );
        let shown: Vec<&str> = p.dim.iter().map(|r| slice(&p, r)).collect();
        for mark in [
            "\u{241B}", "\u{2407}", "\u{2400}", "\u{2421}", "\u{2192}", "\u{21B5}",
        ] {
            assert!(shown.contains(&mark), "{mark} is dim: {shown:?}");
        }
        // The ordinary text is not dim.
        assert!(!shown.iter().any(|s| s.contains("red")));
    }

    #[test]
    fn hidden_and_c1_characters_are_shown_by_code_point() {
        let p = preview("a\u{202e}b\u{9b}c\u{200b}d");
        assert!(p.text.contains("<U+202E>"), "{:?}", p.text);
        assert!(p.text.contains("<U+009B>"), "{:?}", p.text);
        assert!(p.text.contains("<U+200B>"), "{:?}", p.text);
        assert!(!p.text.contains('\u{202e}') && !p.text.contains('\u{9b}'));
        assert!(p.dim.iter().any(|r| slice(&p, r) == "<U+202E>"));
    }

    #[test]
    fn dim_ranges_are_valid_char_boundaries_in_order() {
        let p = preview("\u{e9}\x1b\u{fc}\t\n\u{2192}\u{202e}x\r\n");
        let mut end = 0;
        for r in &p.dim {
            assert!(r.start >= end && r.end > r.start);
            assert!(p.text.is_char_boundary(r.start) && p.text.is_char_boundary(r.end));
            end = r.end;
        }
    }

    #[test]
    fn the_setting_is_on_unless_turned_off() {
        let mut s = AppSettings::default();
        assert!(enabled(&s));
        s.extra.insert(KEY.into(), json!(false));
        assert!(!enabled(&s));
        s.extra.insert(KEY.into(), json!(true));
        assert!(enabled(&s));
        s.extra.insert(KEY.into(), json!("x"));
        assert!(enabled(&s), "an unreadable value means the default");
    }

    #[test]
    fn set_enabled_stores_false_and_removes_the_key_for_on() {
        let mut s = AppSettings::default();
        set_enabled(&mut s, false);
        assert_eq!(s.extra.get(KEY), Some(&json!(false)));
        assert!(!enabled(&s));
        set_enabled(&mut s, true);
        assert!(!s.extra.contains_key(KEY));
        assert!(enabled(&s));
    }
}
