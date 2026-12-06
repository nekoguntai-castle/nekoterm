//! The activity mark on tabs: a small dot when a pane that is not on screen printed something, a
//! small bell when one rang the terminal bell (the bell wins over the dot). A pane is on screen
//! when its tab is shown and no zoom hides it ([`on_screen`]); a pane on screen never gets a mark,
//! and its mark clears when it is shown. The tab shows the strongest mark of its panes, so the
//! tab on screen has one only while it is zoomed and a pane behind the zoom had activity.
//!
//! What counts as output: bytes that change what the screen holds (printable text, a new line,
//! an erase, a scroll, a switch to or from the alternate screen). A title change (OSC 0/2), a
//! working directory report (OSC 7), colour changes, modes and cursor moves alone do not count
//! ([`ContentScan`]). Not counted either: the start of a session, until its first prompt mark or
//! 3 s without output ([`StartQuiet`]), and output within the quiet time after a resize of that
//! pane ([`resize_quiet_ns`]: 0.5 s local, where ConPTY repaints at once; 2 s for SSH, telnet and
//! serial, whose redraw comes after a round trip). A bell always counts.
//!
//! Split panes on screen get no mark (they are visible already).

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
#[cfg(test)]
pub fn of_tab(panes: impl IntoIterator<Item = Activity>) -> Activity {
    panes.into_iter().max().unwrap_or_default()
}

/// Monotonic nanoseconds for [`in_resize_quiet`], never 0 (0 means "never resized").
pub fn mono_ns() -> u64 {
    static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let e = EPOCH.get_or_init(std::time::Instant::now);
    (e.elapsed().as_nanos() as u64).saturating_add(1)
}

/// Is output at `now_ns` within the quiet time `window_ns` after a resize at `resized_ns` (0:
/// never resized)?
pub fn in_resize_quiet(now_ns: u64, resized_ns: u64, window_ns: u64) -> bool {
    resized_ns != 0 && now_ns.saturating_sub(resized_ns) < window_ns
}

/// The quiet time after a resize of a remote pane (SSH, telnet, serial).
pub const REMOTE_RESIZE_QUIET_NS: u64 = 2_000_000_000;

/// The quiet time after a resize for a pane whose session is local (a ConPTY or PTY repaints at
/// once) or remote (SSH, telnet, serial: the redraw comes back after a round trip).
pub fn resize_quiet_ns(local: bool) -> u64 {
    if local {
        RESIZE_QUIET_NS
    } else {
        REMOTE_RESIZE_QUIET_NS
    }
}

/// No output for this long after a session starts ends its start-up quiet time.
pub const START_IDLE_NS: u64 = 3_000_000_000;

/// The start of a session (a new tab, a reconnect): its banner and first prompt are not news.
/// Output is not counted until the shell's first prompt mark (OSC 133;A or B) has arrived, or until
/// [`START_IDLE_NS`] passed with no output, whichever comes first. A bell always counts.
#[derive(Clone, Copy, Debug)]
pub struct StartQuiet {
    warming: bool,
    /// The session's start, then its last output (`mono_ns` time).
    last_ns: u64,
}

impl StartQuiet {
    pub fn new(start_ns: u64) -> StartQuiet {
        StartQuiet {
            warming: true,
            last_ns: start_ns,
        }
    }

    /// A batch of output was parsed at `now_ns`; `prompt`: it held a prompt mark. May the batch's
    /// content count as activity? The batch with the first prompt mark is still the start.
    pub fn batch(&mut self, now_ns: u64, prompt: bool) -> bool {
        if self.warming && now_ns.saturating_sub(self.last_ns) >= START_IDLE_NS {
            self.warming = false;
        }
        let counts = !self.warming;
        if prompt {
            self.warming = false;
        }
        self.last_ns = now_ns;
        counts
    }
}

