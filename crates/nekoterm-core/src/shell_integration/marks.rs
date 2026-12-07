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
use std::time::{Duration, Instant};

/// Most records kept per terminal.
pub const MAX_RECORDS: usize = 2000;

/// Most characters kept for a command's sticky prompt label.
pub const MAX_COMMAND_CHARS: usize = 256;

/// Minimum command duration before a badge is shown.
pub const DURATION_BADGE_THRESHOLD: Duration = Duration::from_secs(1);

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

/// What state transition a mark produced in [`MarkTracker::event_at_with_transition`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkTransition {
    None,
    PromptStarted,
    CommandStarted {
        command_seq: u64,
    },
    CommandFinished {
        command_seq: u64,
        exit: Option<i32>,
        duration: Option<Duration>,
    },
    OrphanCommandEnd {
        orphan_seq: u64,
        exit: Option<i32>,
    },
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
#[derive(Clone, Debug, PartialEq, Eq)]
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
    /// When the command started executing (OSC 133;C).
    pub started_at: Option<Instant>,
    /// When the command finished executing (OSC 133;D).
    pub finished_at: Option<Instant>,
    /// Elapsed execution time (`finished_at - started_at`).
    pub duration: Option<Duration>,
    /// Sanitized single-line command text captured at C, for sticky display.
    pub command: Option<String>,
    /// Strictly monotonic sequence assigned when C (`OutputStart`) is accepted.
    pub command_seq: Option<u64>,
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

    /// Execution duration of a finished command, if both C and D were observed.
    pub fn duration(&self) -> Option<Duration> {
        self.finished().then_some(self.duration).flatten()
    }

    /// Exact `(output_start, output_end)` positions for a finished command.
    pub fn output_span(&self) -> Option<(Pos, Pos)> {
        Some((self.output?, self.end?))
    }

    /// Last grid line holding output for a finished command (an `end` at column 0 belongs to the
    /// following prompt line, so the output ends on the row above unless `end == output`).
    /// Returns `None` for zero-output commands (`end <= output`).
    pub fn output_last_row(&self) -> Option<LineId> {
        let (out, end) = self.output_span()?;
        if end <= out {
            return None;
        }
        if end.col == 0 && end.line > out.line {
            Some(end.line - 1)
        } else {
            Some(end.line)
        }
    }

    /// `(prompt_row, output_start_row, output_end_row)` for a finished command block.
    pub fn row_span(&self) -> Option<(LineId, LineId, LineId)> {
        let out = self.output?;
        let last = self.output_last_row()?;
        Some((self.prompt.line, out.line, last))
    }
}

/// Format a command execution duration for display (`>= 1.0s` -> `"1.2s"`, `"2m 14s"`, `"1h 03m"`).
/// Returns `None` when below [`DURATION_BADGE_THRESHOLD`].
pub fn format_duration(d: Duration) -> Option<String> {
    if d < DURATION_BADGE_THRESHOLD {
        return None;
    }
    let tenths = (d.as_millis() + 50) / 100;
    if tenths < 600 {
        return Some(format!("{:.1}s", tenths as f64 / 10.0));
    }
    let secs = (tenths as u64 / 10).max(d.as_secs());
    if secs < 3600 {
        let mins = secs / 60;
        let rem = secs % 60;
        return Some(format!("{mins}m {rem:02}s"));
    }
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    Some(format!("{hours}h {mins:02}m"))
}

fn is_hidden_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
    )
}

