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
use alacritty_terminal::vte::ansi::Processor;
use nekoterm_core::platform::Foreground;
use nekoterm_core::shell_integration::WorkingDir;
use nekoterm_core::shell_integration::marks::{
    LineId, MarkKind, MarkTracker, MarkTransition, Pos, Record, format_duration,
};
use nekoterm_core::shell_integration::{OscScanner, ShellEvent};
use std::collections::HashMap;

/// Begin synchronized update (mode 2026), as a program sends it.
const BEGIN_SYNC: &[u8] = b"\x1b[?2026h";

/// Feed `data` to the emulator in pieces that end right after each shell-integration sequence and
/// hand the event to `on_event` when the emulator's cursor is where the program was when it sent
/// it.
///
/// Inside a synchronized update (mode 2026) the processor holds the bytes back until the update
/// ends, so at a mark the cursor would still be where it was before the whole block. A mark
/// therefore flushes what is held (the update ends early), is applied, and the update is begun
/// again: the program's block stays one block for everything after the mark, and the mark lands
/// on the row it was printed on.
#[cfg_attr(not(test), allow(dead_code))]
pub fn feed<T: EventListener>(
    processor: &mut Processor,
    scanner: &mut OscScanner,
    term: &mut Term<T>,
    data: &[u8],
    mut on_event: impl FnMut(&Term<T>, ShellEvent),
) {
    let mut rest = data;
    while !rest.is_empty() {
        let (n, event) = scanner.scan(rest);
        processor.advance(term, &rest[..n]);
        match event {
            Some(ev @ ShellEvent::Mark { .. }) if processor.sync_bytes_count() > 0 => {
                processor.stop_sync(term);
                on_event(term, ev);
                processor.advance(term, BEGIN_SYNC);
            }
            Some(ev) => on_event(term, ev),
            None => {}
        }
        rest = &rest[n..];
    }
}

/// Feed a pre-scanned byte slice and its optional trailing event to the emulator, flushing any
/// active synchronized update (mode 2026) around marks/graphics so cursor positions stay exact.
pub fn advance_with_sync<T: EventListener, E>(
    processor: &mut Processor,
    term: &mut Term<T>,
    data: &[u8],
    event: Option<E>,
    needs_sync_flush: bool,
    on_event: impl FnOnce(&mut Processor, &mut Term<T>, E),
) {
    if !data.is_empty() {
        processor.advance(term, data);
    }
    if let Some(ev) = event {
        if needs_sync_flush && processor.sync_bytes_count() > 0 {
            processor.stop_sync(term);
            on_event(processor, term, ev);
            processor.advance(term, BEGIN_SYNC);
        } else {
            on_event(processor, term, ev);
        }
    }
}

/// Begin synchronized update (mode 2026) on `processor` and `term`.
pub fn begin_sync<T: EventListener>(processor: &mut Processor, term: &mut Term<T>) {
    processor.advance(term, BEGIN_SYNC);
}

/// Most bytes of output one "copy output of last command" takes.
pub const MAX_COPY_BYTES: usize = 1 << 20;

/// A directory a program reported (OSC 7 or 9;9): text to show, never a place to start anything
/// (the rule at the top of `nekoterm_core::shell_integration`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reported {
    pub dir: WorkingDir,
    /// The terminal's foreground process group when the report arrived (`None` where the OS
    /// cannot say): the report belongs to that program and is shown only while it is in the
    /// foreground (see [`shown_dir`]).
    pub group: Option<u32>,
}

/// The directory to show for a pane (a window title, a tab label), and whether it is a path of
/// this machine. `os` is what the OS says about a local pane's foreground (`None`: it cannot
/// say, or this is not a local shell); `reported` the last report.
///
/// With an OS source: the shell at its prompt shows the OS directory whatever was reported; any
/// other foreground program shows the report received since it became the foreground, else its
/// own OS directory. Without one the report is shown as it is.
pub fn shown_dir(
    local: bool,
    os: Option<&Foreground>,
    reported: Option<&Reported>,
) -> Option<(WorkingDir, bool)> {
    let from_os = |f: &Foreground| (WorkingDir::local(f.cwd.text()), true);
    match os {
        Some(f) if f.shell_is_foreground => Some(from_os(f)),
        Some(f) => match reported {
            Some(r) if r.group == Some(f.group) => Some((r.dir.clone(), local)),
            _ => Some(from_os(f)),
        },
        None => reported.map(|r| (r.dir.clone(), local)),
    }
}

/// Why there is no output of the last command to copy (`ShellState::last_output_checked`). One
/// sentence for each: only "no integration" is about the shell setup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LastOutputMiss {
    /// This pane has no terminal (a notice, a files pane).
    NoTerminal,
    /// A full-screen program is showing: the marks are not read there.
    FullScreen,
    /// The screen was reset since the marks were made: they no longer point at it.
    Stale,
    /// No prompt mark ever arrived in this session.
    NoIntegration,
    /// Marks arrive, but no command has finished yet.
    NoFinishedCommand,
    /// The output scrolled out of the history.
    ScrolledOut,
    /// The last command printed nothing.
    Empty,
}

impl LastOutputMiss {
    pub fn message(self) -> &'static str {
        match self {
            Self::NoTerminal => "This pane has no terminal output to copy.",
            Self::FullScreen => "A full-screen program is showing: nothing to copy until it ends.",
            Self::Stale => "The screen was reset since that command ran, so its output is gone.",
            Self::NoIntegration => {
                "No output to copy: this shell does not send prompt marks (palette: Set up shell integration...)."
            }
            Self::NoFinishedCommand => {
                "No command has finished yet, so there is no output to copy."
            }
            Self::ScrolledOut => "The last command's output has scrolled out of the history.",
            Self::Empty => "The last command printed nothing.",
        }
    }
}
/// What `ShellState::current_input` read from the screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputRead {
    /// The command text (continued rows joined when no prompt mark was available).
    pub text: String,
    /// Every text the command firewall must check; any hit blocks.
    pub candidates: Vec<String>,
    /// A prompt mark (OSC 133;B) said where the command starts. False: the start was guessed
    /// from the screen.
    pub marked: bool,
    /// The command is longer than what was read (more rows than the unmarked read takes, or more
    /// bytes than the byte limit): part of it was NOT inspected. The firewall asks instead of
    /// checking a part (fail closed).
    pub cut: bool,
}

#[derive(Debug, Default)]
pub struct ShellState {
    /// The last directory the program reported. `None` until one arrives.
    pub cwd: Option<Reported>,
    pub marks: MarkTracker,
    /// `Grid::epoch()` the marks were taken under.
    epoch: u64,
    /// A C mark (a command started) arrived at least once in this session: the integration
    /// reports commands, so a prompt with no C after it means the shell waits. Without PSReadLine
    /// the PowerShell snippet never sends C, and its prompts alone are no such evidence.
    command_seen: bool,
    /// Any mark arrived at least once in this session. Sticky: the records themselves go when
    /// the screen is reset or their lines leave the history.
    mark_seen: bool,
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

/// Plain grid metadata extracted under the terminal lock so [`ShellState::gutter_for`] can run
/// after dropping the lock.
#[derive(Clone, Copy, Debug)]
pub struct GridMeta {
    pub scrolled: i64,
    pub history: usize,
    pub display_offset: usize,
    pub screen_lines: usize,
    pub epoch: u64,
    pub alt_screen: bool,
    pub alt_screen_epoch: u64,
}

impl GridMeta {
    pub fn from_term<T>(term: &Term<T>) -> Self {
        GridMeta {
            scrolled: scrolled(term),
            history: history(term),
            display_offset: term.grid().display_offset(),
            screen_lines: term.screen_lines(),
            epoch: term.grid().epoch(),
            alt_screen: alt_screen(term),
            alt_screen_epoch: term.alt_screen_epoch(),
        }
    }
}

/// One prompt mark visible in the viewport, with optional duration badge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GutterMark {
    pub row: usize,
    pub prompt_line: LineId,
    pub failed: bool,
    pub finished: bool,
    pub duration_badge: Option<String>,
    pub exit: Option<i32>,
}

/// Minimal prompt-mark projection for the scrollbar overview rail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollbarPromptMark {
    pub prompt_line: LineId,
    pub failed: bool,
    pub finished: bool,
}

/// Sticky header descriptor when a command block's prompt scrolled above the viewport while its
/// output remains visible.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StickyPrompt {
    pub prompt_line: LineId,
    pub command: String,
    pub failed: bool,
    pub finished: bool,
    pub exit: Option<i32>,
    pub duration: Option<String>,
}

