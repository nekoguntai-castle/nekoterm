//! The one sanitiser for text that did not come from NekoTerm itself (server OSC titles,
//! imported bookmark titles, error messages that embed server or file text) before it
//! enters the application's own chrome: tab strip, window title, dialogs, toasts and
//! sidebar rows.
//!
//! What it does: strips control characters and the Unicode characters that can reorder
//! or hide text (bidi embeddings, overrides and isolates, directional marks, zero-width
//! space / joiner-less invisibles, BOM), turns every kind of line break into one space,
//! collapses runs of whitespace, trims, and caps the length with an ellipsis. The result is
//! always safe to draw on one line.

/// Default cap for a title in the tab strip, window title and sidebar.
pub const TITLE_MAX: usize = 80;
/// Cap for one toast message (toasts also wrap).
pub const TOAST_MAX: usize = 400;
/// The longest headline a bottom bar or a first-run toast may have, in characters: one brief line.
/// Anything longer goes behind a Details switch or a tooltip. Pinned by unit tests next to each
/// bar's text, so it cannot grow back.
pub const BAR_HEADLINE_MAX: usize = 80;

pub fn is_hidden_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}' // soft hyphen
        | '\u{061C}' // Arabic letter mark
        | '\u{200B}' // zero width space
        | '\u{200E}' | '\u{200F}' // LRM, RLM
        | '\u{202A}'..='\u{202E}' // embeddings and overrides
        | '\u{2060}'..='\u{2064}' // word joiner, invisible operators
        | '\u{2066}'..='\u{2069}' // isolates
        | '\u{FEFF}' // BOM / zero width no-break space
        | '\u{FFF9}'..='\u{FFFB}' // interlinear annotation
    )
}

