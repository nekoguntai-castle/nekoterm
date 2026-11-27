//! Command marks: where the prompts and the commands' output are in the scrollback, from the
//! OSC 133 marks a shell sends (A: prompt starts, B: the command line starts, C: the command's
//! output starts, D: the command ended, with its exit status).
//!
//! A position is a [`Pos`]: a line number that does not change while the line scrolls (the caller
//! derives it from the emulator, see `Grid::scrolled_lines`) and a column. The tracker keeps a
//! bounded list of [`Record`]s, one per prompt, and is a plain state machine: it never looks at
//! the terminal, so every ordering of marks a program could send is covered by tests.
//!
//! Rules (each has a test):
//! * A mark that does not fit the current record is ignored, never guessed at: B and C need an
//!   open record (an A before them) and happen once; D needs a C.
//! * A new prompt (A) replaces the previous record when that one never ran a command (a prompt
//!   that was drawn again, or abandoned with Ctrl+C), so there is one record per command plus the
//!   prompt being typed at. A record whose command was started but never ended (the program was
//!   killed, or the shell does not send D) is kept as it is, with no exit status.
//! * A prompt at a line at or above the last record's removes the records from that line down:
//!   the screen was cleared or redrawn over them.
//! * The list holds at most [`MAX_RECORDS`] records; the oldest go first. The caller also drops
//!   the records the scrollback no longer holds ([`MarkTracker::trim_before`]).

use std::collections::VecDeque;

/// Most records kept per terminal.
pub const MAX_RECORDS: usize = 2000;

/// A line that keeps its number while it scrolls. Signed: a resize that reflows the text can put
/// lines above the number the counter started from.
pub type LineId = i64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkKind {
    /// A: the prompt starts.
    PromptStart,
    /// B: the prompt ended, the command line starts.
    CommandStart,
    /// C: the command's output starts.
    OutputStart,
    /// D: the command ended.
    CommandEnd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pos {
    pub line: LineId,
    pub col: u32,
}

impl Pos {
    pub fn new(line: LineId, col: u32) -> Pos {
        Pos { line, col }
    }
}

/// One prompt and what came of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Record {
    pub prompt: Pos,
    /// Where the command line starts.
    pub input: Option<Pos>,
    /// Where the output starts (the command ran).
    pub output: Option<Pos>,
    /// Where the command ended.
    pub end: Option<Pos>,
    /// The exit status the shell reported at the end.
    pub exit: Option<i32>,
}

impl Record {
    /// The command ended with a status other than 0.
    pub fn failed(&self) -> bool {
        self.end.is_some() && self.exit.is_some_and(|c| c != 0)
    }

    /// The command ran and ended: its output is between `output` and `end`.
    pub fn finished(&self) -> bool {
        self.output.is_some() && self.end.is_some()
    }
}

#[derive(Debug, Default)]
pub struct MarkTracker {
    records: VecDeque<Record>,
}

impl MarkTracker {
    pub fn new() -> MarkTracker {
        MarkTracker::default()
    }