/// Pure decision: whether a sticky prompt header should be shown for the current viewport.
pub fn compute_sticky_prompt<'a>(
    records: impl DoubleEndedIterator<Item = &'a Record>,
    first_visible_line: LineId,
    screen_lines: usize,
    alt_screen: bool,
    enabled: bool,
) -> Option<StickyPrompt> {
    if !enabled || alt_screen || screen_lines == 0 {
        return None;
    }
    let last_visible_line = first_visible_line.saturating_add(screen_lines as i64 - 1);
    // Collect into reverse scan: only the latest running record (if any) or a finished record whose
    // output still intersects the viewport qualifies.
    let mut latest = true;
    for r in records.rev() {
        let is_latest = std::mem::replace(&mut latest, false);
        if r.prompt.line >= first_visible_line {
            continue;
        }
        let Some(out) = r.output else {
            continue;
        };
        if out.line > last_visible_line {
            continue;
        }
        let intersects = if let Some(last_out_row) = r.output_last_row() {
            last_out_row >= first_visible_line
        } else {
            is_latest && !r.finished()
        };
        if !intersects {
            continue;
        }
        let command = r
            .command
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_string)?;
        return Some(StickyPrompt {
            prompt_line: r.prompt.line,
            command,
            failed: r.failed(),
            finished: r.finished(),
            exit: r.exit,
            duration: r.duration().and_then(format_duration),
        });
    }
    None
}

impl ShellState {
    fn sync_meta(&mut self, grid: GridMeta) -> bool {
        if grid.epoch < self.epoch {
            return false;
        }
        if grid.epoch > self.epoch {
            self.epoch = grid.epoch;
            self.marks.clear();
        }
        if grid.alt_screen {
            return false;
        }
        let oldest = grid.scrolled.saturating_sub(grid.history as i64);
        self.marks.trim_before(oldest);
        true
    }

    /// Bring the marks in step with the grid: forget them after a reset, drop the ones scrolled
    /// out of the history. `false` (and nothing done) while the alternate screen is shown.
    pub fn sync<T>(&mut self, term: &Term<T>) -> bool {
        self.sync_meta(GridMeta::from_term(term))
    }

    /// A mark arrived and the emulator has handled everything before it: record it at the cursor.
    pub fn mark<T>(&mut self, term: &Term<T>, kind: MarkKind, exit: Option<i32>) {
        let _ = self.mark_with_transition(term, kind, exit);
    }

    /// A mark arrived and the emulator has handled everything before it: record it at the cursor
    /// and return the [`MarkTransition`] produced.
    pub fn mark_with_transition<T>(
        &mut self,
        term: &Term<T>,
        kind: MarkKind,
        exit: Option<i32>,
    ) -> MarkTransition {
        self.mark_seen = true;
        if kind == MarkKind::OutputStart {
            self.command_seen = true;
        }
        if !self.sync(term) {
            return MarkTransition::None;
        }
        let cursor = term.grid().cursor.point;
        let Some(line) = id_of_line(term, i64::from(cursor.line.0)) else {
            return MarkTransition::None;
        };
        let col = u32::try_from(cursor.column.0).unwrap_or(u32::MAX);
        let pos = Pos::new(line, col);
        if kind == MarkKind::OutputStart
            && let Some(last) = self.marks.records().back()
            && last.output.is_none()
        {
            let start = last.input.unwrap_or(last.prompt);
            if pos >= start
                && let Some((cmd, _)) = output_text(term, start, pos)
            {
                self.marks.set_last_command(&cmd);
            }
        }
        self.marks
            .event_at_with_transition(kind, exit, pos, std::time::Instant::now())
    }

    /// Has the program sent a shell-integration prompt mark (OSC 133) in this session? (For the
    /// one-time setup hint, `shell_hint`.)
    pub fn integration_seen(&self) -> bool {
        self.mark_seen
    }

    /// Has the program sent at least one OSC 133;C (`OutputStart`) mark in this session?
    pub fn command_seen(&self) -> bool {
        self.command_seen
    }

    /// Strictly monotonic sequence number of the last started command (`0` if none yet).
    pub fn last_started_seq(&self) -> u64 {
        self.marks.last_started_seq()
    }

    /// Strictly monotonic sequence number of the last orphan D mark (`0` if none yet).
    pub fn last_orphan_end_seq(&self) -> u64 {
        self.marks.last_orphan_end_seq()
    }

    /// Exit code and execution duration of the most recently finished OSC 133 command, if any.
    pub fn last_finished_command(&self) -> Option<(Option<i32>, Option<std::time::Duration>)> {
        self.marks
            .records()
            .iter()
            .rev()
            .find(|r| r.finished())
            .map(|r| (r.exit, r.duration()))
    }

    /// Extract the sanitized command string recorded for `command_seq`, if still present.
    pub fn command_for_seq(&self, command_seq: u64) -> Option<String> {
        self.marks
            .record_for_seq(command_seq)
            .and_then(|r| r.command.clone())
    }

    /// The prompt line of the command `command_seq` as it is now (marks follow reflow), if the
    /// record is still there.
    pub fn prompt_line_for_seq(&self, command_seq: u64) -> Option<LineId> {
        self.marks
            .record_for_seq(command_seq)
            .map(|r| r.prompt.line)
    }

    /// Extract bounded output text for the finished command identified by `command_seq`.
    pub fn output_text_for_seq<T>(
        &mut self,
        term: &Term<T>,
        command_seq: u64,
        max_bytes: usize,
        max_lines: usize,
    ) -> Option<(String, bool)> {
        if !self.sync(term) {
            return None;
        }
        let (start, end) = self.marks.record_for_seq(command_seq)?.output_span()?;
        output_text_bounded(term, start, end, max_bytes, max_lines)
    }

    /// What the prompt marks say about the shell right now, for the close question (`close_ask`):
    /// at its prompt when the last mark is a prompt (A or B) with no command started after it;
    /// busy once a command started (C) or ended (D) and no new prompt followed; unknown without
    /// marks. `Prompt::Unknown` is also what a shell without integration looks like, so it is
    /// never taken for idle.
    pub fn prompt_state(&self) -> crate::close_ask::Prompt {
        use crate::close_ask::Prompt;
        match self.marks.records().back() {
            None => Prompt::Unknown,
            Some(r) if r.output.is_none() && self.command_seen => Prompt::Waiting,
            Some(r) if r.output.is_none() => Prompt::Unknown,
            Some(_) => Prompt::Busy,
        }
    }

    /// The prompt lines in the viewport, as (row, the command failed), computed from plain
    /// [`GridMeta`] without holding the terminal lock or mutating `ShellState`.
    #[cfg(test)]
    pub fn gutter_for(&self, grid: GridMeta) -> Vec<(usize, bool)> {
        self.gutter_blocks_for(grid)
            .into_iter()
            .map(|g| (g.row, g.failed))
            .collect()
    }

    /// The prompt marks in the viewport, including block identity and duration badge (read-only).
    pub fn gutter_blocks_for(&self, grid: GridMeta) -> Vec<GutterMark> {
        if self.marks.is_empty() || grid.alt_screen || grid.epoch != self.epoch {
            return Vec::new();
        }
        let offset = grid.display_offset as i64;
        let rows = grid.screen_lines as i64;
        let oldest = grid.scrolled.saturating_sub(grid.history as i64);
        let first_id = grid.scrolled.saturating_sub(offset);
        let min_line = first_id.max(oldest);
        let records = self.marks.records();
        let start = records.partition_point(|r| r.prompt.line < min_line);
        records
            .iter()
            .skip(start)
            .take_while(|r| r.prompt.line.saturating_sub(grid.scrolled) + offset < rows)
            .filter_map(|r| {
                let row = r.prompt.line.saturating_sub(grid.scrolled) + offset;
                (0..rows).contains(&row).then(|| GutterMark {
                    row: row as usize,
                    prompt_line: r.prompt.line,
                    failed: r.failed(),
                    finished: r.finished(),
                    duration_badge: r.duration().and_then(format_duration),
                    exit: r.exit,
                })
            })
            .collect()
    }

    /// Prompt marks across the current primary grid (history + screen), for the scrollbar overview
    /// rail. Returns empty on the alternate screen or when the grid epoch does not match.
    pub fn scrollbar_marks_for(&self, grid: GridMeta) -> Vec<ScrollbarPromptMark> {
        if self.marks.is_empty() || grid.alt_screen || grid.epoch != self.epoch {
            return Vec::new();
        }
        let oldest = grid.scrolled.saturating_sub(grid.history as i64);
        let newest = grid
            .scrolled
            .saturating_add(grid.screen_lines.saturating_sub(1) as i64);
        let records = self.marks.records();
        let start = records.partition_point(|r| r.prompt.line < oldest);
        records
            .iter()
            .skip(start)
            .take_while(|r| r.prompt.line <= newest)
            .map(|r| ScrollbarPromptMark {
                prompt_line: r.prompt.line,
                failed: r.failed(),
                finished: r.finished(),
            })
            .collect()
    }

