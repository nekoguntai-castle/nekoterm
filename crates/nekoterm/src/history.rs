//! Keeping what a tab showed when its connection is made again.
//!
//! A reconnect starts a new emulator (a new session needs a clean one: no mode the old server set
//! may stay on). Its grid starts with the old one's text instead of empty: the scrollback and the
//! last screen are kept, a dim marker line says when the new session began, and the new session's
//! output continues below it. Everything but the text is the new emulator's own: modes (bracketed
//! paste, mouse reporting, application cursor keys, the alternate screen), the title, the tab
//! stops and the colours in force all start from their defaults, so nothing the old remote set
//! can leak into the new one.

use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::{Dimensions, Grid, Scroll};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::Processor;

/// The marker line for a reconnect at `hour:minute`.
pub fn marker_text(hour: u32, minute: u32) -> String {
    format!("\u{2500}\u{2500} reconnected at {hour:02}:{minute:02} \u{2500}\u{2500}")
}

struct Size {
    cols: usize,
    lines: usize,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.lines
    }
    fn screen_lines(&self) -> usize {
        self.lines
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

/// The last screen row that holds anything (a character, or a background colour), if any.
fn last_used_row<T>(term: &Term<T>) -> Option<usize> {
    let grid = term.grid();
    (0..term.screen_lines()).rev().find(|r| {
        (0..term.columns()).any(|c| {
            let cell = &grid[Line(*r as i32)][Column(c)];
            cell.c != ' '
                || cell.bg
                    != alacritty_terminal::vte::ansi::Color::Named(
                        alacritty_terminal::vte::ansi::NamedColor::Background,
                    )
                || cell.flags.contains(Flags::WRAPLINE)
        })
    })
}

/// Move the grid of `old` (its scrollback and its screen) into `new`, a terminal that has not
/// received anything yet, leaving `old` empty (the text exists once, not twice), and put `new` at
/// the size it had on entry. `config` is applied last (the scrollback limit may have changed
/// since). The marker line is [`write_marker`], once the new session has printed something.
pub fn carry_grid<T: EventListener>(old: &mut Term<T>, new: &mut Term<T>, config: Config) {
    let (target_cols, target_lines) = (new.columns(), new.screen_lines());
    // The primary screen holds the shell's text; a program on the alternate screen is not kept.
    if old.mode().contains(TermMode::ALT_SCREEN) {
        old.swap_alt();
    }
    old.scroll_display(Scroll::Bottom);
    // The new emulator takes the old size first, so its tab stops and regions fit the grid it is
    // given; the real size is applied at the end (which reflows the text).
    new.resize(Size {
        cols: old.columns(),
        lines: old.screen_lines(),
    });
    *new.grid_mut() = std::mem::replace(old.grid_mut(), Grid::new(1, 1, 0));
    new.set_options(config);
    new.resize(Size {
        cols: target_cols,
        lines: target_lines,
    });
    new.scroll_display(Scroll::Bottom);
}

/// Write the dim `marker` line below the last used row of `term` (on the first row of an empty
/// screen; a full screen scrolls), with the colours reset, and leave the cursor on the next row.
pub fn write_marker<T: EventListener>(term: &mut Term<T>, marker: &str) {
    term.scroll_display(Scroll::Bottom);
    let lines = term.screen_lines();
    let used = last_used_row(term);
    if let Some(r) = used {
        // The old last row ends there: the marker must not read as its continuation.
        let last = term.last_column();
        term.grid_mut()[Line(r as i32)][last]
            .flags
            .remove(Flags::WRAPLINE);
    }
    let mut out = String::new();
    match used {
        Some(r) if r + 1 < lines => out.push_str(&format!("\x1b[{};1H", r + 2)),
        Some(_) => out.push_str(&format!("\x1b[{lines};1H\r\n")),
        None => out.push_str("\x1b[1;1H"),
    }
    // The text of the marker is ours, but a control character in it would run as a command.
    let clean: String = marker.chars().filter(|c| !c.is_control()).collect();
    out.push_str(&format!("\x1b[0m\x1b[2m{clean}\x1b[0m\r\n"));
    Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new().advance(term, out.as_bytes());
}

/// [`carry_grid`] and [`write_marker`] in one (the tests; the app writes the marker when the new
/// session first prints).
#[cfg(test)]
pub fn carry_over<T: EventListener>(
    old: &mut Term<T>,
    new: &mut Term<T>,
    marker: &str,
    config: Config,
) {
    carry_grid(old, new, config);
    write_marker(new, marker);
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::index::Point;

    fn term(cols: usize, rows: usize, history: usize) -> Term<VoidListener> {
        let config = Config {
            scrolling_history: history,
            ..Config::default()
        };
        Term::new(config, &Size { cols, lines: rows }, VoidListener)
    }

    fn feed(t: &mut Term<VoidListener>, text: &str) {
        Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new()
            .advance(t, text.as_bytes());
    }

    /// Every line of the grid, scrollback first, trailing blanks cut.
    fn all_text(t: &Term<VoidListener>) -> Vec<String> {
        (t.topmost_line().0..=t.bottommost_line().0)
            .map(|l| {
                t.bounds_to_string(
                    Point::new(Line(l), Column(0)),
                    Point::new(Line(l), t.last_column()),
                )
                .trim_end()
                .to_string()
            })
            .collect()
    }

    fn cfg(history: usize) -> Config {
        Config {
            scrolling_history: history,
            ..Config::default()
        }
    }

    /// An old terminal that had a long session and left several modes on.
    fn old_session() -> Term<VoidListener> {
        let mut t = term(40, 5, 100);
        let lines: String = (0..30).map(|i| format!("line {i}\r\n")).collect();
        feed(&mut t, &lines);
        feed(&mut t, "\x1b[31mprompt$ ");
        // Bracketed paste, mouse click + drag + SGR reporting, application cursor keys,
        // focus reporting, and the alternate screen with a full-screen program in it.
        feed(
            &mut t,
            "\x1b[?2004h\x1b[?1002h\x1b[?1006h\x1b[?1h\x1b[?1004h",
        );
        t
    }

    fn marker() -> String {
        marker_text(9, 5)
    }

    #[test]
    fn the_marker_names_the_time() {
        assert_eq!(
            marker(),
            "\u{2500}\u{2500} reconnected at 09:05 \u{2500}\u{2500}"
        );
    }

    #[test]
    fn scrollback_lines_survive_and_the_marker_comes_after_them() {
        let mut old = old_session();
        let mut new = term(40, 5, 100);
        carry_over(&mut old, &mut new, &marker(), cfg(100));
        let text = all_text(&new);
        for i in 0..30 {
            assert!(
                text.iter().any(|l| l == &format!("line {i}")),
                "line {i} is gone: {text:?}"
            );
        }
        let last_line = text.iter().rposition(|l| l == "line 29").expect("line 29");
        let marker_at = text.iter().position(|l| l == &marker()).expect("marker");
        assert!(marker_at > last_line, "the marker is below the old text");
        // The old prompt line is above the marker too.
        let prompt = text.iter().position(|l| l == "prompt$").expect("prompt");
        assert!(prompt < marker_at);
    }

    #[test]
    fn the_new_session_continues_below_the_marker() {
        let mut old = old_session();
        let mut new = term(40, 5, 100);
        carry_over(&mut old, &mut new, &marker(), cfg(100));
        feed(&mut new, "new login banner\r\n");
        let text = all_text(&new);
        let marker_at = text.iter().position(|l| l == &marker()).expect("marker");
        let banner = text
            .iter()
            .position(|l| l == "new login banner")
            .expect("banner");
        assert!(banner > marker_at);
        // And the old text is still above, in order.
        assert!(text.iter().position(|l| l == "line 3") < Some(marker_at));
    }

    #[test]
    fn the_modes_the_old_remote_set_are_off_in_the_new_session() {
        let mut old = old_session();
        feed(&mut old, "\x1b[?1049h\x1b[2Jfull screen program");
        assert!(old.mode().contains(TermMode::ALT_SCREEN));
        assert!(old.mode().contains(TermMode::BRACKETED_PASTE));
        assert!(old.mode().contains(TermMode::MOUSE_DRAG));
        assert!(old.mode().contains(TermMode::SGR_MOUSE));
        assert!(old.mode().contains(TermMode::APP_CURSOR));
        assert!(old.mode().contains(TermMode::FOCUS_IN_OUT));
        let mut new = term(40, 5, 100);
        carry_over(&mut old, &mut new, &marker(), cfg(100));
        let m = *new.mode();
        for (name, mode) in [
            ("alt screen", TermMode::ALT_SCREEN),
            ("bracketed paste", TermMode::BRACKETED_PASTE),
            ("mouse drag", TermMode::MOUSE_DRAG),
            ("mouse click", TermMode::MOUSE_REPORT_CLICK),
            ("mouse motion", TermMode::MOUSE_MOTION),
            ("sgr mouse", TermMode::SGR_MOUSE),
            ("application cursor", TermMode::APP_CURSOR),
            ("application keypad", TermMode::APP_KEYPAD),
            ("focus reporting", TermMode::FOCUS_IN_OUT),
        ] {
            assert!(!m.contains(mode), "{name} leaked into the new session");
        }
        assert_eq!(m, *term(40, 5, 100).mode(), "every mode is the default");
        // What was on the alternate screen is not kept; the shell screen under it is.
        let text = all_text(&new);
        assert!(!text.iter().any(|l| l.contains("full screen program")));
        assert!(text.iter().any(|l| l == "line 29"));
    }

    #[test]
    fn the_colours_in_force_do_not_colour_the_new_output() {
        let mut old = old_session();
        let mut new = term(40, 5, 100);
        carry_over(&mut old, &mut new, &marker(), cfg(100));
        feed(&mut new, "plain");
        let grid = new.grid();
        let cur = grid.cursor.point;
        let cell = &grid[Line(cur.line.0)][Column(0)];
        assert_eq!(cell.c, 'p');
        assert_eq!(
            cell.fg,
            alacritty_terminal::vte::ansi::Color::Named(
                alacritty_terminal::vte::ansi::NamedColor::Foreground
            ),
            "the old red does not carry over"
        );
    }

    #[test]
    fn a_full_screen_pushes_the_marker_onto_a_fresh_row_without_overwriting() {
        // The old screen is full to its last row.
        let mut old = term(40, 3, 50);
        feed(&mut old, "a\r\nb\r\nc");
        let mut new = term(40, 3, 50);
        carry_over(&mut old, &mut new, &marker(), cfg(50));
        let text = all_text(&new);
        let c = text
            .iter()
            .position(|l| l == "c")
            .unwrap_or_else(|| panic!("c kept: {text:?}"));
        let m = text.iter().position(|l| l == &marker()).expect("marker");
        assert_eq!(m, c + 1);
    }

    #[test]
    fn an_empty_old_screen_gets_the_marker_on_its_first_row() {
        let mut old = term(30, 4, 10);
        let mut new = term(30, 4, 10);
        carry_over(&mut old, &mut new, &marker(), cfg(10));
        assert_eq!(all_text(&new)[0], marker());
    }

    #[test]
    fn the_new_size_wins_and_the_text_reflows() {
        let mut old = old_session();
        let mut new = term(60, 8, 100);
        carry_over(&mut old, &mut new, &marker(), cfg(100));
        assert_eq!((new.columns(), new.screen_lines()), (60, 8));
        let text = all_text(&new);
        assert!(text.iter().any(|l| l == "line 0"));
        assert!(text.iter().any(|l| l == &marker()));
        // A narrower window cuts a long line into several rows, which stay one line to a search.
        let mut old = term(40, 5, 100);
        feed(&mut old, &format!("{}\r\n", "x".repeat(35)));
        let mut new = term(20, 5, 100);
        carry_over(&mut old, &mut new, &marker(), cfg(100));
        let t = all_text(&new);
        assert!(t.iter().any(|l| l == &"x".repeat(20)), "{t:?}");
        assert!(t.iter().any(|l| l == &"x".repeat(15)), "{t:?}");
    }

    #[test]
    fn the_scrollback_limit_of_the_new_session_applies() {
        let mut old = term(20, 3, 1000);
        let lines: String = (0..200).map(|i| format!("n{i}\r\n")).collect();
        feed(&mut old, &lines);
        let mut new = term(40, 3, 50);
        carry_over(&mut old, &mut new, &marker(), cfg(50));
        assert!(
            new.grid().history_size() <= 50,
            "{}",
            new.grid().history_size()
        );
        // The newest lines are the ones kept.
        let text = all_text(&new);
        assert!(text.iter().any(|l| l == "n199"));
        assert!(!text.iter().any(|l| l == "n0"));
    }

    #[test]
    fn the_grid_moves_to_the_new_emulator_and_the_marker_waits() {
        let mut old = old_session();
        let mut new = term(40, 5, 100);
        carry_grid(&mut old, &mut new, cfg(100));
        let text = all_text(&new);
        assert!(text.iter().any(|l| l == "line 0"));
        assert!(
            !text.iter().any(|l| l.contains("reconnected")),
            "no marker yet"
        );
        // The old emulator holds none of it any more: the text exists once.
        assert!(all_text(&old).iter().all(|l| l.is_empty()));
        write_marker(&mut new, &marker());
        assert!(all_text(&new).iter().any(|l| l == &marker()));
    }

    #[test]
    fn the_view_is_at_the_bottom_after_a_reconnect() {
        let mut old = old_session();
        old.scroll_display(Scroll::Delta(10));
        let mut new = term(40, 5, 100);
        carry_over(&mut old, &mut new, &marker(), cfg(100));
        assert_eq!(new.grid().display_offset(), 0);
    }
}
