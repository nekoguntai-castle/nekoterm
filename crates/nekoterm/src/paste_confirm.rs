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
    if lines(text) < 2 {
        return Plan::Send;
    }
    // Line 1 answers a password prompt and the rest would run as commands: always ask, whatever
    // the setting says, and show counts only.
    if hidden {
        return Plan::Ask { preview: false };
    }
    if setting_on {
        Plan::Ask { preview: true }
    } else {
        Plan::Send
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

/// Columns of text on one preview row; a longer line continues on the next row.
pub const ROW_COLS: usize = 76;

/// One row of the preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// Byte range in [`Preview::text`], without the line's `\n`.
    pub range: Range<usize>,
    /// A continuation of the line above (the line was longer than [`ROW_COLS`]).
    pub cont: bool,
}

impl Preview {
    /// The dim ranges that fall in `row`, relative to the start of the row.
    pub fn row_dims(&self, row: &Row) -> Vec<Range<usize>> {
        let first = self.dim.partition_point(|d| d.end <= row.range.start);
        self.dim[first..]
            .iter()
            .take_while(|d| d.start < row.range.end)
            .map(|d| {
                d.start.max(row.range.start) - row.range.start
                    ..d.end.min(row.range.end) - row.range.start
            })
            .collect()
    }
}

/// The hint shown instead of a preview when the pane is asking for a password.
pub const PASSWORD_HINT: &str =
    "This pane is asking for a password. Only the first line would answer it.";

/// After the question: of the `planned` panes, which still get the paste, and which are skipped
/// because they started asking for a password while the question was open (`was_hidden` were
/// already hidden when it was asked; `now_hidden` are hidden now).
pub fn recheck<I: Copy + PartialEq>(
    planned: &[I],
    was_hidden: &[I],
    now_hidden: &[I],
) -> (Vec<I>, Vec<I>) {
    let mut go = Vec::new();
    let mut skipped = Vec::new();
    for p in planned {
        if now_hidden.contains(p) && !was_hidden.contains(p) {
            skipped.push(*p);
        } else {
            go.push(*p);
        }
    }
    (go, skipped)
}

/// Characters that cannot be seen or look like something else: shown by code point. Covers the
/// Cc, Cf, Co, Zl and Zp categories, every non-ASCII space, the joiners, fillers and selectors
/// that draw as nothing, and the tag block.
fn is_invisible(c: char) -> bool {
    c.is_control()
        || matches!(c as u32,
            0xA0 | 0xAD | 0x34F | 0x600..=0x605 | 0x61C | 0x6DD | 0x70F | 0x8E2
            | 0x115F | 0x1160 | 0x1680 | 0x17B4 | 0x17B5 | 0x180B..=0x180F
            | 0x2000..=0x200F | 0x2028..=0x202F | 0x205F..=0x206F | 0x3000 | 0x3164
            | 0xE000..=0xF8FF | 0xFE00..=0xFE0F | 0xFEFF | 0xFFA0 | 0xFFF9..=0xFFFB
            | 0x110BD | 0x110CD | 0x13430..=0x13438 | 0x1BCA0..=0x1BCA3 | 0x1D173..=0x1D17A
            | 0xE0000..=0xE007F | 0xE0100..=0xE01EF | 0xF0000..=0xFFFFD | 0x100000..=0x10FFFD)
}

/// Split the drawn text into rows: one per line, a line longer than [`ROW_COLS`] columns continued
/// on further rows. A mark (`<U+202E>`) is never cut, and nothing is dropped.
fn split_rows(text: &str, dim: &[Range<usize>]) -> Vec<Row> {
    use unicode_width::UnicodeWidthChar;
    let mut rows = Vec::new();
    let mut ls = 0usize;
    while ls < text.len() {
        let le = text[ls..].find('\n').map_or(text.len(), |i| ls + i);
        if ls == le {
            rows.push(Row {
                range: ls..ls,
                cont: false,
            });
        }
        let mut pos = ls;
        while pos < le {
            let (mut width, mut end) = (0usize, le);
            for (i, c) in text[pos..le].char_indices() {
                let w = c.width().unwrap_or(1);
                if width + w > ROW_COLS && i > 0 {
                    end = pos + i;
                    break;
                }
                width += w;
            }
            if end < le {
                // Do not cut inside a mark.
                let k = dim.partition_point(|d| d.end <= end);
                if let Some(d) = dim.get(k)
                    && d.start < end
                {
                    end = d.end.min(le);
                }
            }
            rows.push(Row {
                range: pos..end,
                cont: pos != ls,
            });
            pos = end;
        }
        ls = le + 1;
    }
    rows
}

