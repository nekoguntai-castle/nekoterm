//! Taking the text out of the emulator's grid, and dropping its scrollback.
//!
//! * [`plain_text`]: everything the pane shows and has scrolled (history, then the screen) as
//!   plain text: no escape sequences, trailing blanks trimmed on every line, rows the terminal
//!   wrapped joined into one line, a wide character once.
//! * [`clear_scrollback`]: the history goes, the screen stays. Lines are numbered by
//!   `Grid::scrolled_lines() + line` (see `shell_state`), a number that does not change when the
//!   history is dropped, so the numbers of the rows that stay are still right; what pointed
//!   into the dropped rows is forgotten by its owners: the marks and the inline graphics by their
//!   `sync` (the oldest line still held is now the first screen row), the selection here, the
//!   search matches in the view (`Finder::clear_matches`).

use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Point};
use alacritty_terminal::term::{Term, TermMode};
use alacritty_terminal::vte::ansi::{ClearMode, Handler};

/// Everything in the grid as plain text, one `\n` after each line, nothing after the last text.
/// Empty when the grid shows nothing.
pub fn plain_text<T>(term: &Term<T>) -> String {
    tidy(&raw_text(term))
}

/// The grid's text as the emulator joins it (wrapped rows one line, wide characters once), not
/// yet tidied. This is the only part that needs the terminal lock: take it under the lock, then
/// run [`tidy`] on it elsewhere (a large history takes noticeable time).
pub fn raw_text<T>(term: &Term<T>) -> String {
    let grid = term.grid();
    term.bounds_to_string(
        Point::new(grid.topmost_line(), Column(0)),
        Point::new(grid.bottommost_line(), grid.last_column()),
    )
}