    pub fn records(&self) -> &VecDeque<Record> {
        &self.records
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn clear(&mut self) {
        self.records.clear();
    }

    /// A mark arrived with the cursor at `pos`; `exit` is the status of a D.
    pub fn event(&mut self, kind: MarkKind, exit: Option<i32>, pos: Pos) {
        match kind {
            MarkKind::PromptStart => {
                while self
                    .records
                    .back()
                    .is_some_and(|r| r.prompt.line >= pos.line)
                {
                    self.records.pop_back();
                }
                // The previous prompt never ran anything: this one replaces it.
                if self.records.back().is_some_and(|r| r.output.is_none()) {
                    self.records.pop_back();
                }
                self.records.push_back(Record {
                    prompt: pos,
                    input: None,
                    output: None,
                    end: None,
                    exit: None,
                });
                while self.records.len() > MAX_RECORDS {
                    self.records.pop_front();
                }
            }
            MarkKind::CommandStart => {
                if let Some(r) = self.records.back_mut()
                    && r.input.is_none()
                    && r.output.is_none()
                    && pos >= r.prompt
                {
                    r.input = Some(pos);
                }
            }
            MarkKind::OutputStart => {
                if let Some(r) = self.records.back_mut()
                    && r.output.is_none()
                    && pos >= r.input.unwrap_or(r.prompt)
                {
                    r.output = Some(pos);
                }
            }
            MarkKind::CommandEnd => {
                if let Some(r) = self.records.back_mut()
                    && let Some(out) = r.output
                    && r.end.is_none()
                    && pos >= out
                {
                    r.end = Some(pos);
                    r.exit = exit;
                }
            }
        }
    }

    /// Forget the records whose prompt is above `oldest` (the oldest line the scrollback still
    /// holds).
    pub fn trim_before(&mut self, oldest: LineId) {
        while self.records.front().is_some_and(|r| r.prompt.line < oldest) {
            self.records.pop_front();
        }
    }

    /// The nearest prompt line above `line`.
    pub fn prompt_before(&self, line: LineId) -> Option<LineId> {
        self.records
            .iter()
            .rev()
            .map(|r| r.prompt.line)
            .find(|&l| l < line)
    }

    /// The nearest prompt line below `line`.
    pub fn prompt_after(&self, line: LineId) -> Option<LineId> {
        self.records
            .iter()
            .map(|r| r.prompt.line)
            .find(|&l| l > line)
    }

    /// The last command that ran and ended: where its output starts and ends.
    pub fn last_output(&self) -> Option<(Pos, Pos)> {
        self.records
            .iter()
            .rev()
            .find(|r| r.finished())
            .and_then(|r| Some((r.output?, r.end?)))
    }

    /// Replace every position by `f(position)` after the lines were renumbered (a resize that
    /// reflowed the text). A record whose prompt has no new position is dropped; any other
    /// position without one is forgotten (and a record that loses its output start or end no
    /// longer counts as having run or ended).
    pub fn remap(&mut self, mut f: impl FnMut(Pos) -> Option<Pos>) {
        let old = std::mem::take(&mut self.records);
        for r in old {
            let Some(prompt) = f(r.prompt) else { continue };
            let input = r.input.and_then(&mut f);
            let output = r.output.and_then(&mut f);
            let end = if output.is_some() {
                r.end.and_then(&mut f)
            } else {
                None
            };
            self.records.push_back(Record {
                prompt,
                input,
                output,
                end,
                exit: if end.is_some() { r.exit } else { None },
            });
        }
        // Positions that no longer keep their order (a mapping that merged lines) are not
        // trusted: keep the ones that do.
        let mut last: Option<LineId> = None;
        self.records.retain(|r| {
            let ok = last.is_none_or(|l| r.prompt.line > l);
            if ok {
                last = Some(r.prompt.line);
            }
            ok
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use MarkKind::*;

    fn p(line: i64) -> Pos {
        Pos::new(line, 0)
    }

    /// A whole command: prompt at `a`, command at `a`, output at `a + 1`, end at `end`.
    fn command(t: &mut MarkTracker, a: i64, end: i64, exit: i32) {
        t.event(PromptStart, None, p(a));
        t.event(CommandStart, None, Pos::new(a, 2));
        t.event(OutputStart, None, p(a + 1));
        t.event(CommandEnd, Some(exit), p(end));
    }

    #[test]
    fn a_normal_sequence_makes_one_record() {
        let mut t = MarkTracker::new();
        command(&mut t, 10, 13, 0);
        let r = t.records()[0];
        assert_eq!(r.prompt, p(10));
        assert_eq!(r.input, Some(Pos::new(10, 2)));
        assert_eq!(r.output, Some(p(11)));
        assert_eq!(r.end, Some(p(13)));
        assert_eq!(r.exit, Some(0));
        assert!(r.finished() && !r.failed());
        assert_eq!(t.last_output(), Some((p(11), p(13))));
    }

    #[test]
    fn a_non_zero_status_is_a_failure_and_an_unknown_one_is_not() {
        let mut t = MarkTracker::new();
        command(&mut t, 1, 3, 2);
        assert!(t.records()[0].failed());
        t.event(PromptStart, None, p(4));
        t.event(OutputStart, None, p(5));
        t.event(CommandEnd, None, p(6));
        assert!(!t.records()[1].failed(), "no status, no red mark");
    }

    #[test]
    fn marks_before_any_prompt_are_ignored() {
        let mut t = MarkTracker::new();
        t.event(CommandStart, None, p(1));
        t.event(OutputStart, None, p(2));
        t.event(CommandEnd, Some(1), p(3));
        assert!(t.is_empty());
    }

    #[test]
    fn an_end_without_output_start_is_ignored() {
        // An empty command line: the shell sends D (the status of the one before) at the next prompt.
        let mut t = MarkTracker::new();
        t.event(PromptStart, None, p(1));
        t.event(CommandStart, None, Pos::new(1, 2));
        t.event(CommandEnd, Some(1), p(2));
        assert_eq!(t.records()[0].end, None);
        assert!(!t.records()[0].failed());
    }

    #[test]
    fn a_prompt_that_ran_nothing_is_replaced_by_the_next() {
        let mut t = MarkTracker::new();
        command(&mut t, 1, 3, 0);
        t.event(PromptStart, None, p(4));
        t.event(PromptStart, None, p(5)); // Ctrl+C at the prompt
        t.event(PromptStart, None, p(6));
        assert_eq!(t.records().len(), 2);
        assert_eq!(t.records()[1].prompt, p(6));
    }

    #[test]
    fn a_prompt_drawn_again_on_the_same_line_is_one_record() {
        let mut t = MarkTracker::new();
        t.event(PromptStart, None, p(7));
        t.event(PromptStart, None, p(7));
        assert_eq!(t.records().len(), 1);
    }

    #[test]
    fn a_command_that_never_ended_is_kept_when_the_next_prompt_comes() {
        let mut t = MarkTracker::new();
        t.event(PromptStart, None, p(1));
        t.event(OutputStart, None, p(2));
        // the program was killed, the shell sends no D
        t.event(PromptStart, None, p(9));
        assert_eq!(t.records().len(), 2);
        assert_eq!(t.records()[0].end, None);
        assert_eq!(t.last_output(), None, "an output with no end is not copied");
    }

    #[test]
    fn duplicates_do_not_move_what_was_marked_first() {
        let mut t = MarkTracker::new();
        t.event(PromptStart, None, p(1));
        t.event(CommandStart, None, Pos::new(1, 2));
        t.event(CommandStart, None, Pos::new(1, 9));
        t.event(OutputStart, None, p(2));
        t.event(OutputStart, None, p(5));
        t.event(CommandEnd, Some(0), p(6));
        t.event(CommandEnd, Some(9), p(8));
        let r = t.records()[0];
        assert_eq!(r.input, Some(Pos::new(1, 2)));
        assert_eq!(r.output, Some(p(2)));
        assert_eq!((r.end, r.exit), (Some(p(6)), Some(0)));
    }

    #[test]
    fn a_mark_before_its_own_prompt_is_ignored() {
        let mut t = MarkTracker::new();
        t.event(PromptStart, None, p(10));
        t.event(OutputStart, None, p(3));
        t.event(CommandStart, None, p(3));
        assert_eq!(t.records()[0].output, None);
        assert_eq!(t.records()[0].input, None);
    }

    #[test]
    fn a_prompt_above_the_last_one_removes_what_it_drew_over() {
        let mut t = MarkTracker::new();
        command(&mut t, 10, 12, 0);
        command(&mut t, 20, 22, 0);
        command(&mut t, 30, 32, 1);
        // the screen was cleared and the cursor is at line 15 again
        t.event(PromptStart, None, p(15));
        let lines: Vec<_> = t.records().iter().map(|r| r.prompt.line).collect();
        assert_eq!(lines, vec![10, 15]);
    }

    #[test]
    fn the_list_is_bounded_and_the_oldest_go_first() {
        let mut t = MarkTracker::new();
        for i in 0..(MAX_RECORDS as i64 + 50) {
            command(&mut t, i * 4, i * 4 + 2, 0);
        }
        assert_eq!(t.records().len(), MAX_RECORDS);
        assert_eq!(t.records().front().map(|r| r.prompt.line), Some(50 * 4));
    }

    #[test]
    fn trimming_with_the_scrollback_drops_records_above_the_oldest_line() {
        let mut t = MarkTracker::new();
        command(&mut t, 10, 12, 0);
        command(&mut t, 20, 22, 0);
        t.trim_before(10);
        assert_eq!(t.records().len(), 2);
        t.trim_before(11);
        assert_eq!(t.records().len(), 1);
        t.trim_before(21);
        assert!(t.is_empty());
        assert_eq!(t.last_output(), None);
    }

    #[test]
    fn finding_the_neighbouring_prompts() {
        let mut t = MarkTracker::new();
        command(&mut t, 10, 12, 0);
        command(&mut t, 20, 22, 0);
        command(&mut t, 30, 32, 0);
        assert_eq!(t.prompt_before(30), Some(20));
        assert_eq!(t.prompt_before(31), Some(30));
        assert_eq!(t.prompt_before(10), None);
        assert_eq!(t.prompt_after(10), Some(20));
        assert_eq!(t.prompt_after(15), Some(20));
        assert_eq!(t.prompt_after(30), None);
    }

    #[test]
    fn the_last_output_is_the_last_command_that_ended() {
        let mut t = MarkTracker::new();
        command(&mut t, 10, 14, 0);
        command(&mut t, 20, 23, 1);
        t.event(PromptStart, None, p(30));
        t.event(OutputStart, None, p(31)); // running now
        assert_eq!(t.last_output(), Some((p(21), p(23))));
    }

    #[test]
    fn remap_moves_every_position_and_drops_what_has_no_place() {
        let mut t = MarkTracker::new();
        command(&mut t, 10, 12, 0);
        command(&mut t, 20, 22, 1);
        t.remap(|q| (q.line >= 20).then(|| Pos::new(q.line - 5, q.col)));
        assert_eq!(t.records().len(), 1);
        let r = t.records()[0];
        assert_eq!(r.prompt, p(15));
        assert_eq!(r.output, Some(p(16)));
        assert_eq!(r.end, Some(p(17)));
        assert!(r.failed());
    }

    #[test]
    fn a_record_that_loses_its_output_start_loses_its_end_too() {
        let mut t = MarkTracker::new();
        command(&mut t, 10, 12, 1);
        t.remap(|q| (q.line != 11).then_some(q));
        let r = t.records()[0];
        assert_eq!((r.output, r.end, r.exit), (None, None, None));
        assert!(!r.failed());
    }

    #[test]
    fn remap_keeps_only_records_that_stay_in_order() {
        let mut t = MarkTracker::new();
        command(&mut t, 10, 12, 0);
        command(&mut t, 20, 22, 0);
        // a mapping that sends both prompts to the same line
        t.remap(|q| Some(Pos::new(q.line / 100, q.col)));
        assert_eq!(t.records().len(), 1);
    }
}