/// Sanitise `s` for one line of chrome and cap it at `max` characters (the ellipsis counts).
pub fn display_text(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max * 4 + 4));
    let mut count = 0usize;
    let mut pending_space = false;
    for c in s.chars() {
        if is_hidden_format_char(c) {
            continue;
        }
        let is_break = matches!(
            c,
            '\n' | '\r' | '\t' | '\u{0B}' | '\u{0C}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        );
        if is_break || c.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if c.is_control() {
            continue;
        }
        if pending_space {
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        out.push(c);
        count += 1;
        if count > max.saturating_mul(2).max(max + 8) {
            // Far past the cap: stop scanning (a hostile multi-megabyte title).
            break;
        }
    }
    cap(out, max)
}

fn cap(s: String, max: usize) -> String {
    if s.chars().count() <= max {
        return s;
    }
    let keep = max.saturating_sub(1);
    let mut t: String = s.chars().take(keep).collect();
    while t.ends_with(' ') {
        t.pop();
    }
    t.push('\u{2026}');
    t
}

/// A title for chrome: sanitised and capped at [`TITLE_MAX`], never empty (falls back to `fallback`).
pub fn title_text(s: &str, fallback: &str) -> String {
    let t = display_text(s, TITLE_MAX);
    if t.is_empty() {
        fallback.to_string()
    } else {
        t
    }
}

/// A tab label from a title the shell or server set: [`title_text`], minus the `MINGW64:`-style
/// environment prefix that MSYS2 shells (Git Bash) put before the working directory.
pub fn tab_title_text(s: &str, fallback: &str) -> String {
    title_text(strip_msystem_prefix(s), fallback)
}

/// `CLANGARM64:/c/Users/me` -> `/c/Users/me`. Only the known MSYS2 environment names, and only
/// when a path follows, so an ordinary title that happens to contain a colon is left alone.
fn strip_msystem_prefix(s: &str) -> &str {
    const ENVS: [&str; 7] = [
        "MINGW32",
        "MINGW64",
        "UCRT64",
        "CLANG32",
        "CLANG64",
        "CLANGARM64",
        "MSYS",
    ];
    for env in ENVS {
        if let Some(rest) = s.strip_prefix(env).and_then(|r| r.strip_prefix(':'))
            && (rest.starts_with('/') || rest.starts_with('~'))
        {
            return rest;
        }
    }
    s
}

/// Multi-line text that must stay readable (an error message) but not run off the screen:
/// control and bidi characters removed, line breaks kept as single spaces, capped.
pub fn message_text(s: &str) -> String {
    display_text(s, TOAST_MAX)
}

/// How many NekoTerm notices a tab shows at once; older ones drop off the front.
pub const NOTICES_SHOWN_MAX: usize = 20;

/// A NekoTerm notice entering a tab's notice list (every tab kind comes through here): the text is
/// sanitised like any message, a repeat of the last notice is not stacked, and the list is capped.
/// Returns the clean text (for a history or a toast), or `None` when nothing is left to show.
pub fn push_notice(list: &mut Vec<String>, text: &str) -> Option<String> {
    let n = message_text(text);
    if n.is_empty() {
        return None;
    }
    if list.last() != Some(&n) {
        list.push(n.clone());
        if list.len() > NOTICES_SHOWN_MAX {
            list.remove(0);
        }
    }
    Some(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_are_clean_capped_and_not_stacked() {
        let mut l = Vec::new();
        assert_eq!(push_notice(&mut l, "\x07\x00"), None);
        assert!(l.is_empty());
        push_notice(&mut l, "a\x07b");
        push_notice(&mut l, "a\x07b");
        assert_eq!(l, vec!["ab".to_string()], "a repeat is one notice");
        let long = "x".repeat(10_000);
        push_notice(&mut l, &long);
        assert!(l[1].chars().count() < 1000, "a long text is capped");
        for i in 0..100 {
            push_notice(&mut l, &format!("n{i}"));
        }
        assert_eq!(l.len(), NOTICES_SHOWN_MAX);
        assert_eq!(l.last().map(String::as_str), Some("n99"));
    }

    #[test]
    fn control_characters_and_escape_sequences_are_dropped() {
        assert_eq!(display_text("ok\x1b[31mred\x07\x00", 80), "ok[31mred");
        assert_eq!(display_text("a\u{9b}b\u{7f}", 80), "ab");
    }

    #[test]
    fn bidi_overrides_isolates_and_marks_are_dropped() {
        assert_eq!(display_text("evil\u{202E}gpj.exe", 80), "evilgpj.exe");
        assert_eq!(display_text("\u{2066}x\u{2069}\u{200F}y\u{200E}", 80), "xy");
        assert_eq!(display_text("a\u{200B}b\u{FEFF}c\u{2060}d", 80), "abcd");
    }

    #[test]
    fn every_line_break_becomes_one_space() {
        assert_eq!(display_text("a\nb\r\nc\u{2028}d\u{85}e", 80), "a b c d e");
        assert_eq!(display_text("  a \t\t b  \n\n ", 80), "a b");
        assert_eq!(display_text("\n\n", 80), "");
    }

    #[test]
    fn long_text_is_capped_with_an_ellipsis_counting_characters() {
        let s = "x".repeat(500);
        let t = display_text(&s, 20);
        assert_eq!(t.chars().count(), 20);
        assert!(t.ends_with('\u{2026}'));
        let cjk = "\u{6f22}".repeat(100);
        assert_eq!(display_text(&cjk, 10).chars().count(), 10);
        assert_eq!(display_text("short", 20), "short");
    }

    #[test]
    fn a_huge_title_is_cheap() {
        let s = "a".repeat(5_000_000);
        let t = display_text(&s, 80);
        assert_eq!(t.chars().count(), 80);
    }

    #[test]
    fn emoji_joiners_survive() {
        assert_eq!(
            display_text("\u{1F468}\u{200D}\u{1F469}", 10),
            "\u{1F468}\u{200D}\u{1F469}"
        );
    }

    #[test]
    fn titles_never_come_out_empty() {
        assert_eq!(title_text("\u{202E}\n", "shell"), "shell");
        assert_eq!(title_text("vim", "shell"), "vim");
    }

    #[test]
    fn messages_are_capped_at_the_toast_limit() {
        let t = message_text(&"word ".repeat(500));
        assert!(t.chars().count() <= TOAST_MAX);
        assert!(!t.contains('\n'));
    }
    #[test]
    fn a_tab_label_drops_the_msys_environment_prefix_and_nothing_else() {
        assert_eq!(
            tab_title_text("CLANGARM64:/c/Users/me", "tab"),
            "/c/Users/me"
        );
        assert_eq!(tab_title_text("MINGW64:~/src", "tab"), "~/src");
        assert_eq!(tab_title_text("MSYS:/", "tab"), "/");
        // Not a path after the name, another word, or no prefix: unchanged.
        assert_eq!(tab_title_text("MINGW64:notes", "tab"), "MINGW64:notes");
        assert_eq!(tab_title_text("vim: /etc/hosts", "tab"), "vim: /etc/hosts");
        assert_eq!(tab_title_text("user@host:/srv", "tab"), "user@host:/srv");
        assert_eq!(tab_title_text("", "tab"), "tab");
    }
}