/// Is `pane` on screen: its tab is shown and no zoom hides it (`zoomed`: the pane the tab is
/// zoomed on, if any)?
pub fn on_screen<P: PartialEq>(tab_shown: bool, zoomed: Option<P>, pane: P) -> bool {
    tab_shown && zoomed.is_none_or(|z| z == pane)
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
    /// After ESC and an intermediate byte (the first one kept: `ESC # 8` fills the screen).
    EscInter(u8),
    /// Inside a CSI sequence ([`Csi`] holds what was read of it).
    Csi,
    /// Inside an OSC string (ended by BEL or ST).
    Osc,
    /// Inside a DCS, SOS, PM or APC string (ended by ST only; BEL is data there).
    Str,
    /// ESC inside a string: ST (`ESC \`) ends it, anything else starts a new sequence.
    StrEsc,
}

/// Most parameter bytes of a CSI kept (enough for any list that names a screen switch).
const CSI_KEEP: usize = 32;

/// What was read of the CSI sequence in progress.
#[derive(Clone, Copy, Debug, Default)]
struct Csi {
    /// The private marker (`?`, `>`, `<`, `=`) when the sequence starts with one.
    private: Option<u8>,
    /// An intermediate byte (0x20 to 0x2f) came.
    inter: bool,
    params: [u8; CSI_KEEP],
    len: usize,
    /// More parameter bytes came than are kept.
    long: bool,
    /// Any byte came after `CSI` (a marker is only one when it comes first).
    started: bool,
}

impl Csi {
    fn param(&mut self, b: u8) {
        if !self.started && matches!(b, b'<'..=b'?') {
            self.private = Some(b);
        } else if self.len < CSI_KEEP {
            self.params[self.len] = b;
            self.len += 1;
        } else {
            self.long = true;
        }
        self.started = true;
    }

    /// Does the sequence ending in `fin` change the screen's content?
    fn changes_content(&self, fin: u8) -> bool {
        if self.private == Some(b'?') && !self.inter && matches!(fin, b'h' | b'l') {
            // The alternate screen switches show another screen.
            return !self.long
                && self.params[..self.len]
                    .split(|b| *b == b';')
                    .any(|p| matches!(p, b"1049" | b"47" | b"1047"));
        }
        if self.private.is_some() || self.inter {
            return false;
        }
        // Insert, erase, insert/delete lines, delete/erase characters, scroll, repeat.
        matches!(
            fin,
            b'@' | b'J' | b'K' | b'L' | b'M' | b'P' | b'S' | b'T' | b'X' | b'b'
        )
    }
}

/// Finds, in a stream of output, whether a piece of it changes what the screen holds. Keeps its
/// place between pieces, so a sequence split across two reads is still read as one. Follows the
/// VT parser's rules closely enough for that question: C0 controls inside an escape or CSI
/// sequence are carried out without ending it, CAN and SUB cancel it, BEL ends only an OSC.
#[derive(Debug, Default)]
pub struct ContentScan {
    state: Scan,
    csi: Csi,
}

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;