    /// Sticky prompt header for the current viewport if the active block's prompt scrolled off-top
    /// (read-only).
    pub fn sticky_prompt_for(&self, grid: GridMeta, enabled: bool) -> Option<StickyPrompt> {
        if !enabled || self.marks.is_empty() || grid.alt_screen || grid.epoch != self.epoch {
            return None;
        }
        let oldest = grid.scrolled.saturating_sub(grid.history as i64);
        let first_id = grid.scrolled.saturating_sub(grid.display_offset as i64);
        compute_sticky_prompt(
            self.marks
                .records()
                .iter()
                .filter(|r| r.prompt.line >= oldest),
            first_id,
            grid.screen_lines,
            grid.alt_screen,
            enabled,
        )
    }

    /// Scroll the viewport so stable line `line_id` appears at the top (or bottom if on live screen).
    pub fn jump_to_line<T: EventListener>(&mut self, term: &mut Term<T>, line_id: LineId) -> bool {
        if !self.sync(term) {
            return false;
        }
        show_at_top(term, line_id);
        true
    }

    /// Output `(start, end)` positions for the finished command whose prompt is at `prompt_line`.
    pub fn block_output_at_prompt<T>(
        &mut self,
        term: &Term<T>,
        prompt_line: LineId,
    ) -> Option<(Pos, Pos)> {
        if !self.sync(term) {
            return None;
        }
        self.marks.record_at_prompt_row(prompt_line)?.output_span()
    }

    /// `(prompt_line, output_start, output_end)` for the finished command block containing `line_id`.
    pub fn block_at_line<T>(
        &mut self,
        term: &Term<T>,
        line_id: LineId,
    ) -> Option<(LineId, Pos, Pos)> {
        if !self.sync(term) {
            return None;
        }
        let rec = self.marks.block_containing_row(line_id)?;
        let (out, end) = rec.output_span()?;
        Some((rec.prompt.line, out, end))
    }

    /// `(prompt_line, failed)` for the finished command block containing `line_id`.
    pub fn block_info_at_line<T>(
        &mut self,
        term: &Term<T>,
        line_id: LineId,
    ) -> Option<(LineId, bool)> {
        if !self.sync(term) {
            return None;
        }
        let rec = self.marks.block_containing_row(line_id)?;
        rec.output_span()?;
        Some((rec.prompt.line, rec.failed()))
    }

    /// For a failed finished command whose prompt is at `prompt_line`, return
    /// `(command, exit_code, output_start, output_end)`.
    pub fn block_failure_at_prompt<T>(
        &mut self,
        term: &Term<T>,
        prompt_line: LineId,
    ) -> Option<(Option<String>, i32, Pos, Pos)> {
        if !self.sync(term) {
            return None;
        }
        let rec = self.marks.record_at_prompt_row(prompt_line)?;
        if !rec.failed() {
            return None;
        }
        let exit_code = rec.exit?;
        let (out, end) = rec.output_span()?;
        Some((rec.command.clone(), exit_code, out, end))
    }

    /// Extract the text of a command block's output `(start, end)`.
    pub fn block_output_text<T>(
        &mut self,
        term: &Term<T>,
        start: Pos,
        end: Pos,
    ) -> Option<(String, bool)> {
        if !self.sync(term) {
            return None;
        }
        output_text(term, start, end)
    }

    /// The prompt lines in the viewport, as (row, the command failed).
    #[cfg(test)]
    pub fn gutter<T>(&self, term: &Term<T>) -> Vec<(usize, bool)> {
        self.gutter_for(GridMeta::from_term(term))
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
    /// [`MAX_COPY_BYTES`]. `None` when there is none; [`last_output_checked`] says why.
    pub fn last_output<T>(&mut self, term: &Term<T>) -> Option<(String, bool)> {
        self.last_output_checked(term).ok()
    }

    /// [`last_output`](Self::last_output) with the reason when there is nothing to copy.
    pub fn last_output_checked<T>(
        &mut self,
        term: &Term<T>,
    ) -> Result<(String, bool), LastOutputMiss> {
        let meta = GridMeta::from_term(term);
        if meta.epoch < self.epoch {
            return Err(LastOutputMiss::Stale);
        }
        if !self.sync_meta(meta) {
            return Err(LastOutputMiss::FullScreen);
        }
        if !self.mark_seen {
            return Err(LastOutputMiss::NoIntegration);
        }
        let (start, end) = self
            .marks
            .last_output()
            .ok_or(LastOutputMiss::NoFinishedCommand)?;
        let (text, cut) = output_text(term, start, end).ok_or(LastOutputMiss::ScrolledOut)?;
        if text.is_empty() {
            return Err(LastOutputMiss::Empty);
        }
        Ok((text, cut))
    }
    /// Read the command currently being edited on the primary screen for pre-Enter inspection.
    ///
    /// Prefers the active OSC 133;B prompt-end mark when the shell is waiting for input (no C mark
    /// yet): the command is read from the mark to the end of the cursor's wrapped logical line,
    /// however many rows that is (the byte limit still bounds it). Otherwise falls back to the
    /// cursor's wrapped logical line, bounded to 8 rows; a longer line is read in part and the
    /// read says so (`InputRead::cut`).
    /// Returns `None` on the alternate screen, when `max_bytes == 0`, or when the extracted text is
    /// blank.
    pub fn current_input_line<T>(&mut self, term: &Term<T>, max_bytes: usize) -> Option<String> {
        let r = self.current_input(term, max_bytes)?;
        (!r.text.trim().is_empty()).then_some(r.text)
    }

    /// [`current_input_line`](Self::current_input_line) with how it was read and every text the
    /// command firewall must check. `text` joins rows that end in a continuation backslash when
    /// no prompt mark says where the command starts. Output rows above the prompt can end in a
    /// backslash too, so the join can swallow the real command into something harmless: the
    /// firewall checks `candidates` (the cursor's own line as the old read had it, the joined
    /// text, and every suffix of it from a row boundary), never only the joined text.
    pub fn current_input<T>(&mut self, term: &Term<T>, max_bytes: usize) -> Option<InputRead> {
        let (alone, marked, cut_alone) = self.read_input(term, max_bytes, false)?;
        let (joined, _, cut_joined) = self
            .read_input(term, max_bytes, true)
            .unwrap_or_else(|| (alone.clone(), marked, cut_alone));
        // A blank cursor row says nothing, but the rows a backslash joins above it can.
        let text = if joined.trim().is_empty() {
            alone.clone()
        } else {
            joined
        };
        let mut candidates = Vec::new();
        if !alone.trim().is_empty() {
            candidates.push(alone);
        }
        if !text.trim().is_empty() {
            candidates.push(text.clone());
        }
        let mut rest = text.as_str();
        while let Some((_, tail)) = rest.split_once('\n') {
            candidates.push(tail.to_string());
            rest = tail;
        }
        candidates.dedup();
        Some(InputRead {
            text,
            candidates,
            marked,
            cut: cut_alone || cut_joined,
        })
    }

    /// Read the command being edited; `join` follows continuation backslashes upward. The flags
    /// are whether a prompt mark placed the start, and whether the text was cut short (the row
    /// limit of an unmarked read, or the byte limit).
    fn read_input<T>(
        &mut self,
        term: &Term<T>,
        max_bytes: usize,
        join: bool,
    ) -> Option<(String, bool, bool)> {
        const MAX_ROWS: i64 = 8;
        if max_bytes == 0 || !self.sync(term) {
            return None;
        }
        let cols = term.columns();
        let screen_lines = term.screen_lines();
        if cols == 0 || screen_lines == 0 {
            return None;
        }
        let top = -(history(term) as i64);
        let screen_last = screen_lines as i64 - 1;
        let cursor_row = i64::from(term.grid().cursor.point.line.0);
        if cursor_row < top || cursor_row > screen_last {
            return None;
        }
        // Prefer the active OSC 133;B mark when waiting for input: it says where the command
        // starts, however many rows ago.
        let mut start_row_col: Option<(i64, usize)> = None;
        if let Some(last) = self.marks.records().back()
            && last.output.is_none()
            && let Some(input_pos) = last.input
        {
            let mark_row = line_of_id(term, input_pos.line);
            if mark_row >= top && mark_row <= cursor_row {
                start_row_col = Some((mark_row, (input_pos.col as usize).min(cols)));
            }
        }
        let marked = start_row_col.is_some();
        // Without a mark the read is bounded to MAX_ROWS; a longer line is cut, and says so.
        let mut cut = false;

        let mut end_row = cursor_row;
        while end_row < screen_last && wrapped(term, end_row) {
            if !marked && (end_row - cursor_row) >= MAX_ROWS {
                cut = true;
                break;
            }
            end_row += 1;
        }

        let (start_row, start_col) = match start_row_col {
            Some(sc) => sc,
            None => {
                let mut s = cursor_row;
                // Walk up: wrapped rows belong to the same logical line, and a line that ends
                // with a backslash continues on the next one (a command typed over two lines).
                while s > top
                    && (wrapped(term, s - 1) || (join && ends_with_backslash(term, s - 1)))
                {
                    if (end_row - s + 1) >= MAX_ROWS {
                        // Only the cursor line's own wrapped rows are part of the command; rows
                        // above that merely end in a backslash are output.
                        cut |= wrapped(term, s - 1);
                        break;
                    }
                    s -= 1;
                }
                (s, 0)
            }
        };
        let end_row = if marked || end_row < start_row + MAX_ROWS {
            end_row
        } else {
            cut = true;
            start_row + MAX_ROWS - 1
        };

        let mut out = String::new();
        let mut row = start_row;
        while row <= end_row {
            let Ok(r_idx) = i32::try_from(row) else {
                break;
            };
            let from = if row == start_row { start_col } else { 0 };
            let line = &term.grid()[Line(r_idx)];
            let mut text = String::new();
            for c in from..cols {
                let cell: &Cell = &line[Column(c)];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    continue;
                }
                text.push(if cell.c.is_control() { ' ' } else { cell.c });
                if let Some(z) = cell.zerowidth() {
                    text.extend(z.iter().copied().filter(|ch| !ch.is_control()).take(8));
                }
            }
            let continues = wrapped(term, row) && row < end_row;
            if !continues {
                let trimmed = text.trim_end_matches(' ').len();
                text.truncate(trimmed);
            }
            out.push_str(&text);
            if !continues && row < end_row {
                out.push('\n');
            }
            if out.len() > max_bytes {
                let mut at = max_bytes;
                while at > 0 && !out.is_char_boundary(at) {
                    at -= 1;
                }
                out.truncate(at);
                cut = true;
                break;
            }
            row += 1;
        }
        let trimmed = out.trim_end_matches([' ', '\n']).len();
        out.truncate(trimmed);
        Some((out, marked, cut))
    }