/// Sanitize captured command text from untrusted terminal cells into a single bounded line.
pub fn sanitize_command(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_COMMAND_CHARS));
    let mut chars = 0usize;
    let mut prev_space = true;
    for c in raw.chars() {
        if is_hidden_format_char(c) {
            continue;
        }
        let ch = if c.is_control() || c.is_whitespace() {
            if prev_space {
                continue;
            }
            prev_space = true;
            ' '
        } else {
            prev_space = false;
            c
        };
        if chars >= MAX_COMMAND_CHARS {
            break;
        }
        out.push(ch);
        chars += 1;
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

#[derive(Debug, Default)]
pub struct MarkTracker {
    records: VecDeque<Record>,
    /// Strictly monotonic counter assigned on each accepted OSC 133;C. Never reset by `clear()`
    /// or `remap()`.
    next_command_seq: u64,
    /// Monotonic sequence number of the last accepted OSC 133;D that closed a command. Never
    /// reset by `clear()` or `remap()`.
    last_finished_seq: u64,
    /// Strictly monotonic counter assigned on each accepted orphan OSC 133;D (`OrphanCommandEnd`).
    /// Never reset by `clear()` or `remap()`.
    orphan_end_seq: u64,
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

    /// Monotonic sequence of the most recently started command (`0` if no C mark was accepted yet).
    pub fn last_started_seq(&self) -> u64 {
        self.next_command_seq
    }

    /// Monotonic sequence of the most recently finished command (`0` if no D mark closed a command yet).
    pub fn last_finished_seq(&self) -> u64 {
        self.last_finished_seq
    }

    /// Monotonic sequence of the most recently observed orphan D mark (`0` if none yet).
    pub fn last_orphan_end_seq(&self) -> u64 {
        self.orphan_end_seq
    }

    /// Look up a record by its monotonic `command_seq` (scans from newest).
    pub fn record_for_seq(&self, seq: u64) -> Option<&Record> {
        self.records
            .iter()
            .rev()
            .find(|r| r.command_seq == Some(seq))
    }

    pub fn clear(&mut self) {
        self.records.clear();
    }

    /// A mark arrived with the cursor at `pos`; `exit` is the status of a D.
    pub fn event(&mut self, kind: MarkKind, exit: Option<i32>, pos: Pos) {
        self.event_at(kind, exit, pos, Instant::now());
    }

    /// Like [`MarkTracker::event`] with an explicit timestamp (used by tests and callers).
    pub fn event_at(&mut self, kind: MarkKind, exit: Option<i32>, pos: Pos, now: Instant) {
        let _ = self.event_at_with_transition(kind, exit, pos, now);
    }

    /// Apply a mark at `now` and report the exact transition that occurred.
    pub fn event_at_with_transition(
        &mut self,
        kind: MarkKind,
        exit: Option<i32>,
        pos: Pos,
        now: Instant,
    ) -> MarkTransition {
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
                    started_at: None,
                    finished_at: None,
                    duration: None,
                    command: None,
                    command_seq: None,
                });
                while self.records.len() > MAX_RECORDS {
                    self.records.pop_front();
                }
                MarkTransition::PromptStarted
            }
            MarkKind::CommandStart => {
                if let Some(r) = self.records.back_mut()
                    && r.input.is_none()
                    && r.output.is_none()
                    && pos >= r.prompt
                {
                    r.input = Some(pos);
                }
                MarkTransition::None
            }
            MarkKind::OutputStart => {
                if let Some(r) = self.records.back_mut()
                    && r.output.is_none()
                    && pos >= r.input.unwrap_or(r.prompt)
                {
                    self.next_command_seq = self.next_command_seq.saturating_add(1);
                    let seq = self.next_command_seq;
                    r.output = Some(pos);
                    r.started_at = Some(now);
                    r.command_seq = Some(seq);
                    return MarkTransition::CommandStarted { command_seq: seq };
                }
                MarkTransition::None
            }
            MarkKind::CommandEnd => {
                if let Some(r) = self.records.back_mut() {
                    if let Some(out) = r.output
                        && r.end.is_none()
                        && pos >= out
                    {
                        r.end = Some(pos);
                        r.exit = exit;
                        r.finished_at = Some(now);
                        r.duration = r.started_at.map(|s| now.saturating_duration_since(s));
                        if let Some(seq) = r.command_seq {
                            self.last_finished_seq = seq;
                            return MarkTransition::CommandFinished {
                                command_seq: seq,
                                exit,
                                duration: r.duration,
                            };
                        }
                        self.orphan_end_seq = self.orphan_end_seq.saturating_add(1);
                        return MarkTransition::OrphanCommandEnd {
                            orphan_seq: self.orphan_end_seq,
                            exit,
                        };
                    }
                    if r.output.is_none() {
                        self.orphan_end_seq = self.orphan_end_seq.saturating_add(1);
                        return MarkTransition::OrphanCommandEnd {
                            orphan_seq: self.orphan_end_seq,
                            exit,
                        };
                    }
                    MarkTransition::None
                } else {
                    self.orphan_end_seq = self.orphan_end_seq.saturating_add(1);
                    MarkTransition::OrphanCommandEnd {
                        orphan_seq: self.orphan_end_seq,
                        exit,
                    }
                }
            }
        }
    }

    /// Attach sanitized command text to the most recent record (typically when C arrives).
    pub fn set_last_command(&mut self, raw: &str) {
        if let Some(r) = self.records.back_mut()
            && r.command.is_none()
        {
            let clean = sanitize_command(raw);
            if !clean.is_empty() {
                r.command = Some(clean);
            }
        }
    }

    /// Find the record whose prompt starts on `line`.
    pub fn record_at_prompt_row(&self, line: LineId) -> Option<&Record> {
        let idx = self.records.partition_point(|r| r.prompt.line < line);
        self.records.get(idx).filter(|r| r.prompt.line == line)
    }

    /// Find the finished command block whose span covers `line`.
    pub fn block_containing_row(&self, line: LineId) -> Option<&Record> {
        let idx = self.records.partition_point(|r| r.prompt.line <= line);
        let cand = idx.checked_sub(1).and_then(|i| self.records.get(i))?;
        let last = cand.output_last_row()?;
        (cand.prompt.line <= line && line <= last).then_some(cand)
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
                started_at: if output.is_some() { r.started_at } else { None },
                finished_at: if end.is_some() { r.finished_at } else { None },
                duration: if end.is_some() { r.duration } else { None },
                command: r.command,
                command_seq: if output.is_some() {
                    r.command_seq
                } else {
                    None
                },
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
        let r = &t.records()[0];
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
        let r = &t.records()[0];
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
        let r = &t.records()[0];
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
        let r = &t.records()[0];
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

    #[test]
    fn duration_and_row_spans_are_tracked_accurately() {
        let mut t = MarkTracker::new();
        let t0 = Instant::now();
        t.event_at(PromptStart, None, p(10), t0);
        t.event_at(CommandStart, None, Pos::new(10, 2), t0);
        t.set_last_command("cargo\t test \u{202e}--release\n");
        let t1 = t0 + Duration::from_millis(250);
        t.event_at(OutputStart, None, p(11), t1);
        let t2 = t1 + Duration::from_millis(2450);
        t.event_at(CommandEnd, Some(0), p(15), t2);

        let r = &t.records()[0];
        assert_eq!(r.duration(), Some(Duration::from_millis(2450)));
        assert_eq!(r.command.as_deref(), Some("cargo test --release"));
        assert_eq!(r.row_span(), Some((10, 11, 14)));
        assert_eq!(r.output_last_row(), Some(14));
        assert_eq!(t.record_at_prompt_row(10).map(|x| x.prompt.line), Some(10));
        assert_eq!(t.record_at_prompt_row(11), None);
        assert_eq!(t.block_containing_row(12).map(|x| x.prompt.line), Some(10));
        assert_eq!(t.block_containing_row(15), None);
    }

    #[test]
    fn format_duration_thresholds_and_units() {
        assert_eq!(format_duration(Duration::from_millis(999)), None);
        assert_eq!(
            format_duration(Duration::from_millis(1000)).as_deref(),
            Some("1.0s")
        );
        assert_eq!(
            format_duration(Duration::from_millis(1234)).as_deref(),
            Some("1.2s")
        );
        assert_eq!(
            format_duration(Duration::from_millis(59_960)).as_deref(),
            Some("1m 00s")
        );
        assert_eq!(
            format_duration(Duration::from_secs(134)).as_deref(),
            Some("2m 14s")
        );
        assert_eq!(
            format_duration(Duration::from_secs(3780)).as_deref(),
            Some("1h 03m")
        );
    }

    #[test]
    fn sanitize_command_strips_bidi_controls_and_bounds_length() {
        let dirty = format!(
            "ls \u{202e}foo\x07bar   {}",
            "x".repeat(MAX_COMMAND_CHARS + 50)
        );
        let clean = sanitize_command(&dirty);
        assert!(!clean.contains('\u{202e}'));
        assert!(!clean.contains('\x07'));
        assert!(clean.starts_with("ls foo bar "));
        assert_eq!(clean.chars().count(), MAX_COMMAND_CHARS);
    }

    #[test]
    fn zero_output_command_returns_none_for_output_last_row() {
        let mut t = MarkTracker::new();
        t.event(PromptStart, None, p(10));
        t.event(CommandStart, None, Pos::new(10, 2));
        t.event(OutputStart, None, p(11));
        t.event(CommandEnd, Some(0), p(11));

        let r = &t.records()[0];
        assert!(r.finished());
        assert_eq!(r.output_last_row(), None);
        assert_eq!(r.row_span(), None);
        assert_eq!(t.block_containing_row(11), None);
    }

    #[test]
    fn command_seq_is_strictly_monotonic_across_clear_and_remap() {
        let mut t = MarkTracker::new();
        let t0 = Instant::now();
        assert_eq!(t.last_started_seq(), 0);
        assert_eq!(t.last_finished_seq(), 0);

        assert_eq!(
            t.event_at_with_transition(PromptStart, None, p(1), t0),
            MarkTransition::PromptStarted
        );
        assert_eq!(
            t.event_at_with_transition(OutputStart, None, p(2), t0),
            MarkTransition::CommandStarted { command_seq: 1 }
        );
        assert_eq!(t.last_started_seq(), 1);
        assert_eq!(
            t.event_at_with_transition(CommandEnd, Some(0), p(4), t0 + Duration::from_millis(50)),
            MarkTransition::CommandFinished {
                command_seq: 1,
                exit: Some(0),
                duration: Some(Duration::from_millis(50)),
            }
        );
        assert_eq!(t.last_finished_seq(), 1);
        assert_eq!(t.records()[0].command_seq, Some(1));
        assert_eq!(t.record_for_seq(1).map(|r| r.prompt), Some(p(1)));

        // Duplicate CommandEnd yields None (not OrphanCommandEnd).
        assert_eq!(
            t.event_at_with_transition(CommandEnd, Some(0), p(5), t0),
            MarkTransition::None
        );

        // Clear resets records, NEVER next_command_seq or last_finished_seq.
        t.clear();
        assert!(t.is_empty());
        assert_eq!(t.last_started_seq(), 1);
        assert_eq!(t.last_finished_seq(), 1);

        // Next command gets seq 2.
        t.event_at_with_transition(PromptStart, None, p(10), t0);
        assert_eq!(
            t.event_at_with_transition(OutputStart, None, p(11), t0),
            MarkTransition::CommandStarted { command_seq: 2 }
        );
        // Remap keeps command_seq on surviving records and never resets counters.
        t.remap(|q| Some(Pos::new(q.line + 5, q.col)));
        assert_eq!(t.records()[0].command_seq, Some(2));
        assert_eq!(
            t.event_at_with_transition(CommandEnd, Some(7), p(18), t0),
            MarkTransition::CommandFinished {
                command_seq: 2,
                exit: Some(7),
                duration: Some(Duration::ZERO),
            }
        );
        assert_eq!(t.last_finished_seq(), 2);

        // Orphan D without C emits OrphanCommandEnd with strictly monotonic orphan_seq.
        t.event_at_with_transition(PromptStart, None, p(20), t0);
        assert_eq!(
            t.event_at_with_transition(CommandEnd, Some(3), p(21), t0),
            MarkTransition::OrphanCommandEnd {
                orphan_seq: 1,
                exit: Some(3),
            }
        );
        assert_eq!(t.last_orphan_end_seq(), 1);
        t.clear();
        assert_eq!(t.last_orphan_end_seq(), 1);
        t.event_at_with_transition(PromptStart, None, p(22), t0);
        assert_eq!(
            t.event_at_with_transition(CommandEnd, Some(0), p(23), t0),
            MarkTransition::OrphanCommandEnd {
                orphan_seq: 2,
                exit: Some(0),
            }
        );
        assert_eq!(t.last_orphan_end_seq(), 2);
    }
}