/// The text of [`raw_text`] as the saved file has it: control characters dropped, trailing blanks
/// trimmed on every line, trailing empty lines left out, one `\n` after each line.
pub fn tidy(raw: &str) -> String {
    let mut lines: Vec<String> = raw
        .split('\n')
        .map(|l| {
            l.chars()
                .filter(|c| !c.is_control() || *c == '\t')
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect();
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    if lines.is_empty() {
        return String::new();
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/// What [`clear_scrollback`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cleared {
    /// This many history lines were dropped.
    Lines(usize),
    /// There was no history.
    Nothing,
    /// A full-screen program shows its own screen, which has no history; the main screen's
    /// history is not touched.
    AltScreen,
}

/// Drop the history of `term`; the screen, the cursor and the scroll position at the bottom stay.
pub fn clear_scrollback<T: EventListener>(term: &mut Term<T>) -> Cleared {
    if term.mode().contains(TermMode::ALT_SCREEN) {
        return Cleared::AltScreen;
    }
    let lines = term.history_size();
    if lines == 0 {
        return Cleared::Nothing;
    }
    // The same path as the program's own CSI 3 J: it also keeps the vi cursor on the grid.
    term.clear_screen(ClearMode::Saved);
    term.selection = None;
    Cleared::Lines(lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::index::Line;
    use alacritty_terminal::term::Config;
    use alacritty_terminal::vte::ansi::Processor;

    struct Dims(usize, usize);
    impl Dimensions for Dims {
        fn total_lines(&self) -> usize {
            self.1
        }
        fn screen_lines(&self) -> usize {
            self.1
        }
        fn columns(&self) -> usize {
            self.0
        }
    }

    fn term_with(cols: usize, rows: usize, history: usize, bytes: &[u8]) -> Term<VoidListener> {
        let config = Config {
            scrolling_history: history,
            ..Config::default()
        };
        let mut term = Term::new(config, &Dims(cols, rows), VoidListener);
        let mut p: Processor = Processor::new();
        p.advance(&mut term, bytes);
        term
    }

    #[test]
    fn text_has_history_then_screen_without_trailing_blanks() {
        let t = term_with(10, 3, 100, b"one   \r\ntwo\r\nthree\r\nfour\r\nfive");
        assert_eq!(plain_text(&t), "one\ntwo\nthree\nfour\nfive\n");
    }

    #[test]
    fn an_empty_grid_gives_no_text() {
        assert_eq!(plain_text(&term_with(10, 3, 100, b"")), "");
        assert_eq!(plain_text(&term_with(10, 3, 100, b"  \r\n   \r\n")), "");
    }

    #[test]
    fn escape_sequences_and_colours_leave_only_the_text() {
        let t = term_with(
            20,
            3,
            10,
            b"\x1b[1;31mred\x1b[0m plain \x1b]0;title\x07\x1b[4munder\x1b[m",
        );
        assert_eq!(plain_text(&t), "red plain under\n");
    }

    #[test]
    fn rows_the_terminal_wrapped_are_one_line() {
        // 25 characters at 10 columns: three rows, one line. A hard line break stays one.
        let t = term_with(10, 6, 10, b"0123456789abcdefghijKLMNO\r\nnext   ");
        assert_eq!(plain_text(&t), "0123456789abcdefghijKLMNO\nnext\n");
    }

    #[test]
    fn a_wrapped_line_in_the_history_is_joined_too() {
        let mut bytes = b"0123456789abcdefghijKLMNO\r\n".to_vec();
        for i in 0..8 {
            bytes.extend_from_slice(format!("l{i}\r\n").as_bytes());
        }
        let t = term_with(10, 3, 100, &bytes);
        let text = plain_text(&t);
        assert!(
            text.starts_with("0123456789abcdefghijKLMNO\nl0\n"),
            "{text:?}"
        );
        assert!(text.ends_with("l7\n"), "{text:?}");
    }

    #[test]
    fn a_wide_character_comes_out_once_also_at_a_wrap() {
        let t = term_with(6, 4, 10, "ab\u{3042}\u{3044}\u{3046}\u{3048}x".as_bytes());
        assert_eq!(plain_text(&t), "ab\u{3042}\u{3044}\u{3046}\u{3048}x\n");
        let wide = term_with(10, 2, 10, "\u{65e5}\u{672c}\u{8a9e}".as_bytes());
        assert_eq!(plain_text(&wide), "\u{65e5}\u{672c}\u{8a9e}\n");
    }

    #[test]
    fn tidying_a_hundred_thousand_lines_costs_a_small_multiple_of_one_plain_pass() {
        use std::time::Instant;
        let raw: String = (0..100_000)
            .map(|i| format!("line {i} with some text and trailing blanks    \n"))
            .collect();
        let best = |f: &dyn Fn() -> usize| {
            (0..3)
                .map(|_| {
                    let t = Instant::now();
                    std::hint::black_box(f());
                    t.elapsed()
                })
                .min()
                .unwrap_or_default()
        };
        // One plain pass: trim every line and join, nothing else.
        let plain = best(&|| {
            raw.split('\n')
                .map(str::trim_end)
                .collect::<Vec<_>>()
                .join("\n")
                .len()
        });
        let tidied = best(&|| tidy(&raw).len());
        assert!(
            tidied <= plain * 40 + std::time::Duration::from_millis(5),
            "tidy {tidied:?} against a plain pass {plain:?}"
        );
        assert_eq!(tidy(&raw).lines().count(), 100_000);
    }

    #[test]
    fn blank_lines_in_the_middle_stay() {
        let t = term_with(10, 6, 10, b"a\r\n\r\nb");
        assert_eq!(plain_text(&t), "a\n\nb\n");
    }

    #[test]
    fn clearing_drops_the_history_and_keeps_the_screen() {
        let mut t = term_with(10, 3, 100, b"one\r\ntwo\r\nthree\r\nfour\r\nfive");
        assert_eq!(clear_scrollback(&mut t), Cleared::Lines(2));
        assert_eq!(t.history_size(), 0);
        assert_eq!(plain_text(&t), "three\nfour\nfive\n");
        assert_eq!(t.grid().display_offset(), 0);
    }

    #[test]
    fn clearing_while_scrolled_back_goes_to_the_bottom_and_drops_the_selection() {
        use alacritty_terminal::grid::Scroll;
        use alacritty_terminal::index::Side;
        use alacritty_terminal::selection::{Selection, SelectionType};
        let mut t = term_with(10, 3, 100, b"one\r\ntwo\r\nthree\r\nfour\r\nfive");
        t.scroll_display(Scroll::Top);
        let mut sel = Selection::new(
            SelectionType::Simple,
            Point::new(Line(-2), Column(0)),
            Side::Left,
        );
        sel.update(Point::new(Line(-1), Column(2)), Side::Right);
        t.selection = Some(sel);
        assert_eq!(clear_scrollback(&mut t), Cleared::Lines(2));
        assert!(t.selection.is_none(), "it pointed into the dropped rows");
        assert_eq!(t.grid().display_offset(), 0);
    }

    #[test]
    fn a_selection_on_the_screen_goes_too() {
        use alacritty_terminal::index::Side;
        use alacritty_terminal::selection::{Selection, SelectionType};
        let mut t = term_with(10, 3, 100, b"one\r\ntwo\r\nthree\r\nfour\r\nfive");
        t.selection = Some(Selection::new(
            SelectionType::Simple,
            Point::new(Line(0), Column(0)),
            Side::Left,
        ));
        clear_scrollback(&mut t);
        assert!(t.selection.is_none());
    }

    #[test]
    fn nothing_to_clear_without_history() {
        let mut t = term_with(10, 3, 100, b"one\r\ntwo");
        assert_eq!(clear_scrollback(&mut t), Cleared::Nothing);
        assert_eq!(plain_text(&t), "one\ntwo\n");
    }

    #[test]
    fn the_alternate_screen_is_left_alone() {
        let mut t = term_with(10, 3, 100, b"a\r\nb\r\nc\r\nd\r\n\x1b[?1049hfull");
        assert_eq!(clear_scrollback(&mut t), Cleared::AltScreen);
        let mut p: Processor = Processor::new();
        p.advance(&mut t, b"\x1b[?1049l");
        assert_eq!(
            t.history_size(),
            2,
            "the main screen's history is untouched"
        );
    }

    #[test]
    fn the_sequence_for_clearing_saved_lines_gives_the_same_grid() {
        let bytes: &[u8] = b"one\r\ntwo\r\nthree\r\nfour\r\nfive";
        let mut a = term_with(10, 3, 100, bytes);
        clear_scrollback(&mut a);
        let b = term_with(10, 3, 100, &[bytes, b"\x1b[3J"].concat());
        assert_eq!(plain_text(&a), plain_text(&b));
    }
}