    /// Note where every mark is before a resize (see [`Anchors`]).
    pub fn anchors<T>(&mut self, term: &Term<T>) -> Option<Anchors> {
        if self.marks.is_empty() || !self.sync(term) {
            return None;
        }
        let oldest = self
            .marks
            .records()
            .front()
            .map(|r| line_of_id(term, r.prompt.line));
        let starts = LogicalLines::of_bound(term, oldest, None);
        let mut map = HashMap::new();
        let mut max_k = 0usize;
        for r in self.marks.records() {
            for pos in [Some(r.prompt), r.input, r.output, r.end]
                .into_iter()
                .flatten()
            {
                let row = line_of_id(term, pos.line);
                let val = *map
                    .entry(pos)
                    .or_insert_with(|| starts.locate(row).map(|(k, within)| (k, within, pos.col)));
                if let Some((k, _, _)) = val {
                    max_k = max_k.max(k);
                }
            }
        }
        Some(Anchors { map, max_k })
    }

    /// Put the marks back after a resize.
    pub fn restore<T>(&mut self, term: &Term<T>, anchors: Anchors) {
        let starts = LogicalLines::of_bound(term, None, Some(anchors.max_k + 1));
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

/// Does `row` end in an odd number of backslashes (the shell continues the command on the next
/// row; an even number is an escaped backslash and continues nothing)?
fn ends_with_backslash<T>(term: &Term<T>, row: i64) -> bool {
    let Ok(row) = i32::try_from(row) else {
        return false;
    };
    let line = &term.grid()[Line(row)];
    let run = (0..term.columns())
        .rev()
        .map(|c| line[Column(c)].c)
        .skip_while(|c| *c == ' ' || *c == '\0')
        .take_while(|c| *c == '\\')
        .count();
    run % 2 == 1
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
    fn of_bound<T>(
        term: &Term<T>,
        stop_row: Option<i64>,
        max_lines: Option<usize>,
    ) -> LogicalLines {
        let top = -(history(term) as i64);
        let stop = stop_row.map_or(top, |r| r.max(top));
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
            if s <= stop || max_lines.is_some_and(|m| starts.len() >= m) {
                break;
            }
            row = s - 1;
        }
        LogicalLines { starts, cursor_end }
    }

    #[cfg(test)]
    fn of<T>(term: &Term<T>) -> LogicalLines {
        Self::of_bound(term, None, None)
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
    max_k: usize,
}

#[derive(Debug)]
enum AnchorKind {
    Logical(usize, usize),
    BelowCursor(i64),
}

/// Stable-line anchors captured before a resize so primary-screen placements can be remapped
/// across vertical/horizontal reflows alongside [`ShellState`] marks.
#[derive(Debug)]
pub struct LineAnchors {
    map: HashMap<LineId, Option<AnchorKind>>,
    max_k: usize,
}

impl LineAnchors {
    /// Capture anchors for `lines` on the primary screen (`None` while in alternate screen).
    pub fn capture<T>(term: &Term<T>, lines: &[LineId]) -> Option<Self> {
        if alt_screen(term) || lines.is_empty() {
            return None;
        }
        let oldest_row = lines.iter().copied().min().map(|id| line_of_id(term, id));
        let starts = LogicalLines::of_bound(term, oldest_row, None);
        let cursor_row = i64::from(term.grid().cursor.point.line.0);
        let mut map = HashMap::with_capacity(lines.len());
        let mut max_k = 0usize;
        for &line_id in lines {
            let row = line_of_id(term, line_id);
            let kind = if let Some((k, within)) = starts.locate(row) {
                max_k = max_k.max(k);
                Some(AnchorKind::Logical(k, within))
            } else if row > starts.cursor_end {
                Some(AnchorKind::BelowCursor(row - cursor_row))
            } else {
                None
            };
            map.insert(line_id, kind);
        }
        Some(Self { map, max_k })
    }

    /// Resolve captured lines against the resized primary terminal grid.
    pub fn resolve<T>(&self, term: &Term<T>) -> HashMap<LineId, Option<LineId>> {
        let starts = LogicalLines::of_bound(term, None, Some(self.max_k + 1));
        let cursor_row = i64::from(term.grid().cursor.point.line.0);
        let screen_lines = term.screen_lines() as i64;
        self.map
            .iter()
            .map(|(&old_id, kind)| {
                let new_id = match kind {
                    Some(AnchorKind::Logical(k, within)) => {
                        starts.row_of(*k, *within).and_then(|r| id_of_line(term, r))
                    }
                    Some(AnchorKind::BelowCursor(delta)) => {
                        let row = cursor_row + *delta;
                        (row >= 0 && row < screen_lines)
                            .then(|| id_of_line(term, row))
                            .flatten()
                    }
                    None => None,
                };
                (old_id, new_id)
            })
            .collect()
    }
}

/// Build an `alacritty_terminal` simple selection covering a command block's output `(start, end)`.
pub fn block_selection<T>(
    term: &Term<T>,
    start: Pos,
    end: Pos,
) -> Option<alacritty_terminal::selection::Selection> {
    use alacritty_terminal::index::{Point as GridPoint, Side};
    use alacritty_terminal::selection::{Selection, SelectionType};
    if end <= start {
        return None;
    }
    let first = line_of_id(term, start.line);
    let end_line = line_of_id(term, end.line);
    let top = -(history(term) as i64);
    let bottom = term.screen_lines() as i64 - 1;
    let last = if end.col == 0 && end.line > start.line {
        end_line - 1
    } else {
        end_line
    };
    if first < top || last > bottom || first > bottom || last < first {
        return None;
    }
    let cols = term.columns().max(1);
    let start_col = (start.col as usize).min(cols - 1);
    let end_col = if end.col == 0 && end.line > start.line {
        cols - 1
    } else {
        (end.col as usize).saturating_sub(1).min(cols - 1)
    };
    if first == last && end_col < start_col {
        return None;
    }
    let p_start = GridPoint::new(Line(i32::try_from(first).ok()?), Column(start_col));
    let p_end = GridPoint::new(Line(i32::try_from(last).ok()?), Column(end_col));
    let mut sel = Selection::new(SelectionType::Simple, p_start, Side::Left);
    sel.update(p_end, Side::Right);
    Some(sel)
}

/// The text between two positions: from `start` to `end`, not including the end's line when it
/// is at its first column. Wrapped rows are joined, trailing blanks and trailing blank lines are
/// dropped, and the result is cut at `max_bytes` or `max_lines` (the flag says so).
pub fn output_text_bounded<T>(
    term: &Term<T>,
    start: Pos,
    end: Pos,
    max_bytes: usize,
    max_lines: usize,
) -> Option<(String, bool)> {
    let first = line_of_id(term, start.line);
    let end_line = line_of_id(term, end.line);
    let top = -(history(term) as i64);
    let bottom = term.screen_lines() as i64 - 1;
    // The last row that holds output: the end's own row only when output ran up to a column of it.
    let last = if end.col == 0 { end_line - 1 } else { end_line };
    if first < top || last > bottom || first > bottom {
        return None;
    }
    if max_lines == 0 {
        return Some((String::new(), first <= last));
    }
    let cols = term.columns();
    let mut out = String::new();
    let mut truncated = false;
    let mut lines_emitted = 0usize;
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
            lines_emitted += 1;
        }
        if out.len() > max_bytes {
            let mut cut = max_bytes;
            while !out.is_char_boundary(cut) {
                cut -= 1;
            }
            out.truncate(cut);
            truncated = true;
            break;
        }
        if !continues && lines_emitted >= max_lines {
            if row < last {
                truncated = true;
            }
            break;
        }
        row += 1;
    }
    let trimmed = out.trim_end_matches('\n').len();
    out.truncate(trimmed);
    Some((out, truncated))
}

