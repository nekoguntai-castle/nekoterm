//! The activity mark on tabs that are not on screen: a small dot when a pane of the tab printed
//! something, a small bell when one rang the terminal bell (the bell wins over the dot). The mark
//! clears when the tab is shown and is never set on the tab that is on screen.
//!
//! What counts as output: bytes that change what the screen holds (printable text, a new line,
//! an erase or a scroll). A title change (OSC 0/2), a working directory report (OSC 7), colour
//! changes and cursor moves alone do not count ([`ContentScan`]). Output within
//! [`RESIZE_QUIET_NS`] of a resize of that pane does not count either: ConPTY repaints the whole
//! screen when its size changes, which is not news for the user.
//!
//! Split panes on screen get no mark (they are visible already); this is about tabs only.

use crate::ui::palette::{self, Palette};
use nekoterm_store::Color;
use nekoterm_store::settings::AppSettings;

/// Stored under the generic `ui.*` settings keys: absent means on.
pub const KEY: &str = "ui.tab_activity";

/// How long after a resize of a pane its output is not counted as activity.
pub const RESIZE_QUIET_NS: u64 = 500_000_000;

/// Is the mark shown on background tabs ("Show activity on background tabs")?
pub fn enabled(s: &AppSettings) -> bool {
    s.extra.get(KEY).and_then(|v| v.as_bool()).unwrap_or(true)
}

/// What a pane (and from its panes, a tab) has to show. Ordered: a bell beats plain output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Activity {
    #[default]
    None,
    Output,
    Bell,
}

/// What a pane's terminal reported since the UI last looked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    /// Output that changed the screen content.
    Output,
    /// The terminal bell (BEL).
    Bell,
}

impl Activity {
    /// The state after `signal` arrives for a pane whose tab is `shown` (on screen) or not, with
    /// the setting `enabled`. The tab on screen never gets a mark; a bell is not lowered to output.
    pub fn note(self, signal: Signal, shown: bool, enabled: bool) -> Activity {
        if shown || !enabled {
            return Activity::None;
        }
        let new = match signal {
            Signal::Output => Activity::Output,
            Signal::Bell => Activity::Bell,
        };
        self.max(new)
    }

    /// The tooltip of the mark, and the line added to the tab's own tooltip.
    pub fn tooltip(self) -> Option<&'static str> {
        match self {
            Activity::None => None,
            Activity::Output => Some("New output"),
            Activity::Bell => Some("Bell"),
        }
    }
}

/// The mark of a tab: the strongest of its panes'.
pub fn of_tab(panes: impl IntoIterator<Item = Activity>) -> Activity {
    panes.into_iter().max().unwrap_or_default()
}

/// Monotonic nanoseconds for [`in_resize_quiet`], never 0 (0 means "never resized").
pub fn mono_ns() -> u64 {
    static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let e = EPOCH.get_or_init(std::time::Instant::now);
    (e.elapsed().as_nanos() as u64).saturating_add(1)
}

/// Is output at `now_ns` within the quiet time after a resize at `resized_ns` (0: never resized)?
pub fn in_resize_quiet(now_ns: u64, resized_ns: u64) -> bool {
    resized_ns != 0 && now_ns.saturating_sub(resized_ns) < RESIZE_QUIET_NS
}

