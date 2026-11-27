//! What shell integration knows about one terminal, and how it is tied to the emulator's grid.
//!
//! The parsing and the mark state machine are in `nekoterm_core::shell_integration`; this file
//! gives marks their place in the scrollback. A mark's line is `Grid::scrolled_lines() + line`
//! (the patched emulator counts the lines that moved into history), which keeps its value while
//! the line scrolls, and which tells when the history limit dropped it
//! (`< scrolled - history_size`).
//!
//! State that has to stay in step with the grid, and what keeps it there:
//! * scrolling and trimming: the number above; records older than the oldest line are dropped by
//!   [`ShellState::sync`], which runs before every use;
//! * a reset (RIS): `Grid::epoch()` changes, [`ShellState::sync`] clears the marks;
//! * the alternate screen: it has a grid of its own with its own counters, so nothing here reads
//!   or writes marks while it is shown (`vim` and `less` neither create nor move marks);
//! * a resize: lines are renumbered by reflow, so [`Anchors`] are taken before it and the marks put
//!   back after it by logical line (counted from the cursor's), see [`Anchors`];
//! * a resize while the alternate screen is shown: the primary grid cannot be read then, so the
//!   marks are forgotten.

use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::{Term, TermMode};
use nekoterm_core::shell_integration::WorkingDir;
use nekoterm_core::shell_integration::marks::{LineId, MarkKind, MarkTracker, Pos};
use std::collections::HashMap;

/// Most bytes of output one "copy output of last command" takes.
pub const MAX_COPY_BYTES: usize = 1 << 20;

#[derive(Debug, Default)]
pub struct ShellState {
    /// The last directory the program reported (OSC 7 or 9;9). `None` until one arrives.
    pub cwd: Option<WorkingDir>,
    pub marks: MarkTracker,
    /// `Grid::epoch()` the marks were taken under.
    epoch: u64,
}

fn alt_screen<T>(term: &Term<T>) -> bool {
    term.mode().contains(TermMode::ALT_SCREEN)
}

fn scrolled<T>(term: &Term<T>) -> i64 {
    i64::try_from(term.grid().scrolled_lines()).unwrap_or(i64::MAX)
}

fn id_of_line<T>(term: &Term<T>, line: i64) -> Option<LineId> {
    scrolled(term).checked_add(line)
}

fn line_of_id<T>(term: &Term<T>, id: LineId) -> i64 {
    id.saturating_sub(scrolled(term))
}

fn history<T>(term: &Term<T>) -> usize {
    term.total_lines().saturating_sub(term.screen_lines())
}

impl ShellState {
    /// Bring the marks in step with the grid: forget them after a reset, drop the ones scrolled
    /// out of the history. `false` (and nothing done) while the alternate screen is shown.
    pub fn sync<T>(&mut self, term: &Term<T>) -> bool {
        if alt_screen(term) {
            return false;
        }
        let epoch = term.grid().epoch();
        if epoch != self.epoch {
            self.epoch = epoch;
            self.marks.clear();
        }
        let oldest = scrolled(term).saturating_sub(history(term) as i64);
        self.marks.trim_before(oldest);
        true
    }

    /// A mark arrived and the emulator has handled everything before it: record it at the cursor.
    pub fn mark<T>(&mut self, term: &Term<T>, kind: MarkKind, exit: Option<i32>) {
        if !self.sync(term) {
            return;
        }
        let cursor = term.grid().cursor.point;
        let Some(line) = id_of_line(term, i64::from(cursor.line.0)) else {
            return;
        };
        let col = u32::try_from(cursor.column.0).unwrap_or(u32::MAX);
        self.marks.event(kind, exit, Pos::new(line, col));
    }

    /// The prompt lines in the viewport, as (row, the command failed).
    pub fn gutter<T>(&mut self, term: &Term<T>) -> Vec<(usize, bool)> {
        if self.marks.is_empty() || !self.sync(term) {
            return Vec::new();
        }
        let offset = term.grid().display_offset() as i64;
        let rows = term.screen_lines() as i64;
        self.marks
            .records()
            .iter()
            .filter_map(|r| {
                let row = line_of_id(term, r.prompt.line) + offset;
                (0..rows)
                    .contains(&row)
                    .then_some((row as usize, r.failed()))
            })
            .collect()
    }