/// The pasted text made safe to read: every character shown, control ones as visible marks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    /// What is drawn, line breaks as `\n` (each preceded by a dim mark).
    pub text: String,
    /// Byte ranges of `text` drawn dim: the marks that stand for characters.
    pub dim: Vec<Range<usize>>,
    /// The rows the dialog draws: one per line, over-long lines continued on further rows.
    pub rows: Vec<Row>,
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
            c if is_invisible(c) => mark(&mut out, &format!("<U+{:04X}>", c as u32)),
            c => out.push(c),
        }
    }
    let rows = split_rows(&out, &dim);
    Preview {
        text: out,
        dim,
        rows,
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

    // ---- a password pane

    #[test]
    fn a_multi_line_paste_into_a_password_prompt_always_asks_with_counts_only() {
        // Line 1 answers the prompt, the rest would run as commands: ask whatever the setting says.
        assert_eq!(plan("a\nb", true, true, 1), Plan::Ask { preview: false });
        assert_eq!(plan("a\nb", true, false, 1), Plan::Ask { preview: false });
        assert_eq!(plan("a\nb", true, true, 2), Plan::Ask { preview: false });
        // A password and its newline is one line: the ordinary case goes straight through.
        assert_eq!(plan("hunter2\n", true, true, 1), Plan::Send);
        assert_eq!(plan("hunter2", true, false, 1), Plan::Send);
        assert!(PASSWORD_HINT.contains("asking for a password"));
        assert!(PASSWORD_HINT.contains("Only the first line would answer it."));
    }

    // ---- rows (the virtual list)

    fn row_text<'a>(p: &'a Preview, r: &Row) -> &'a str {
        &p.text[r.range.clone()]
    }

    #[test]
    fn every_line_is_a_row_and_long_lines_continue_on_marked_rows() {
        let long = "y".repeat(ROW_COLS * 3 + 5);
        let p = preview(&format!("short\n{long}\nlast\n"));
        let rows: Vec<(&str, bool)> = p.rows.iter().map(|r| (row_text(&p, r), r.cont)).collect();
        assert_eq!(rows[0], ("short\u{21B5}", false));
        assert!(
            !rows[1].1 && rows[2].1 && rows[3].1 && rows[4].1,
            "{rows:?}"
        );
        assert!(rows.iter().all(|(t, _)| t.chars().count() <= ROW_COLS));
        let joined: String = rows[1..5].iter().map(|(t, _)| *t).collect();
        assert_eq!(joined, format!("{long}\u{21B5}"), "nothing is cut");
        assert_eq!(rows[5], ("last\u{21B5}", false));
        assert_eq!(rows.len(), 6);
    }

    #[test]
    fn empty_lines_are_rows_and_a_trailing_break_adds_none() {
        let p = preview("a\n\nb\n");
        assert_eq!(p.rows.len(), 3);
        assert_eq!(row_text(&p, &p.rows[1]), "\u{21B5}");
        let q = preview("a\nb");
        assert_eq!(q.rows.len(), 2);
    }

    #[test]
    fn rows_never_split_a_mark_and_cover_the_whole_text() {
        // Marks like <U+202E> are 8 wide: put them across the wrap point.
        let text = format!(
            "{}\u{202e}{}\u{202e}z",
            "a".repeat(ROW_COLS - 3),
            "b".repeat(70)
        );
        let p = preview(&text);
        for r in &p.rows {
            for d in p.row_dims(r) {
                assert!(d.end <= r.range.len(), "a mark was cut by the row");
            }
        }
        let joined: String = p.rows.iter().map(|r| row_text(&p, r)).collect();
        assert_eq!(joined, p.text);
        // The marks stay whole on exactly one row.
        let marks: usize = p.rows.iter().map(|r| p.row_dims(r).len()).sum();
        assert_eq!(marks, p.dim.len());
    }

    #[test]
    fn row_dims_are_relative_to_their_row() {
        let p = preview("ab\tcd\nx\u{1b}y");
        let r0 = &p.rows[0];
        let d = p.row_dims(r0);
        assert_eq!(d.len(), 2, "the tab and the line break");
        assert_eq!(&row_text(&p, r0)[d[0].clone()], "\u{2192}");
        let r1 = &p.rows[1];
        let d1 = p.row_dims(r1);
        assert_eq!(&row_text(&p, r1)[d1[0].clone()], "\u{241B}");
    }

    #[test]
    fn a_huge_paste_builds_in_bounded_time_and_keeps_every_line() {
        // About 12 MB: 60,000 lines of 200 bytes, some control characters in them.
        let line = format!("{}\x1b[0m\t{}", "x".repeat(100), "z".repeat(90));
        let text: String = (0..60_000).map(|i| format!("{i:06} {line}\n")).collect();
        assert!(text.len() > 12_000_000);
        let t = std::time::Instant::now();
        let p = preview(&text);
        let took = t.elapsed();
        assert!(took < std::time::Duration::from_secs(10), "took {took:?}");
        assert_eq!(p.lines, 60_000);
        // Each line is about 200 columns: three rows.
        assert!(p.rows.len() >= 60_000 * 2 && p.rows.len() <= 60_000 * 4);
        assert!(
            p.rows
                .iter()
                .any(|r| !r.cont && row_text(&p, r).starts_with("059999 "))
        );
        assert!(row_text(&p, p.rows.last().unwrap()).ends_with("\u{21B5}"));
        assert!(row_text(&p, &p.rows[0]).starts_with("000000 "));
    }

    // ---- invisible characters

    fn marked(c: char) -> bool {
        let p = preview(&format!("a{c}b"));
        let code = format!("<U+{:04X}>", c as u32);
        p.text == format!("a{code}b") && p.dim.len() == 1 && slice(&p, &p.dim[0]) == code
    }

    #[test]
    fn joiners_fillers_selectors_tags_and_spaces_are_marked() {
        for (name, chars) in [
            ("ZWNJ and ZWJ", vec!['\u{200c}', '\u{200d}']),
            ("combining grapheme joiner", vec!['\u{34f}']),
            (
                "Hangul fillers",
                vec!['\u{115f}', '\u{1160}', '\u{3164}', '\u{ffa0}'],
            ),
            ("Mongolian vowel separator", vec!['\u{180e}']),
            ("unassigned U+2065", vec!['\u{2065}']),
            (
                "variation selectors",
                vec!['\u{fe00}', '\u{fe0f}', '\u{e0100}', '\u{e01ef}'],
            ),
            (
                "tag block",
                vec!['\u{e0000}', '\u{e0001}', '\u{e0041}', '\u{e007f}'],
            ),
            (
                "non-ASCII spaces",
                vec![
                    '\u{a0}', '\u{1680}', '\u{2000}', '\u{2005}', '\u{200a}', '\u{202f}',
                    '\u{205f}', '\u{3000}',
                ],
            ),
            (
                "format characters (Cf)",
                vec![
                    '\u{ad}',
                    '\u{600}',
                    '\u{6dd}',
                    '\u{feff}',
                    '\u{fff9}',
                    '\u{1d173}',
                ],
            ),
            (
                "private use (Co)",
                vec!['\u{e000}', '\u{f8ff}', '\u{f0000}', '\u{10fffd}'],
            ),
            (
                "line and paragraph separators (Zl, Zp)",
                vec!['\u{2028}', '\u{2029}'],
            ),
            ("C1 controls (Cc)", vec!['\u{80}', '\u{85}', '\u{9f}']),
        ] {
            for c in chars {
                assert!(marked(c), "{name}: U+{:04X} was not marked", c as u32);
            }
        }
    }

    #[test]
    fn ordinary_text_is_not_marked() {
        let p = preview("plain text, caf\u{e9}, \u{65e5}\u{672c}\u{8a9e}, \u{1f600}, \u{410}");
        assert!(p.dim.is_empty(), "{:?}", p.dim);
        assert_eq!(
            p.text,
            "plain text, caf\u{e9}, \u{65e5}\u{672c}\u{8a9e}, \u{1f600}, \u{410}"
        );
    }

    // ---- the state at confirm

    #[test]
    fn a_pane_that_started_asking_for_a_password_is_skipped() {
        // Panes 1..3 were asked about; 2 started asking for a password while the question was open.
        let (go, skipped) = recheck(&[1, 2, 3], &[], &[2]);
        assert_eq!(go, vec![1, 3]);
        assert_eq!(skipped, vec![2]);
        // A pane that was already hidden when asked is still pasted into: the user was told.
        let (go, skipped) = recheck(&[1, 2], &[2], &[2]);
        assert_eq!(go, vec![1, 2]);
        assert!(skipped.is_empty());
        // Nothing changed.
        let (go, skipped) = recheck(&[1, 2], &[], &[]);
        assert_eq!(go, vec![1, 2]);
        assert!(skipped.is_empty());
    }
}