/// The colour of the mark on a tab whose background is `tab_bg` (it must also read on the hover
/// colour): the accent for output, the warning amber for a bell, each pushed to 4.5:1 on both.
pub fn mark_color(a: Activity, p: &Palette, tab_bg: Color) -> Color {
    let base = match a {
        Activity::Bell => p.warn,
        Activity::None | Activity::Output => p.accent_fg,
    };
    palette::ensure_contrast_all(base, &[tab_bg, p.hover], 4.5)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Scan {
    #[default]
    Ground,
    /// After ESC.
    Esc,
    /// After ESC and an intermediate byte (charset designations and the like).
    EscInter,
    /// Inside a CSI sequence.
    Csi,
    /// Inside an OSC, DCS, SOS, PM or APC string (ended by BEL or ST).
    Str,
    /// ESC inside such a string (ST is ESC \).
    StrEsc,
}

/// Finds, in a stream of output, whether a piece of it changes what the screen holds. Keeps its
/// place between pieces, so a sequence split across two reads is still read as one.
#[derive(Debug, Default)]
pub struct ContentScan {
    state: Scan,
}

impl ContentScan {
    /// Feed the next piece; true when it holds something that changes the screen's content.
    pub fn feed(&mut self, data: &[u8]) -> bool {
        let mut content = false;
        for &b in data {
            content |= self.step(b);
        }
        content
    }

    /// One byte; true when it changes the screen's content.
    fn step(&mut self, b: u8) -> bool {
        const ESC: u8 = 0x1b;
        const BEL: u8 = 0x07;
        match self.state {
            Scan::Ground => match b {
                ESC => {
                    self.state = Scan::Esc;
                    false
                }
                // New line, vertical tab, form feed: the screen moves up at the bottom.
                0x0a..=0x0c => true,
                // Other controls (CR, BS, TAB, BEL, ...) and DEL.
                0x00..=0x1f | 0x7f => false,
                // Text (UTF-8 lead and continuation bytes included).
                _ => true,
            },
            Scan::Esc => {
                self.state = Scan::Ground;
                match b {
                    b'[' => self.state = Scan::Csi,
                    b']' | b'P' | b'X' | b'^' | b'_' => self.state = Scan::Str,
                    0x20..=0x2f => self.state = Scan::EscInter,
                    ESC => self.state = Scan::Esc,
                    // Full reset clears the screen.
                    b'c' => return true,
                    _ => {}
                }
                false
            }
            Scan::EscInter => {
                match b {
                    0x20..=0x2f => {}
                    ESC => self.state = Scan::Esc,
                    _ => self.state = Scan::Ground,
                }
                false
            }
            Scan::Csi => match b {
                // Parameters and intermediates.
                0x20..=0x3f => false,
                ESC => {
                    self.state = Scan::Esc;
                    false
                }
                // The final byte: erase, insert, delete, scroll, repeat change the content.
                0x40..=0x7e => {
                    self.state = Scan::Ground;
                    matches!(
                        b,
                        b'@' | b'J' | b'K' | b'L' | b'M' | b'P' | b'S' | b'T' | b'X' | b'b'
                    )
                }
                // A control inside a sequence is carried out (a new line still moves the screen).
                0x0a..=0x0c => true,
                // Anything else cancels the sequence.
                0x18 | 0x1a => {
                    self.state = Scan::Ground;
                    false
                }
                _ => false,
            },
            Scan::Str => {
                match b {
                    BEL | 0x18 | 0x1a => self.state = Scan::Ground,
                    ESC => self.state = Scan::StrEsc,
                    _ => {}
                }
                false
            }
            Scan::StrEsc => {
                if b == b'\\' {
                    self.state = Scan::Ground;
                    false
                } else {
                    // ESC ended the string and starts a new sequence.
                    self.state = Scan::Esc;
                    self.step(b)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_in_a_background_tab_sets_the_mark() {
        assert_eq!(
            Activity::None.note(Signal::Output, false, true),
            Activity::Output
        );
    }

    #[test]
    fn the_tab_on_screen_never_gets_a_mark() {
        assert_eq!(
            Activity::None.note(Signal::Output, true, true),
            Activity::None
        );
        assert_eq!(
            Activity::None.note(Signal::Bell, true, true),
            Activity::None
        );
        // A mark left over from before the tab was shown is cleared by any signal while shown.
        assert_eq!(
            Activity::Output.note(Signal::Output, true, true),
            Activity::None
        );
    }

    #[test]
    fn a_bell_takes_precedence_over_output_and_is_not_lowered_by_it() {
        assert_eq!(
            Activity::Output.note(Signal::Bell, false, true),
            Activity::Bell
        );
        assert_eq!(
            Activity::Bell.note(Signal::Output, false, true),
            Activity::Bell
        );
        assert_eq!(
            of_tab([Activity::Output, Activity::Bell, Activity::None]),
            Activity::Bell
        );
        assert_eq!(of_tab([Activity::None, Activity::Output]), Activity::Output);
        assert_eq!(of_tab([]), Activity::None);
    }

    #[test]
    fn with_the_setting_off_nothing_is_marked() {
        assert_eq!(
            Activity::None.note(Signal::Output, false, false),
            Activity::None
        );
        assert_eq!(
            Activity::None.note(Signal::Bell, false, false),
            Activity::None
        );
        assert_eq!(
            Activity::Bell.note(Signal::Output, false, false),
            Activity::None
        );
        let mut s = AppSettings::default();
        assert!(enabled(&s), "on by default");
        s.extra.insert(KEY.into(), false.into());
        assert!(!enabled(&s));
    }

    #[test]
    fn each_mark_has_its_own_tooltip() {
        assert_eq!(Activity::None.tooltip(), None);
        assert_eq!(Activity::Output.tooltip(), Some("New output"));
        assert_eq!(Activity::Bell.tooltip(), Some("Bell"));
    }

    #[test]
    fn output_just_after_a_resize_does_not_count() {
        let ms = 1_000_000;
        assert!(!in_resize_quiet(5_000 * ms, 0), "never resized");
        assert!(in_resize_quiet(1_000 * ms, 1_000 * ms));
        assert!(in_resize_quiet(1_499 * ms, 1_000 * ms));
        assert!(!in_resize_quiet(1_500 * ms, 1_000 * ms));
        assert!(!in_resize_quiet(9_000 * ms, 1_000 * ms));
        // A clock that reads earlier than the resize (another thread stored it later): quiet.
        assert!(in_resize_quiet(999 * ms, 1_000 * ms));
    }

    fn scan(pieces: &[&[u8]]) -> bool {
        let mut s = ContentScan::default();
        pieces.iter().fold(false, |any, p| s.feed(p) | any)
    }

    #[test]
    fn text_and_new_lines_count() {
        assert!(scan(&[b"hello"]));
        assert!(scan(&[b"\n"]));
        assert!(scan(&["\u{00e9}".as_bytes()]), "non-ASCII text");
        assert!(scan(&[b"\x1b[31mred\x1b[0m"]));
    }

    #[test]
    fn a_title_only_change_does_not_count() {
        assert!(!scan(&[b"\x1b]0;build done\x07"]));
        assert!(!scan(&[b"\x1b]2;title\x1b\\"]));
        assert!(!scan(&[b"\x1b]7;file://host/tmp\x07"]));
        // Split across reads: the title text is still inside the OSC.
        assert!(!scan(&[b"\x1b]0;long ti", b"tle text\x07"]));
        assert!(!scan(&[b"\x1b", b"]0;x\x1b", b"\\"]));
        // Text after the title does count.
        assert!(scan(&[b"\x1b]0;t\x07", b"$ "]));
    }

    #[test]
    fn cursor_moves_modes_and_colours_alone_do_not_count() {
        assert!(!scan(&[b"\x1b[?25l\x1b[?25h"]), "cursor hide/show");
        assert!(!scan(&[b"\x1b[12;40H"]), "cursor position");
        assert!(!scan(&[b"\x1b[0m\x1b[38;2;1;2;3m"]), "colours");
        assert!(!scan(&[b"\r\x08\t"]), "carriage return, backspace, tab");
        assert!(!scan(&[b"\x07"]), "the bell is its own signal");
        assert!(!scan(&[b"\x1b(B\x1b=\x1b>"]), "charsets and keypad modes");
        assert!(!scan(&[b"\x1bP1$r0m\x1b\\"]), "a DCS reply");
        assert!(!scan(&[b"\x1b[", b"?1004h"]), "focus reporting on, split");
    }

    #[test]
    fn erasing_and_scrolling_count() {
        assert!(scan(&[b"\x1b[2J"]));
        assert!(scan(&[b"\x1b[K"]));
        assert!(scan(&[b"\x1b[3S"]));
        assert!(scan(&[b"\x1bc"]), "full reset");
    }

    #[test]
    fn the_marks_read_on_every_tab_ground_of_every_builtin_theme() {
        use nekoterm_store::theme::builtin_themes;
        for t in builtin_themes() {
            let p = Palette::from_theme(&t);
            let mut grounds = vec![p.panel, p.raised];
            for tint in [
                Color::new(0xcc, 0, 0),
                Color::new(0xff, 0xff, 0),
                Color::new(0, 0x80, 0),
                Color::new(255, 255, 255),
                Color::new(0, 0, 0),
            ] {
                grounds.push(crate::tab_tint::look(tint, &p, false).wash);
            }
            grounds.push(p.panel.mix(crate::ui::tabs::private_purple(), 0.13));
            for g in grounds {
                for a in [Activity::Output, Activity::Bell] {
                    let c = mark_color(a, &p, g);
                    assert!(
                        palette::contrast(c, g) >= 4.5,
                        "{}: {a:?} on {g:?}: {:.2}",
                        t.name,
                        palette::contrast(c, g)
                    );
                    assert!(palette::contrast(c, p.hover) >= 4.5, "{}: on hover", t.name);
                }
            }
            assert_ne!(
                mark_color(Activity::Output, &p, p.panel),
                mark_color(Activity::Bell, &p, p.panel),
                "{}: the two marks differ in colour as well as shape",
                t.name
            );
        }
    }
}