    /// Scroll the view to the previous (`back`) or next prompt, counted from the top line of the
    /// viewport. After the last prompt, "next" goes to the bottom. `false` when there is nowhere
    /// to go (no marks, the alternate screen, already at the first prompt).
    pub fn jump<T: EventListener>(&mut self, term: &mut Term<T>, back: bool) -> bool {
        if !self.sync(term) {
            return false;
        }
        let offset = term.grid().display_offset();
        let top = scrolled(term) - offset as i64;
        if back {
            let Some(id) = self.marks.prompt_before(top) else {
                return false;
            };
            show_at_top(term, id);
            true
        } else {
            match self.marks.prompt_after(top) {
                Some(id) => show_at_top(term, id),
                None if offset > 0 => term.scroll_display(Scroll::Bottom),
                None => return false,
            }
            true
        }
    }

    /// The text of the last command's output that ended, and whether it was cut at
    /// [`MAX_COPY_BYTES`]. `None` when there is none (or it scrolled out of the history).
    pub fn last_output<T>(&mut self, term: &Term<T>) -> Option<(String, bool)> {
        if !self.sync(term) {
            return None;
        }
        let (start, end) = self.marks.last_output()?;
        output_text(term, start, end)
    }

    /// Note where every mark is before a resize (see [`Anchors`]).
    pub fn anchors<T>(&mut self, term: &Term<T>) -> Option<Anchors> {
        if self.marks.is_empty() || !self.sync(term) {
            return None;
        }
        let starts = LogicalLines::of(term);
        let mut map = HashMap::new();
        for r in self.marks.records() {
            for pos in [Some(r.prompt), r.input, r.output, r.end]
                .into_iter()
                .flatten()
            {
                let row = line_of_id(term, pos.line);
                map.entry(pos)
                    .or_insert_with(|| starts.locate(row).map(|(k, within)| (k, within, pos.col)));
            }
        }
        Some(Anchors { map })
    }

    /// Put the marks back after a resize.
    pub fn restore<T>(&mut self, term: &Term<T>, anchors: Anchors) {
        let starts = LogicalLines::of(term);
        let cols = u32::try_from(term.columns().saturating_sub(1)).unwrap_or(0);
        self.marks.remap(|pos| {
            let (k, within, col) = (*anchors.map.get(&pos)?)?;
            let row = starts.row_of(k, within)?;
            Some(Pos::new(id_of_line(term, row)?, col.min(cols)))
        });
    }
}

/// Put the line numbered `id` at the top of the viewport (or the bottom when it is on the live
/// screen).
fn show_at_top<T: EventListener>(term: &mut Term<T>, id: LineId) {
    let line = line_of_id(term, id);
    let want = if line < 0 {
        usize::try_from(-line).unwrap_or(usize::MAX)
    } else {
        0
    };
    let have = term.grid().display_offset();
    let delta = i32::try_from(want as i64 - have as i64).unwrap_or(0);
    if delta != 0 {
        term.scroll_display(Scroll::Delta(delta));
    }
}

/// The wrapped rows of the text as logical lines, counted upward from the cursor's: the stable
/// way to find a mark again after a resize, which renumbers rows by reflow but keeps the lines of
/// text in order (and drops only blank rows below the cursor and the oldest history). Lists, for
/// the cursor's logical line and every one above it, the row it starts at and where it ends.
struct LogicalLines {
    /// Start row of logical line `k` (0 is the cursor's), decreasing.
    starts: Vec<i64>,
    /// Last row of the cursor's logical line.
    cursor_end: i64,
}

fn wrapped<T>(term: &Term<T>, row: i64) -> bool {
    let cols = term.columns();
    let Ok(row) = i32::try_from(row) else {
        return false;
    };
    cols > 0
        && term.grid()[Line(row)][Column(cols - 1)]
            .flags
            .contains(Flags::WRAPLINE)
}

impl LogicalLines {
    fn of<T>(term: &Term<T>) -> LogicalLines {
        let top = -(history(term) as i64);
        let screen_last = term.screen_lines() as i64 - 1;
        let cursor = i64::from(term.grid().cursor.point.line.0);
        let mut cursor_end = cursor;
        while cursor_end < screen_last && wrapped(term, cursor_end) {
            cursor_end += 1;
        }
        let mut starts = Vec::new();
        let mut row = cursor;
        loop {
            let mut s = row;
            while s > top && wrapped(term, s - 1) {
                s -= 1;
            }
            starts.push(s);
            if s <= top {
                break;
            }
            row = s - 1;
        }
        LogicalLines { starts, cursor_end }
    }