/// A C0 control carried out (in the ground state or inside an escape or CSI sequence): true for
/// the ones that move the screen (new line, vertical tab, form feed).
fn c0_moves_screen(b: u8) -> bool {
    matches!(b, 0x0a..=0x0c)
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
        let in_seq = matches!(self.state, Scan::Esc | Scan::EscInter(_) | Scan::Csi);
        if in_seq {
            match b {
                CAN | SUB => {
                    self.state = Scan::Ground;
                    return false;
                }
                ESC => {
                    self.state = Scan::Esc;
                    return false;
                }
                // Carried out; the sequence goes on.
                0x00..=0x1f => return c0_moves_screen(b),
                0x7f => return false,
                _ => {}
            }
        }
        match self.state {
            Scan::Ground => match b {
                ESC => {
                    self.state = Scan::Esc;
                    false
                }
                0x00..=0x1f => c0_moves_screen(b),
                0x7f => false,
                // Text (UTF-8 lead and continuation bytes included).
                _ => true,
            },
            Scan::Esc => {
                self.state = Scan::Ground;
                match b {
                    b'[' => {
                        self.state = Scan::Csi;
                        self.csi = Csi::default();
                        false
                    }
                    b']' => {
                        self.state = Scan::Osc;
                        false
                    }
                    b'P' | b'X' | b'^' | b'_' => {
                        self.state = Scan::Str;
                        false
                    }
                    0x20..=0x2f => {
                        self.state = Scan::EscInter(b);
                        false
                    }
                    // Full reset, index, next line, reverse index: the screen changes or scrolls.
                    b'c' | b'D' | b'E' | b'M' => true,
                    _ => false,
                }
            }
            Scan::EscInter(first) => match b {
                0x20..=0x2f => false,
                _ => {
                    self.state = Scan::Ground;
                    // ESC # 8 fills the screen with E (the alignment test).
                    first == b'#' && b == b'8'
                }
            },
            Scan::Csi => match b {
                0x30..=0x3f => {
                    self.csi.param(b);
                    false
                }
                0x20..=0x2f => {
                    self.csi.inter = true;
                    self.csi.started = true;
                    false
                }
                0x40..=0x7e => {
                    self.state = Scan::Ground;
                    self.csi.changes_content(b)
                }
                _ => false,
            },
            Scan::Osc => {
                match b {
                    BEL | CAN | SUB => self.state = Scan::Ground,
                    ESC => self.state = Scan::StrEsc,
                    _ => {}
                }
                false
            }
            Scan::Str => {
                match b {
                    CAN | SUB => self.state = Scan::Ground,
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
        assert!(
            !in_resize_quiet(5_000 * ms, 0, RESIZE_QUIET_NS),
            "never resized"
        );
        assert!(in_resize_quiet(1_000 * ms, 1_000 * ms, RESIZE_QUIET_NS));
        assert!(in_resize_quiet(1_499 * ms, 1_000 * ms, RESIZE_QUIET_NS));
        assert!(!in_resize_quiet(1_500 * ms, 1_000 * ms, RESIZE_QUIET_NS));
        assert!(!in_resize_quiet(9_000 * ms, 1_000 * ms, RESIZE_QUIET_NS));
        // A clock that reads earlier than the resize (another thread stored it later): quiet.
        assert!(in_resize_quiet(999 * ms, 1_000 * ms, RESIZE_QUIET_NS));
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

    #[test]
    fn the_marks_read_on_the_shown_tab_too_for_a_zoomed_tab() {
        use nekoterm_store::theme::builtin_themes;
        for t in builtin_themes() {
            let p = Palette::from_theme(&t);
            let mut grounds = vec![
                p.raised,
                p.raised.mix(crate::ui::tabs::private_purple(), 0.22),
            ];
            for tint in [Color::new(0xcc, 0, 0), Color::new(0xff, 0xff, 0)] {
                grounds.push(crate::tab_tint::look(tint, &p, true).wash);
            }
            for g in grounds {
                for a in [Activity::Output, Activity::Bell] {
                    let c = mark_color(a, &p, g);
                    assert!(palette::contrast(c, g) >= 4.5, "{}: {a:?}", t.name);
                }
            }
        }
    }

    // ---- start-up quiet time (review item 1)

    #[test]
    fn the_banner_and_first_prompt_of_a_session_do_not_count() {
        let ms = 1_000_000;
        let mut q = StartQuiet::new(1_000 * ms);
        assert!(!q.batch(1_100 * ms, false), "the banner");
        assert!(!q.batch(1_300 * ms, false), "more of it");
        assert!(
            !q.batch(1_400 * ms, true),
            "the batch with the first prompt mark"
        );
        assert!(q.batch(1_500 * ms, false), "output after the prompt counts");
        assert!(q.batch(1_501 * ms, true), "and keeps counting");
    }

    #[test]
    fn without_a_prompt_mark_three_quiet_seconds_end_the_start() {
        let ms = 1_000_000;
        let mut q = StartQuiet::new(0);
        assert!(!q.batch(500 * ms, false));
        assert!(!q.batch(3_400 * ms, false), "output keeps it going");
        // 3 s with nothing since the last output: the next output is news.
        assert!(q.batch(6_400 * ms, false));
        assert!(q.batch(6_500 * ms, false));
        // A session that prints nothing for 3 s after it starts: its first output counts.
        let mut q = StartQuiet::new(0);
        assert!(q.batch(3_000 * ms, false));
    }

    // ---- resize quiet time by kind (review item 3)

    #[test]
    fn a_remote_pane_waits_longer_after_a_resize_than_a_local_one() {
        assert_eq!(resize_quiet_ns(true), 500_000_000);
        assert_eq!(resize_quiet_ns(false), 2_000_000_000);
    }

    // ---- zoom (review item 2)

    #[test]
    fn a_pane_hidden_by_a_zoom_is_not_on_screen() {
        assert!(on_screen(true, None, 1));
        assert!(!on_screen(false, None, 1));
        assert!(on_screen(true, Some(1), 1), "the zoomed pane");
        assert!(!on_screen(true, Some(1), 2), "a pane behind the zoom");
        assert!(!on_screen(false, Some(1), 1));
    }

    // ---- the scanner, closer to vte (review item 4)

    #[test]
    fn bel_ends_an_osc_but_not_a_dcs_or_apc_string() {
        // Inside a DCS, BEL is data: the text after it is still in the string.
        assert!(!scan(&[b"\x1bP1;2\x07still dcs text\x1b\\"]));
        assert!(!scan(&[b"\x1b_apc\x07more apc\x1b\\"]));
        assert!(!scan(&[b"\x1bXsos\x07x\x1b\\", b"\x1b^pm\x07y\x1b\\"]));
        // An OSC ends at BEL: what follows is text.
        assert!(scan(&[b"\x1b]0;t\x07text"]));
    }

    #[test]
    fn private_and_intermediate_csi_do_not_count_except_the_screen_switches() {
        assert!(!scan(&[b"\x1b[?1J"]), "private marker");
        assert!(!scan(&[b"\x1b[>0c"]), "secondary DA");
        assert!(!scan(&[b"\x1b[<1K"]));
        assert!(!scan(&[b"\x1b[=5J"]));
        assert!(!scan(&[b"\x1b[2 J"]), "an intermediate");
        assert!(!scan(&[b"\x1b[1 q"]), "cursor shape");
        assert!(!scan(&[b"\x1b[?2004h"]), "bracketed paste");
        for s in [
            "\x1b[?1049h",
            "\x1b[?1049l",
            "\x1b[?47h",
            "\x1b[?47l",
            "\x1b[?1047h",
            "\x1b[?1047l",
            "\x1b[?25;1049h",
        ] {
            assert!(scan(&[s.as_bytes()]), "{s:?}: the alternate screen switch");
        }
        assert!(!scan(&[b"\x1b[?10490h"]), "not a screen switch");
        assert!(scan(&[b"\x1b[?10", b"49h"]), "split across reads");
    }

    #[test]
    fn index_next_line_reverse_index_and_the_alignment_test_count() {
        assert!(scan(&[b"\x1bD"]));
        assert!(scan(&[b"\x1bE"]));
        assert!(scan(&[b"\x1bM"]));
        assert!(scan(&[b"\x1b#8"]));
        assert!(!scan(&[b"\x1b#3"]), "double height: a line attribute");
        assert!(!scan(&[b"\x1b(0"]));
    }

    #[test]
    fn controls_inside_a_sequence_are_carried_out_without_ending_it() {
        // A new line inside a CSI moves the screen, and the CSI goes on: "31m" is not text.
        assert!(scan(&[b"\x1b[3\n1m"]));
        let mut s = ContentScan::default();
        assert!(s.feed(b"\x1b[3\n"));
        assert!(!s.feed(b"1m"), "still inside the CSI");
        // A carriage return inside a CSI is not content, and the sequence still ends normally.
        assert!(!scan(&[b"\x1b[1\r2H"]));
        // After ESC, a control is carried out and the ESC still waits for its byte.
        let mut s = ContentScan::default();
        assert!(!s.feed(b"\x1b\r"));
        assert!(!s.feed(b"7"), "ESC 7 (save cursor), not the text 7");
        // Inside an OSC, a new line is part of the string, not a line feed.
        assert!(!scan(&[b"\x1b]0;a\nb\x07"]));
        // CAN cancels a sequence.
        assert!(scan(&[b"\x1b[3\x18x"]));
    }
}