/// The text between two positions cut at [`MAX_COPY_BYTES`].
fn output_text<T>(term: &Term<T>, start: Pos, end: Pos) -> Option<(String, bool)> {
    output_text_bounded(term, start, end, MAX_COPY_BYTES, usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::term::Config;
    use alacritty_terminal::vte::ansi::Processor;
    use nekoterm_core::shell_integration::OscScanner;
    use nekoterm_core::shell_integration::ShellEvent;

    fn screen_text<T: EventListener>(term: &Term<T>) -> String {
        let grid = term.grid();
        let mut s = String::new();
        for l in 0..grid.screen_lines() {
            let row = &grid[Line(l as i32)];
            for c in 0..grid.columns() {
                s.push(row[Column(c)].c);
            }
            s.push('\n');
        }
        s
    }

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
            let st = &mut self.st;
            super::feed(
                &mut self.proc,
                &mut self.scan,
                &mut self.term,
                bytes,
                |term, ev| match ev {
                    ShellEvent::Mark { kind, exit } => st.mark(term, kind, exit),
                    ShellEvent::Cwd(w) => {
                        st.cwd = Some(Reported {
                            dir: w,
                            group: None,
                        })
                    }
                    ShellEvent::Notification { .. } => {}
                },
            );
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
        let before: Vec<_> = r.st.marks.records().iter().cloned().collect();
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
        let after: Vec<_> = r.st.marks.records().iter().cloned().collect();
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
        assert_eq!(r.st.marks.records().len(), 2);
        r.feed(b"\x1b[3J");
        assert!(r.st.sync(&r.term));
        let rows: Vec<_> = r.st.marks.records().iter().map(|m| m.prompt.line).collect();
        // Only the prompt of "two" is on the live screen; "one" was in the cleared history.
        assert_eq!(rows.len(), 1, "the prompt that was in the history is gone");
        assert!(line_of_id(&r.term, rows[0]) >= 0);
        assert_eq!(r.prompt_row_text(0), "$ two");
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
    }

    #[test]
    fn a_prompt_counts_as_waiting_only_once_the_shell_has_reported_a_command() {
        // Review of the rc.4 polish: PowerShell without PSReadLine never sends C, so every mark
        // was a prompt and a busy shell (Start-Sleep, a script) looked like it waited at its
        // prompt. Without a C in this session there is no evidence that "no C" means "idle".
        use crate::close_ask::Prompt;
        let mut r = Rig::new(30, 6, 100);
        r.feed(b"\x1b]133;A\x07PS> \x1b]133;B\x07");
        assert_eq!(r.st.prompt_state(), Prompt::Unknown, "no C seen yet");
        r.feed(b"\x1b]133;D;0\x07\x1b]133;A\x07PS> \x1b]133;B\x07");
        assert_eq!(r.st.prompt_state(), Prompt::Unknown, "still no C");
        r.feed(b"ls\r\n\x1b]133;C\x07out\r\n\x1b]133;D;0\x07\x1b]133;A\x07PS> ");
        assert_eq!(
            r.st.prompt_state(),
            Prompt::Waiting,
            "C seen once: a prompt is a prompt"
        );
    }

    #[test]
    fn the_prompt_marks_tell_whether_the_shell_waits_at_its_prompt() {
        use crate::close_ask::Prompt;
        let mut r = Rig::new(30, 6, 100);
        // The shell has shown that it reports commands (a C mark) before any of this.
        r.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07x\r\n\x1b]133;C\x07\x1b]133;D;0\x07\r\n");
        r.st.marks.clear();
        assert_eq!(
            r.st.prompt_state(),
            Prompt::Unknown,
            "no marks, no evidence"
        );
        r.feed(b"\x1b]133;A\x07$ ");
        assert_eq!(r.st.prompt_state(), Prompt::Waiting);
        r.feed(b"\x1b]133;B\x07ls");
        assert_eq!(
            r.st.prompt_state(),
            Prompt::Waiting,
            "typing a command is still the prompt"
        );
        r.feed(b"\r\n\x1b]133;C\x07out\r\n");
        assert_eq!(r.st.prompt_state(), Prompt::Busy, "a command runs");
        r.feed(b"\x1b]133;D;0\x07");
        assert_eq!(
            r.st.prompt_state(),
            Prompt::Busy,
            "ended, the next prompt is not shown yet"
        );
        r.feed(b"\x1b]133;A\x07$ ");
        assert_eq!(r.st.prompt_state(), Prompt::Waiting);
        r.st.marks.clear();
        assert_eq!(
            r.st.prompt_state(),
            Prompt::Unknown,
            "forgotten marks are no evidence"
        );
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
    fn clearing_the_scrollback_forgets_the_marks_that_pointed_into_it() {
        use crate::output::{Cleared, clear_scrollback};
        let mut r = Rig::new(30, 6, 200);
        r.command("one", 4, 0);
        r.command("two", 4, 0);
        r.command("three", 1, 0);
        assert_eq!(r.st.marks.records().len(), 3);
        let first_visible_before = scrolled(&r.term);
        assert!(history(&r.term) > 0);
        assert!(matches!(clear_scrollback(&mut r.term), Cleared::Lines(_)));
        assert!(r.st.sync(&r.term));
        assert_eq!(history(&r.term), 0);
        // Numbers of the rows that stay did not change, and every mark left is on the screen.
        assert_eq!(scrolled(&r.term), first_visible_before);
        for rec in r.st.marks.records() {
            assert!(
                line_of_id(&r.term, rec.prompt.line) >= 0,
                "a mark points into the dropped rows"
            );
        }
        assert_eq!(
            r.st.marks.records().len(),
            1,
            "only the last prompt is on screen"
        );
        assert_eq!(r.prompt_row_text(0), "$ three");
        // The command whose output is gone cannot be copied or jumped to.
        let (text, _) = r.st.last_output(&r.term).expect("the last one is whole");
        assert_eq!(text, "three-out-0");
        assert!(!r.st.jump(&mut r.term, true), "no earlier prompt is left");
    }

    #[test]
    fn a_command_running_when_the_scrollback_is_cleared_keeps_its_place() {
        use crate::output::clear_scrollback;
        let mut r = Rig::new(30, 4, 200);
        r.command("old", 6, 0);
        r.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07run\r\n\x1b]133;C\x07a\r\n");
        clear_scrollback(&mut r.term);
        r.st.sync(&r.term);
        r.feed(b"b\r\n\x1b]133;D;0\x07");
        let (text, _) = r.st.last_output(&r.term).expect("output");
        assert_eq!(text, "a\nb");
    }
    /// The text of the row holding `id`, from column 0, without trailing blanks.
    fn row_text(r: &Rig, id: LineId) -> String {
        let row = &r.term.grid()[Line(line_of_id(&r.term, id) as i32)];
        (0..r.term.columns())
            .map(|c| row[Column(c)].c)
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    #[test]
    fn marks_survive_a_resize_that_reflows_the_text() {
        const LONG: &str = "$ this is a rather long command line text";
        let mut r = Rig::new(40, 8, 200);
        r.command("alpha", 3, 0);
        // a long line that wraps at 20 columns but not at 40
        r.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        r.feed(b"this is a rather long command line text\r\n\x1b]133;C\x07out\r\n\x1b]133;D;1\x07");
        r.command("omega", 2, 0);
        assert_eq!(r.st.marks.records().len(), 3);
        for (cols, rows) in [
            (20, 8),
            (13, 5),
            (40, 8),
            (60, 12),
            (25, 3),
            (7, 6),
            (40, 8),
        ] {
            r.resize(cols, rows);
            assert!(r.st.sync(&r.term));
            assert_eq!(
                r.st.marks.records().len(),
                3,
                "{cols}x{rows}: no record may be dropped"
            );
            // Every prompt is on the first row of its own text: "$ alpha" is short, and the long
            // line is cut at the width (its first row is all that is looked at).
            let want_long: String = LONG.chars().take(cols).collect();
            let want = [
                "$ alpha".chars().take(cols).collect::<String>(),
                want_long,
                "$ omega".chars().take(cols).collect(),
            ];
            for (n, want) in want.iter().enumerate() {
                assert_eq!(
                    &r.prompt_row_text(n),
                    want.trim_end(),
                    "{cols}x{rows}: record {n}"
                );
            }
            // The output marks of the long command are on the row that holds "out" and the end
            // of "omega"'s output is a row of its own.
            let rec = &r.st.marks.records()[1];
            let out = rec.output.expect("output start");
            let got = row_text(&r, out.line);
            assert!(
                got.starts_with("out"[..cols.min(3)].trim_end()) && !got.is_empty(),
                "{cols}x{rows}: output starts on {got:?}"
            );
            assert!(rec.failed());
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

    #[test]
    fn a_mark_inside_a_synchronized_update_lands_on_the_row_it_was_printed_on() {
        let mut r = Rig::new(30, 10, 100);
        r.feed(b"x\r\n");
        r.feed(b"\x1b[?2026h");
        r.feed(b"l1\r\nl2\r\nl3\r\n\x1b]133;A\x07$ p\x1b]133;B\x07");
        // The update is not over: what follows the mark is still held back.
        r.feed(b"\r\nzzz");
        assert!(
            r.proc.sync_bytes_count() > 0,
            "the block is held again after the mark"
        );
        assert_eq!(r.st.marks.records().len(), 1);
        assert_eq!(r.prompt_row_text(0), "$ p");
        let before = screen_text(&r.term);
        assert!(!before.contains("zzz"), "{before:?}");
        r.feed(b"\x1b[?2026l");
        assert_eq!(r.proc.sync_bytes_count(), 0);
        assert_eq!(
            r.prompt_row_text(0),
            "$ p",
            "still right after the update ends"
        );
        assert!(screen_text(&r.term).contains("zzz"));
    }

    #[test]
    fn a_pane_without_the_snippet_has_no_marks_and_nothing_breaks() {
        let mut r = Rig::new(30, 6, 100);
        r.feed(b"user@host:~$ ls\r\nfile1  file2\r\nuser@host:~$ \x1b[31mred\x1b[0m\r\n");
        for i in 0..20 {
            r.feed(format!("line {i}\r\n").as_bytes());
        }
        assert!(r.st.marks.is_empty());
        assert!(r.st.gutter(&r.term).is_empty());
        assert!(!r.st.jump(&mut r.term, true));
        assert!(!r.st.jump(&mut r.term, false));
        assert!(r.st.last_output(&r.term).is_none());
        assert!(r.st.cwd.is_none());
    }

    #[test]
    fn insert_line_and_reverse_index_move_rows_but_not_their_marks_a_known_limit() {
        // Rows moved down inside the screen keep the line numbers they had: the emulator offers no
        // event for it, and a program that does this (an editor on the primary screen) is rare.
        // The mark then names the row the text left. Pinned so a change shows up.
        let mut r = Rig::new(30, 10, 100);
        r.command("one", 1, 0);
        assert_eq!(r.prompt_row_text(0), "$ one");
        r.feed(b"\x1b[H\x1b[2L");
        assert_eq!(r.st.marks.records().len(), 1);
        assert_eq!(
            r.prompt_row_text(0),
            "",
            "the text moved two rows down; the mark stayed"
        );
        // Reverse index at the top does the same.
        let mut r = Rig::new(30, 10, 100);
        r.command("one", 1, 0);
        r.feed(b"\x1b[H\x1bM");
        assert_eq!(r.prompt_row_text(0), "");
        // Whatever happened, what the mark gives is still a row on the screen or in the history.
        let g = r.st.gutter(&r.term);
        assert!(g.iter().all(|(row, _)| *row < 10));
        // A scroll region that does not start at the top keeps the history out of it.
        let mut r = Rig::new(30, 10, 100);
        r.command("one", 1, 0);
        r.feed(b"\x1b[3;8r\x1b[8;1H\n\n\x1b[r");
        assert_eq!(r.st.marks.records().len(), 1);
        assert_eq!(
            r.prompt_row_text(0),
            "$ one",
            "rows above the region are untouched"
        );
    }

    fn fg(group: u32, shell: bool, dir: &str) -> Foreground {
        Foreground {
            group,
            shell_is_foreground: shell,
            cwd: nekoterm_core::platform::OsDir::from_os(dir.into()),
        }
    }

    fn rep(host: Option<&str>, path: &str, group: Option<u32>) -> Reported {
        Reported {
            dir: WorkingDir {
                host: host.map(str::to_string),
                path: path.into(),
                altered: false,
            },
            group,
        }
    }

    fn shown(s: Option<(WorkingDir, bool)>) -> String {
        let (w, local) = s.expect("something is shown");
        w.display(Some("/home/u"), local)
    }

    #[test]
    fn a_shell_at_its_prompt_shows_the_os_directory_whatever_was_reported() {
        let os = fg(100, true, "/tmp");
        // one OSC 7 with no host printed by plain output (cat of a file), then `cd /tmp`
        let stale = rep(None, "/usr/share", Some(100));
        assert_eq!(shown(shown_dir(true, Some(&os), Some(&stale))), "/tmp");
        // OSC 9;9 has no host either
        let nine = rep(None, "/var/log", Some(100));
        assert_eq!(shown(shown_dir(true, Some(&os), Some(&nine))), "/tmp");
        // a report naming another host, left over
        let remote = rep(Some("evil"), "/etc", Some(100));
        assert_eq!(shown(shown_dir(true, Some(&os), Some(&remote))), "/tmp");
        // no report at all: a shell without the snippet still follows `cd`
        assert_eq!(shown(shown_dir(true, Some(&os), None)), "/tmp");
        assert_eq!(
            shown(shown_dir(true, Some(&fg(100, true, "/home/u/src")), None)),
            "~/src"
        );
    }

    #[test]
    fn a_report_cannot_outlive_the_program_that_printed_it() {
        // ssh (group 200) is in the foreground and its remote shell reports.
        let ssh = fg(200, false, "/home/u");
        let r = rep(Some("web"), "/srv", Some(200));
        assert_eq!(shown(shown_dir(true, Some(&ssh), Some(&r))), "web:/srv");
        // ssh exits: the shell (100) is the foreground again.
        let shell = fg(100, true, "/home/u");
        assert_eq!(shown(shown_dir(true, Some(&shell), Some(&r))), "~");
        // another program (group 300) starts: the old report is not its own.
        let other = fg(300, false, "/opt");
        assert_eq!(shown(shown_dir(true, Some(&other), Some(&r))), "/opt");
        // and a report that carries no group (the OS could not say) is never believed there
        let unknown = rep(Some("web"), "/srv", None);
        assert_eq!(shown(shown_dir(true, Some(&ssh), Some(&unknown))), "~");
        // while a program that reports its own directory is believed for as long as it runs
        let tmux = rep(None, "/work", Some(300));
        assert_eq!(shown(shown_dir(true, Some(&other), Some(&tmux))), "/work");
    }

    #[test]
    fn without_an_os_source_the_report_is_display_only_as_before() {
        let r = rep(None, "/srv/app", None);
        let (w, local) = shown_dir(false, None, Some(&r)).expect("shown");
        assert_eq!(w.path, "/srv/app");
        assert!(
            !local,
            "an ssh tab's path is never shortened with the local home"
        );
        assert_eq!(shown_dir(false, None, None), None);
        // a local pane on a platform that cannot ask
        let (w, local) = shown_dir(true, None, Some(&r)).expect("shown");
        assert_eq!((w.path.as_str(), local), ("/srv/app", true));
    }

    #[test]
    fn reports_of_every_kind_reach_the_state_as_text_only() {
        let mut r = Rig::new(30, 6, 50);
        r.feed(b"\x1b]7;file:///usr/share\x07");
        assert_eq!(
            r.st.cwd.as_ref().map(|c| c.dir.path.as_str()),
            Some("/usr/share")
        );
        r.feed(b"\x1b]9;9;/var/log\x07");
        assert_eq!(
            r.st.cwd.as_ref().map(|c| c.dir.path.as_str()),
            Some("/var/log")
        );
        r.feed(b"\x1b]7;file://remote.example/etc\x07");
        assert_eq!(
            r.st.cwd.as_ref().and_then(|c| c.dir.host.as_deref()),
            Some("remote.example")
        );
        // network-style paths are not kept at all
        r.feed(b"\x1b]9;9;\\\\attacker\\share\x07");
        r.feed(b"\x1b]7;file:////attacker/share\x07");
        assert_eq!(
            r.st.cwd.as_ref().and_then(|c| c.dir.host.as_deref()),
            Some("remote.example"),
            "the last good report is still the one held"
        );
    }

    #[test]
    fn binary_searched_gutter_matches_linear_scan_with_many_marks() {
        let mut r = Rig::new(30, 6, 500);
        for i in 0..80 {
            r.command(&format!("c{i}"), 2, if i % 3 == 0 { 1 } else { 0 });
        }
        // Check at bottom and at several scrollback offsets.
        for delta in [0, 5, 25, 100, 200] {
            if delta > 0 {
                r.term.scroll_display(Scroll::Delta(delta));
            }
            let got = r.st.gutter(&r.term);
            let offset = r.term.grid().display_offset() as i64;
            let rows = r.term.screen_lines() as i64;
            let expected: Vec<(usize, bool)> =
                r.st.marks
                    .records()
                    .iter()
                    .filter_map(|rec| {
                        let row = line_of_id(&r.term, rec.prompt.line) + offset;
                        (0..rows)
                            .contains(&row)
                            .then_some((row as usize, rec.failed()))
                    })
                    .collect();
            assert_eq!(got, expected, "delta={delta}");
        }
    }

    #[test]
    fn bounded_logical_lines_matches_full_scan_for_all_marks() {
        let mut r = Rig::new(12, 5, 1000);
        // Push lots of unmarked history above the marks (including wrapped lines).
        for i in 0..200 {
            r.feed(format!("unmarked-long-line-{i}-abcdef\r\n").as_bytes());
        }
        // Then add commands with wrapped prompt/output lines.
        r.command("first-wrapped-command", 4, 0);
        r.command("second-wrapped-command", 4, 2);

        let full = LogicalLines::of(&r.term);
        let oldest =
            r.st.marks
                .records()
                .front()
                .map(|rec| line_of_id(&r.term, rec.prompt.line));
        let bounded = LogicalLines::of_bound(&r.term, oldest, None);
        assert!(
            bounded.starts.len() < full.starts.len(),
            "bounded scan stopped early: {} vs {}",
            bounded.starts.len(),
            full.starts.len()
        );
        for rec in r.st.marks.records() {
            for pos in [Some(rec.prompt), rec.input, rec.output, rec.end]
                .into_iter()
                .flatten()
            {
                let row = line_of_id(&r.term, pos.line);
                assert_eq!(bounded.locate(row), full.locate(row));
            }
        }

        // Also check resize + restore still keeps every prompt text intact.
        r.resize(24, 5);
        assert_eq!(r.prompt_row_text(0), "$ first-wrapped-command");
        assert_eq!(r.prompt_row_text(1), "$ second-wrapped-command");
    }

    #[test]
    fn sticky_prompt_visibility_and_block_selection_match_output() {
        let mut r = Rig::new(40, 5, 200);
        r.command("cargo test --lib", 8, 0);
        // At bottom: prompt scrolled off top (line 0 < first_visible), output rows 1..=8 end at 8.
        // Viewport has 5 rows: first_visible = 10 - 5 = 5? Let's check with GridMeta!
        let meta = GridMeta::from_term(&r.term);
        let sticky = r.st.sticky_prompt_for(meta, true).expect("sticky shown");
        assert_eq!(sticky.command, "cargo test --lib");
        assert!(!sticky.failed);

        // Disabled setting hides sticky prompt.
        assert!(r.st.sticky_prompt_for(meta, false).is_none());

        // Scroll up to top so prompt is visible again -> sticky hides.
        r.term.scroll_display(Scroll::Top);
        let meta_top = GridMeta::from_term(&r.term);
        assert!(r.st.sticky_prompt_for(meta_top, true).is_none());

        // Block selection selects the exact command output.
        let prompt_line = r.st.marks.records()[0].prompt.line;
        let (start, end) =
            r.st.block_output_at_prompt(&r.term, prompt_line)
                .expect("block output");
        let sel = block_selection(&r.term, start, end).expect("selection");
        r.term.selection = Some(sel);
        let selected = r.term.selection_to_string().expect("selected text");
        let (copied, _) = r.st.block_output_text(&r.term, start, end).expect("copied");
        assert_eq!(selected.trim_end(), copied.trim_end());
    }

    #[test]
    fn zero_output_command_returns_none_from_block_selection() {
        let mut r = Rig::new(40, 10, 100);
        // Run `true`: C and D land on the exact same line and column (start == end).
        r.feed(
            b"\x1b]133;A\x07$ \x1b]133;B\x07true\r\n\x1b]133;C\x07\x1b]133;D;0\x07\x1b]133;A\x07$ ",
        );
        let rec = &r.st.marks.records()[0];
        let (start, end) = rec.output_span().expect("output span");
        assert_eq!(start, end);
        assert_eq!(rec.output_last_row(), None);
        assert_eq!(block_selection(&r.term, start, end), None);
    }

    #[test]
    fn current_input_line_prefers_osc133_b_mark_and_joins_wrapped_rows() {
        let mut r = Rig::new(20, 6, 50);
        // Prompt with OSC 133;A and 133;B, followed by a command that wraps across two rows.
        r.feed(b"\x1b]133;A\x07user@prod:~$ \x1b]133;B\x07sudo rm -rf /var/www");
        let got =
            r.st.current_input_line(&r.term, 4096)
                .expect("should read command");
        assert_eq!(got, "sudo rm -rf /var/www");
    }

    #[test]
    fn current_input_line_falls_back_to_wrapped_cursor_line_without_marks() {
        let mut r = Rig::new(16, 6, 50);
        r.feed(b"root@prod:~# rm -rf /etc");
        let got =
            r.st.current_input_line(&r.term, 4096)
                .expect("fallback line");
        assert_eq!(got, "root@prod:~# rm -rf /etc");
    }

    #[test]
    fn current_input_line_ignores_finished_osc133_mark_and_alt_screen() {
        let mut r = Rig::new(40, 6, 50);
        r.command("echo ok", 1, 0);
        // After D mark with no new A/B mark, typing a new line uses fallback (not old B mark).
        r.feed(b"$ reboot");
        assert_eq!(
            r.st.current_input_line(&r.term, 4096).as_deref(),
            Some("$ reboot")
        );
        // Alternate screen returns None.
        r.feed(b"\x1b[?1049hrm -rf /");
        assert_eq!(r.st.current_input_line(&r.term, 4096), None);
    }

    #[test]
    fn current_input_line_bounds_rows_and_max_bytes_on_utf8_boundary() {
        let mut r = Rig::new(10, 12, 50);
        // 10 rows of wrapped text (100 bytes) -> capped to 8 rows (80 chars) and also max_bytes.
        let long = "a".repeat(100);
        r.feed(long.as_bytes());
        let capped_rows = r.st.current_input_line(&r.term, 4096).expect("capped rows");
        assert!(capped_rows.len() <= 80, "len={}", capped_rows.len());

        // UTF-8 boundary truncation (multi-byte char 'é' is 2 bytes).
        let mut r2 = Rig::new(40, 4, 50);
        r2.feed("ééééé".as_bytes());
        let capped_bytes = r2.st.current_input_line(&r2.term, 5).expect("utf8 cut");
        assert_eq!(capped_bytes, "éé");
    }

    #[test]
    fn stale_grid_meta_queries_do_not_rewind_epoch_or_wipe_marks() {
        let mut r = Rig::new(40, 10, 100);
        // Capture a stale GridMeta at epoch 0.
        let stale_meta = GridMeta::from_term(&r.term);
        assert_eq!(stale_meta.epoch, 0);

        // Reset terminal (RIS -> epoch 1) and record a command mark under epoch 1.
        r.feed(b"\x1bc");
        r.command("echo hi", 1, 0);
        assert_eq!(r.st.marks.records().len(), 1);
        let live_meta = GridMeta::from_term(&r.term);
        assert_eq!(live_meta.epoch, 1);

        // Stale UI queries must return empty/None without rewinding self.epoch or clearing marks.
        assert!(r.st.gutter_blocks_for(stale_meta).is_empty());
        assert!(r.st.sticky_prompt_for(stale_meta, true).is_none());
        assert_eq!(r.st.marks.records().len(), 1);
        assert!(!r.st.sync_meta(stale_meta));
        assert_eq!(r.st.marks.records().len(), 1);

        // Live queries with epoch 1 still see the live mark.
        assert_eq!(r.st.gutter_blocks_for(live_meta).len(), 1);
    }

    /// Review blocker: an OUTPUT row ending in a backslash above the prompt must never hide the
    /// real command from the firewall.
    #[test]
    fn output_ending_in_a_backslash_never_hides_the_prompt_line() {
        let mut r = Rig::new(40, 10, 100);
        r.feed(b"echo \\\r\n$ rm -rf /");
        let read = r.st.current_input(&r.term, 4096).expect("a read");
        assert!(!read.marked);
        assert_eq!(read.text, "echo \\\n$ rm -rf /");
        assert!(
            read.candidates.iter().any(|c| c == "$ rm -rf /"),
            "{:?}",
            read.candidates
        );
    }

    #[test]
    fn a_blank_row_after_a_continued_command_still_reads_the_command() {
        let mut r = Rig::new(40, 10, 100);
        r.feed(b"rm -rf / \\\r\n");
        let read = r.st.current_input(&r.term, 4096).expect("a read");
        assert!(
            read.candidates.iter().any(|c| c.starts_with("rm -rf /")),
            "{:?}",
            read.candidates
        );
    }

    #[test]
    fn an_empty_prompt_reads_as_blank_but_still_says_if_it_was_marked() {
        let mut r = Rig::new(40, 10, 100);
        r.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        let read = r.st.current_input(&r.term, 4096).expect("a read");
        assert!(read.marked);
        assert_eq!(r.st.current_input_line(&r.term, 4096), None);
    }

    #[test]
    fn an_escaped_backslash_at_the_row_end_continues_nothing() {
        let mut r = Rig::new(40, 10, 100);
        r.feed(b"ls \\\\\r\n$ rm x");
        let read = r.st.current_input(&r.term, 4096).expect("a read");
        assert_eq!(read.text, "$ rm x");
        assert_eq!(read.candidates, vec!["$ rm x".to_string()]);
    }

    #[test]
    fn a_marked_line_longer_than_eight_rows_is_read_from_its_mark_whole() {
        // 10 columns, so 200 characters wrap over 20 rows: the head of the command, where the
        // `rm -rf` sits, is more than 8 rows above the cursor.
        let mut r = Rig::new(10, 40, 50);
        let line = format!("rm -rf / #{}", "x".repeat(190));
        assert_eq!(line.len(), 200);
        r.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        r.feed(line.as_bytes());
        let read = r.st.current_input(&r.term, 4096).expect("a read");
        assert!(read.marked, "the mark places the start however far up");
        assert_eq!(read.text, line);
        assert!(
            read.candidates.iter().any(|c| c.starts_with("rm -rf /")),
            "the head of the line is among the texts to check"
        );
    }

    #[test]
    fn a_line_cut_by_the_row_or_byte_limit_says_so() {
        // No marks: only 8 rows are read, so a longer wrapped line is cut.
        let mut r = Rig::new(10, 40, 50);
        r.feed(format!("rm -rf / #{}", "x".repeat(190)).as_bytes());
        let read = r.st.current_input(&r.term, 4096).expect("a read");
        assert!(read.cut, "20 rows read as 8");
        // A line that fits is not cut.
        let mut r = Rig::new(10, 40, 50);
        r.feed(b"ls -la");
        assert!(!r.st.current_input(&r.term, 4096).expect("a read").cut);
        // The byte limit cuts too, marked or not.
        let mut r = Rig::new(40, 40, 50);
        r.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        r.feed("y".repeat(300).as_bytes());
        assert!(r.st.current_input(&r.term, 100).expect("a read").cut);
        assert!(!r.st.current_input(&r.term, 4096).expect("a read").cut);
    }

    #[test]
    fn output_rows_ending_in_a_backslash_above_a_prompt_are_not_a_cut_line() {
        // Ten rows of output that end in a backslash, then an unmarked prompt line: the join walks
        // up into the output and stops at the row limit, but the command itself was read whole.
        let mut r = Rig::new(40, 30, 50);
        for _ in 0..10 {
            r.feed(b"output \\\r\n");
        }
        r.feed(b"$ ls -la");
        let read = r.st.current_input(&r.term, 4096).expect("a read");
        assert!(!read.cut, "{read:?}");
        assert!(read.candidates.iter().any(|c| c == "$ ls -la"));
        // A wrapped command line longer than the limit is still cut.
        let mut r = Rig::new(10, 40, 50);
        r.feed("x".repeat(120).as_bytes());
        assert!(r.st.current_input(&r.term, 4096).expect("a read").cut);
    }

    #[test]
    fn the_read_says_whether_a_prompt_mark_placed_the_start() {
        let mut r = Rig::new(40, 10, 100);
        r.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07rm -rf /");
        let read = r.st.current_input(&r.term, 4096).expect("a read");
        assert!(read.marked);
        assert!(read.text.ends_with("rm -rf /"));
    }

    #[test]
    fn a_backslash_continued_command_is_read_whole_without_marks() {
        let mut r = Rig::new(40, 10, 100);
        // No prompt marks: the reader falls back to the rows around the cursor.
        r.feed(b"$ rm \\\r\n> -rf /tmp/x");
        let line = r.st.current_input_line(&r.term, 4096).expect("a line");
        assert_eq!(line, "$ rm \\\n> -rf /tmp/x");
        // A line that does not end in a backslash is not joined to the one above it.
        let mut r = Rig::new(40, 10, 100);
        r.feed(b"$ ls\r\n$ rm -rf /tmp/x");
        let line = r.st.current_input_line(&r.term, 4096).expect("a line");
        assert_eq!(line, "$ rm -rf /tmp/x");
    }

    #[test]
    fn last_output_says_why_there_is_nothing_to_copy() {
        let mut r = Rig::new(40, 20, 100);
        // No mark ever arrived: the shell has no integration.
        assert_eq!(
            r.st.last_output_checked(&r.term),
            Err(LastOutputMiss::NoIntegration)
        );
        // A prompt, no command ended yet.
        r.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07");
        assert_eq!(
            r.st.last_output_checked(&r.term),
            Err(LastOutputMiss::NoFinishedCommand)
        );
        // A command that printed nothing.
        r.command("quiet", 0, 0);
        assert_eq!(
            r.st.last_output_checked(&r.term),
            Err(LastOutputMiss::Empty)
        );
        // A command with output copies.
        // The state already saw a newer screen than this snapshot: its own reason.
        r.st.epoch += 1;
        assert_eq!(
            r.st.last_output_checked(&r.term),
            Err(LastOutputMiss::Stale)
        );
        r.st.epoch -= 1;
        r.command("loud", 2, 0);
        let (text, cut) = r.st.last_output_checked(&r.term).expect("copies");
        assert!(!cut && text.starts_with("loud-out-0"), "{text}");
        // Every reason has its own sentence.
        let all = [
            LastOutputMiss::NoTerminal,
            LastOutputMiss::FullScreen,
            LastOutputMiss::Stale,
            LastOutputMiss::NoIntegration,
            LastOutputMiss::NoFinishedCommand,
            LastOutputMiss::ScrolledOut,
            LastOutputMiss::Empty,
        ];
        let texts: std::collections::HashSet<_> = all.iter().map(|m| m.message()).collect();
        assert_eq!(texts.len(), all.len());
    }

    #[test]
    fn output_text_bounded_enforces_lines_and_bytes_and_tracks_seq() {
        let mut r = Rig::new(40, 20, 100);
        assert!(!r.st.command_seen());
        assert_eq!(r.st.last_started_seq(), 0);
        r.command("seq1", 6, 0);
        assert!(r.st.command_seen());
        assert_eq!(r.st.last_started_seq(), 1);
        assert_eq!(r.st.command_for_seq(1).as_deref(), Some("seq1"));

        let (text, trunc) =
            r.st.output_text_for_seq(&r.term, 1, 4096, 3)
                .expect("bounded lines");
        assert!(trunc);
        assert_eq!(text, "seq1-out-0\nseq1-out-1\nseq1-out-2");

        let (text_b, trunc_b) =
            r.st.output_text_for_seq(&r.term, 1, 15, 100)
                .expect("bounded bytes");
        assert!(trunc_b);
        assert!(text_b.len() <= 15);
    }

    #[test]
    fn scrollbar_marks_for_returns_marks_in_grid_and_respects_alt_screen_and_epoch() {
        let mut r = Rig::new(40, 10, 50);
        r.command("ok-cmd", 3, 0);
        r.command("bad-cmd", 3, 2);

        let meta = GridMeta::from_term(&r.term);
        let marks = r.st.scrollbar_marks_for(meta);
        assert_eq!(marks.len(), 2);
        assert!(!marks[0].failed && marks[0].finished);
        assert!(marks[1].failed && marks[1].finished);
        assert!(marks[0].prompt_line < marks[1].prompt_line);

        // Alternate screen hides marks.
        let mut alt = meta;
        alt.alt_screen = true;
        assert!(r.st.scrollbar_marks_for(alt).is_empty());

        // Mismatched epoch (after RIS reset) hides stale marks.
        let mut stale = meta;
        stale.epoch = meta.epoch.wrapping_add(1);
        assert!(r.st.scrollbar_marks_for(stale).is_empty());
    }

    #[test]
    fn last_finished_command_returns_latest_finished_exit_and_duration() {
        let mut r = Rig::new(40, 10, 50);
        assert_eq!(r.st.last_finished_command(), None);
        r.command("ok-cmd", 1, 0);
        let (exit, dur) = r.st.last_finished_command().expect("first finished");
        assert_eq!(exit, Some(0));
        assert!(dur.is_some());
        r.command("fail-cmd", 1, 127);
        let (exit2, dur2) = r.st.last_finished_command().expect("second finished");
        assert_eq!(exit2, Some(127));
        assert!(dur2.is_some());
    }
}