    /// (logical line, row within it) of `row`; `None` below the cursor's logical line or above
    /// the oldest row.
    fn locate(&self, row: i64) -> Option<(usize, usize)> {
        if row > self.cursor_end {
            return None;
        }
        // `starts` decreases: the first start at or above `row` is its line.
        let k = self.starts.partition_point(|&s| s > row);
        let start = *self.starts.get(k)?;
        Some((k, usize::try_from(row - start).ok()?))
    }

    /// The row `within` rows into logical line `k`, kept inside that line.
    fn row_of(&self, k: usize, within: usize) -> Option<i64> {
        let start = *self.starts.get(k)?;
        let end = if k == 0 {
            self.cursor_end
        } else {
            self.starts[k - 1] - 1
        };
        Some((start + i64::try_from(within).ok()?).min(end))
    }
}

/// Where each mark was, as (logical line from the cursor, row within it, column), taken before a
/// resize and used after it.
#[derive(Debug)]
pub struct Anchors {
    map: HashMap<Pos, Option<(usize, usize, u32)>>,
}

/// The text between two positions: from `start` to `end`, not including the end's line when it
/// is at its first column. Wrapped rows are joined, trailing blanks and trailing blank lines are
/// dropped, and the result is cut at [`MAX_COPY_BYTES`] (the flag says so).
fn output_text<T>(term: &Term<T>, start: Pos, end: Pos) -> Option<(String, bool)> {
    let first = line_of_id(term, start.line);
    let end_line = line_of_id(term, end.line);
    let top = -(history(term) as i64);
    let bottom = term.screen_lines() as i64 - 1;
    // The last row that holds output: the end's own row only when output ran up to a column of it.
    let last = if end.col == 0 { end_line - 1 } else { end_line };
    if first < top || last > bottom || first > bottom {
        return None;
    }
    let cols = term.columns();
    let mut out = String::new();
    let mut truncated = false;
    let mut row = first;
    while row <= last {
        let r = Line(i32::try_from(row).ok()?);
        let from = if row == first {
            (start.col as usize).min(cols)
        } else {
            0
        };
        let to = if row == end_line && end.col > 0 {
            (end.col as usize).min(cols)
        } else {
            cols
        };
        let line = &term.grid()[r];
        let mut text = String::new();
        for c in from..to {
            let cell: &Cell = &line[Column(c)];
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            text.push(if cell.c.is_control() { ' ' } else { cell.c });
            if let Some(z) = cell.zerowidth() {
                text.extend(z.iter().copied().filter(|c| !c.is_control()).take(8));
            }
        }
        let continues = wrapped(term, row) && row < last;
        if !continues {
            let trimmed = text.trim_end_matches(' ').len();
            text.truncate(trimmed);
        }
        out.push_str(&text);
        if !continues {
            out.push('\n');
        }
        if out.len() > MAX_COPY_BYTES {
            let mut cut = MAX_COPY_BYTES;
            while !out.is_char_boundary(cut) {
                cut -= 1;
            }
            out.truncate(cut);
            truncated = true;
            break;
        }
        row += 1;
    }
    let trimmed = out.trim_end_matches('\n').len();
    out.truncate(trimmed);
    Some((out, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::term::Config;
    use alacritty_terminal::vte::ansi::Processor;
    use nekoterm_core::shell_integration::OscScanner;
    use nekoterm_core::shell_integration::ShellEvent;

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

    /// An emulator with a mark tracker fed the same way the app feeds it.
    struct Rig {
        term: Term<VoidListener>,
        proc: Processor,
        scan: OscScanner,
        st: ShellState,
    }

    impl Rig {
        fn new(cols: usize, rows: usize, history: usize) -> Rig {
            let config = Config {
                scrolling_history: history,
                ..Config::default()
            };
            Rig {
                term: Term::new(config, &Dims(cols, rows), VoidListener),
                proc: Processor::new(),
                scan: OscScanner::new("box"),
                st: ShellState::default(),
            }
        }

        fn feed(&mut self, bytes: &[u8]) {
            let mut rest = bytes;
            while !rest.is_empty() {
                let (n, ev) = self.scan.scan(rest);
                self.proc.advance(&mut self.term, &rest[..n]);
                match ev {
                    Some(ShellEvent::Mark { kind, exit }) => self.st.mark(&self.term, kind, exit),
                    Some(ShellEvent::Cwd(w)) => self.st.cwd = Some(w),
                    None => {}
                }
                rest = &rest[n..];
            }
        }

        /// A prompt, a command that prints `out_lines` lines, and the end with `exit`.
        fn command(&mut self, tag: &str, out_lines: usize, exit: i32) {
            self.feed(format!("\x1b]133;A\x07$ \x1b]133;B\x07{tag}\r\n\x1b]133;C\x07").as_bytes());
            for i in 0..out_lines {
                self.feed(format!("{tag}-out-{i}\r\n").as_bytes());
            }
            self.feed(format!("\x1b]133;D;{exit}\x07").as_bytes());
        }

        fn resize(&mut self, cols: usize, rows: usize) {
            let anchors = self.st.anchors(&self.term);
            self.term.resize(Dims(cols, rows));
            if let Some(a) = anchors {
                self.st.restore(&self.term, a);
            }
        }

        /// The text of the row the nth record's prompt is on.
        fn prompt_row_text(&mut self, n: usize) -> String {
            let id = self.st.marks.records()[n].prompt.line;
            let line = line_of_id(&self.term, id);
            let row = &self.term.grid()[Line(line as i32)];
            (0..self.term.columns())
                .map(|c| row[Column(c)].c)
                .collect::<String>()
                .trim_end()
                .to_string()
        }

        fn top_text(&self) -> String {
            let off = self.term.grid().display_offset() as i32;
            let row = &self.term.grid()[Line(-off)];
            (0..self.term.columns())
                .map(|c| row[Column(c)].c)
                .collect::<String>()
                .trim_end()
                .to_string()
        }
    }

    #[test]
    fn marks_follow_their_lines_while_the_screen_scrolls_into_history() {
        let mut r = Rig::new(40, 6, 100);
        r.command("one", 2, 0);
        r.command("two", 8, 1);
        r.command("three", 1, 0);
        assert_eq!(r.st.marks.records().len(), 3);
        assert_eq!(r.prompt_row_text(0), "$ one");
        assert_eq!(r.prompt_row_text(1), "$ two");
        assert_eq!(r.prompt_row_text(2), "$ three");
        assert!(r.st.marks.records()[1].failed());
    }

    #[test]
    fn marks_stay_right_after_the_history_limit_dropped_old_lines() {
        // 6 rows and 10 lines of history: after 40 commands only the last few are still there.
        let mut r = Rig::new(30, 6, 10);
        for i in 0..40 {
            r.command(&format!("c{i}"), 1, 0);
        }
        let recs = r.st.marks.records().len();
        assert!(
            (2..=8).contains(&recs),
            "only what the history holds: {recs}"
        );
        let last = recs - 1;
        assert_eq!(r.prompt_row_text(last), "$ c39");
        assert_eq!(r.prompt_row_text(0), format!("$ c{}", 40 - recs));
        assert!(r.st.sync(&r.term));
        assert_eq!(
            r.st.marks.records().len(),
            recs,
            "a second sync changes nothing"
        );
    }

    #[test]
    fn the_alternate_screen_creates_and_moves_no_marks() {
        let mut r = Rig::new(30, 6, 100);
        r.command("one", 2, 0);
        let before: Vec<_> = r.st.marks.records().iter().copied().collect();
        // vim: enter, draw, send marks of its own, scroll a lot, leave
        r.feed(b"\x1b[?1049h");
        r.feed(b"\x1b]133;A\x07\x1b]133;C\x07\x1b]133;D;1\x07");
        for _ in 0..50 {
            r.feed(b"line\r\n");
        }
        assert!(
            r.st.gutter(&r.term).is_empty(),
            "no gutter while it is shown"
        );
        assert!(
            !r.st.jump(&mut r.term, true),
            "no jumping inside a full-screen program"
        );
        r.feed(b"\x1b[?1049l");
        let after: Vec<_> = r.st.marks.records().iter().copied().collect();
        assert_eq!(before, after);
        assert_eq!(
            r.prompt_row_text(0),
            "$ one",
            "the line numbers still match"
        );
    }

    #[test]
    fn a_reset_forgets_the_marks() {
        let mut r = Rig::new(30, 6, 100);
        r.command("one", 12, 0);
        assert!(!r.st.marks.is_empty());
        r.feed(b"\x1bc");
        assert!(r.st.sync(&r.term));
        assert!(r.st.marks.is_empty());
        // and new ones work
        r.command("two", 1, 0);
        assert_eq!(r.st.marks.records().len(), 1);
        assert_eq!(r.prompt_row_text(0), "$ two");
    }

    #[test]
    fn clearing_the_saved_lines_drops_marks_that_were_in_them() {
        let mut r = Rig::new(30, 6, 100);
        r.command("one", 12, 0);
        r.command("two", 1, 0);
        r.feed(b"\x1b[3J");
        assert!(r.st.sync(&r.term));
        let rows: Vec<_> = r.st.marks.records().iter().map(|m| m.prompt.line).collect();
        // what is left is on the live screen
        for id in rows {
            assert!(line_of_id(&r.term, id) >= 0);
        }
    }

    #[test]
    fn jumping_between_prompts_scrolls_the_view() {
        let mut r = Rig::new(30, 6, 200);
        for i in 0..6 {
            r.command(&format!("c{i}"), 9, 0);
        }
        assert_eq!(r.term.grid().display_offset(), 0);
        assert!(r.st.jump(&mut r.term, true));
        assert!(r.top_text().starts_with("$ c"), "{}", r.top_text());
        let a = r.top_text();
        assert!(r.st.jump(&mut r.term, true));
        let b = r.top_text();
        assert_ne!(a, b);
        assert!(r.st.jump(&mut r.term, false));
        assert_eq!(r.top_text(), a, "next goes back to the one before");
        // all the way up, then no further
        while r.st.jump(&mut r.term, true) {}
        assert_eq!(r.top_text(), "$ c0");
        assert!(!r.st.jump(&mut r.term, true));
        // all the way down: the last next goes to the bottom
        while r.st.jump(&mut r.term, false) {}
        assert_eq!(r.term.grid().display_offset(), 0);
    }

    #[test]
    fn gutter_rows_are_the_prompt_lines_in_view_and_move_with_scrolling() {
        let mut r = Rig::new(30, 8, 200);
        r.command("a", 1, 0);
        r.command("b", 1, 7);
        r.feed(b"\x1b]133;A\x07$ ");
        let g = r.st.gutter(&r.term);
        assert_eq!(g.len(), 3);
        assert_eq!(g[0], (0, false));
        assert_eq!(g[1], (2, true), "the failed command's prompt is marked");
        assert_eq!(g[2], (4, false));
        // Output pushes the first prompts into the history and out of the gutter.
        for i in 0..10 {
            r.feed(format!("more{i}\r\n").as_bytes());
        }
        let g = r.st.gutter(&r.term);
        assert!(g.iter().all(|(row, _)| *row < 8));
        let failed_row = g.iter().find(|(_, f)| *f).map(|(row, _)| *row);
        assert_eq!(failed_row, None, "the failed prompt scrolled out of view");
        // Scrolling back by 6 lines brings it into view, one row lower for every line scrolled.
        r.term.scroll_display(Scroll::Delta(6));
        let g = r.st.gutter(&r.term);
        let failed_row = g.iter().find(|(_, f)| *f).map(|(row, _)| *row);
        let first = r.st.marks.records()[1].prompt.line;
        let want = line_of_id(&r.term, first) + 6;
        assert_eq!(failed_row, Some(want as usize));
        assert!(!r.top_text().is_empty());
    }

    #[test]
    fn copy_last_output_gives_the_text_between_c_and_d() {
        let mut r = Rig::new(30, 6, 100);
        r.command("one", 2, 0);
        r.command("two", 3, 0);
        let (text, cut) = r.st.last_output(&r.term).expect("output");
        assert_eq!(text, "two-out-0\ntwo-out-1\ntwo-out-2");
        assert!(!cut);
    }

    #[test]
    fn copy_last_output_reaches_into_the_scrollback_and_joins_wrapped_lines() {
        let mut r = Rig::new(10, 4, 100);
        r.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07x\r\n\x1b]133;C\x07");
        r.feed(b"0123456789abcdefghij\r\n");
        for i in 0..10 {
            r.feed(format!("l{i}\r\n").as_bytes());
        }
        r.feed(b"\x1b]133;D;0\x07");
        let (text, _) = r.st.last_output(&r.term).expect("output");
        assert!(text.starts_with("0123456789abcdefghij\nl0\n"), "{text:?}");
        assert!(text.ends_with("l9"), "{text:?}");
    }

    #[test]
    fn copy_last_output_without_a_finished_command_is_none() {
        let mut r = Rig::new(30, 6, 100);
        assert!(r.st.last_output(&r.term).is_none());
        r.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07x\r\n\x1b]133;C\x07running\r\n");
        assert!(r.st.last_output(&r.term).is_none());
    }

    #[test]
    fn output_that_scrolled_out_of_the_history_is_none() {
        let mut r = Rig::new(30, 4, 5);
        r.command("one", 1, 0);
        for i in 0..30 {
            r.feed(format!("noise{i}\r\n").as_bytes());
        }
        assert!(r.st.last_output(&r.term).is_none());
        assert!(r.st.marks.is_empty());
    }

    #[test]
    fn a_huge_output_is_cut() {
        let mut r = Rig::new(200, 10, 20_000);
        r.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07x\r\n\x1b]133;C\x07");
        let line = format!("{}\r\n", "y".repeat(190));
        for _ in 0..7000 {
            r.feed(line.as_bytes());
        }
        r.feed(b"\x1b]133;D;0\x07");
        let (text, cut) = r.st.last_output(&r.term).expect("output");
        assert!(cut);
        assert!(text.len() <= MAX_COPY_BYTES);
    }

    #[test]
    fn marks_survive_a_resize_that_reflows_the_text() {
        let mut r = Rig::new(40, 8, 200);
        r.command("alpha", 3, 0);
        // a long line that wraps at 20 columns but not at 40
        r.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        r.feed(b"this is a rather long command line text\r\n\x1b]133;C\x07out\r\n\x1b]133;D;1\x07");
        r.command("omega", 2, 0);
        for (cols, rows) in [(20, 8), (13, 5), (40, 8), (60, 12), (25, 3)] {
            r.resize(cols, rows);
            assert!(r.st.sync(&r.term));
            for (n, want) in [(0, "$ alpha"), (2, "$ omega")] {
                if r.st.marks.records().len() > n {
                    let got = r.prompt_row_text(n);
                    // the prompt row starts the text; a narrow screen can cut the line
                    assert!(
                        want.starts_with(got.as_str())
                            || got.starts_with(&want[..want.len().min(got.len())]),
                        "{cols}x{rows}: record {n} is on {got:?}, wanted {want:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_resize_keeps_the_marks_on_the_same_text_when_the_screen_gets_shorter_or_taller() {
        let mut r = Rig::new(40, 10, 200);
        r.command("alpha", 4, 0);
        r.command("beta", 4, 3);
        r.command("gamma", 4, 0);
        let want: Vec<_> = (0..3).map(|n| r.prompt_row_text(n)).collect();
        for (cols, rows) in [(40, 5), (40, 20), (40, 7), (40, 10)] {
            r.resize(cols, rows);
            let got: Vec<_> = (0..r.st.marks.records().len())
                .map(|n| r.prompt_row_text(n))
                .collect();
            assert_eq!(got, want, "{cols}x{rows}");
        }
        assert!(r.st.marks.records()[1].failed());
    }

    #[test]
    fn hostile_input_does_not_break_the_state() {
        let mut r = Rig::new(30, 6, 50);
        let mut junk = Vec::new();
        for i in 0..2000u32 {
            junk.extend_from_slice(b"\x1b]133;");
            junk.push(b"ABCDX;"[(i % 6) as usize]);
            junk.extend_from_slice(b"\x07\x1b[2J\x1b[H");
            junk.extend_from_slice(format!("{i}\r\n").as_bytes());
        }
        r.feed(&junk);
        assert!(r.st.sync(&r.term));
        assert!(r.st.marks.records().len() <= nekoterm_core::shell_integration::marks::MAX_RECORDS);
        let _ = r.st.gutter(&r.term);
        let _ = r.st.last_output(&r.term);
    }
}
