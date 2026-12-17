//! "Save output as text": the file name suggested for the save dialog and the messages of the
//! two output actions (clear scrollback, save as text).

use nekoterm_term_core::output::Cleared;

/// The longest tab title kept in a suggested file name.
const TITLE_CHARS: usize = 60;

/// Names Windows will not make a file of (with or without an extension).
const RESERVED: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// `title` made safe as one file name part on every OS: no path separators or characters Windows
/// refuses, no control characters, no trailing dots or spaces, not a reserved device name, not
/// too long. Empty titles become "terminal".
pub fn safe_part(title: &str) -> String {
    let mut s: String = title
        .chars()
        .map(|c| {
            if c.is_control() || "<>:\"/\\|?*".contains(c) {
                '-'
            } else {
                c
            }
        })
        .take(TITLE_CHARS)
        .collect();
    s = s.trim_matches([' ', '.', '-']).to_string();
    if s.is_empty() {
        return "terminal".into();
    }
    let stem = s
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_lowercase();
    if RESERVED.contains(&stem.as_str()) {
        s.insert(0, '_');
    }
    s
}

/// The name the save dialog starts with: the tab title and the date.
pub fn suggested_name(title: &str, year: i64, month: u32, day: u32) -> String {
    format!("{}-{year:04}{month:02}{day:02}.txt", safe_part(title))
}

/// The one-line toast for a finished clear.
pub fn cleared_message(out: Cleared, tmux: bool) -> Option<&'static str> {
    match (out, tmux) {
        (Cleared::Lines(_), false) => Some("Scrollback cleared."),
        (Cleared::Lines(_), true) => Some("Scrollback cleared here. tmux keeps its own copy."),
        (Cleared::Nothing, _) => Some("There is no scrollback to clear."),
        (Cleared::AltScreen, _) => {
            Some("A full-screen program is showing. Close it, then clear the scrollback.")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_name_is_the_title_and_the_date() {
        assert_eq!(
            suggested_name("build box", 2026, 12, 7),
            "build box-20261207.txt"
        );
    }

    #[test]
    fn windows_characters_and_device_names_are_made_safe() {
        assert_eq!(safe_part("root@host: ~/a\\b|c?*"), "root@host- ~-a-b-c");
        assert_eq!(safe_part("CON"), "_CON");
        assert_eq!(safe_part("nul.txt"), "_nul.txt");
        assert_eq!(safe_part("nul .x"), "_nul .x");
        assert_eq!(safe_part("..."), "terminal");
        assert_eq!(safe_part(""), "terminal");
        assert_eq!(safe_part("name. "), "name");
        assert_eq!(safe_part("a\u{0}b\nc"), "a-b-c");
        assert_eq!(safe_part(&"x".repeat(200)).chars().count(), TITLE_CHARS);
    }

    #[test]
    fn every_outcome_has_one_short_line() {
        for (o, t) in [
            (Cleared::Lines(3), false),
            (Cleared::Lines(3), true),
            (Cleared::Nothing, false),
            (Cleared::AltScreen, false),
        ] {
            let m = cleared_message(o, t).expect("message");
            assert!(m.len() < 80 && !m.contains('\n'), "{m}");
        }
    }
}
