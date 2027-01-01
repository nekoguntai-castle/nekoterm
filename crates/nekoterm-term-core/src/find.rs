//! Searching the terminal's text, scrollback included: the model behind the find bar.
//!
//! Pure data and functions, no window: the query and its two options, the list of matches (found
//! over the emulator's whole grid with `alacritty_terminal`'s regex search, which reads a line
//! that wrapped over several rows as one line), the current match, and next / previous with
//! wrap-around. The bar (`find_bar`) and the view only draw it and feed it keys.
//!
//! Matches are kept in *stable* row numbers (`Grid::scrolled_lines() + line`, the same numbering
//! the command marks use), so a match keeps its number while output scrolls the screen, and the
//! current match stays the current match when the list is searched again.

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Direction, Line, Point};
use alacritty_terminal::term::search::{RegexIter, RegexSearch};
use alacritty_terminal::term::{Term, TermMode};

/// The most matches kept. A search that finds more says so ("10000+") and still works over the
/// first ones; it never grows without bound on a pattern like `.`.
pub const MAX_MATCHES: usize = 10_000;

/// The longest query kept.
pub const MAX_QUERY_CHARS: usize = 1_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FindOptions {
    /// Letters must match in case. Off: `a` finds `A`.
    pub case_sensitive: bool,
    /// Match whole words only (enforced on cell boundaries, not via regex `\b`, because
    /// `alacritty_terminal`'s hybrid DFA rejects Unicode word-boundary look-arounds).
    pub whole_word: bool,
    /// The query is a regular expression. Off: it is the literal text.
    pub regex: bool,
}

/// A cell in stable coordinates: `row` is `scrolled_lines + line`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pos {
    pub row: i64,
    pub col: usize,
}

/// One match: first and last cell, both included. A match of a wrapped line spans several rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub start: Pos,
    pub end: Pos,
}

impl Span {
    /// The columns of this match on stable row `row`, given the terminal's width: `None` when the
    /// match does not touch the row.
    pub fn cols_on(&self, row: i64, columns: usize) -> Option<std::ops::RangeInclusive<usize>> {
        if row < self.start.row || row > self.end.row || columns == 0 {
            return None;
        }
        let first = if row == self.start.row {
            self.start.col
        } else {
            0
        };
        let last = if row == self.end.row {
            self.end.col
        } else {
            columns - 1
        };
        (first <= last).then_some(first..=last)
    }
}

/// Did a step go past the end (or the start) and come round?
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Moved to another match without wrapping.
    Moved,
    /// Wrapped from the last match to the first, or the first to the last.
    Wrapped,
    /// Nothing to move to (no matches).
    None,
}

#[derive(Debug, Default)]
pub struct Finder {
    query: String,
    opts: FindOptions,
    matches: Vec<Span>,
    current: Option<usize>,
    /// The query is a regular expression that does not compile (the reason, short).
    error: Option<String>,
    /// More than [`MAX_MATCHES`] were found; the rest are not kept.
    truncated: bool,
    /// The query or options changed since the list was made: the next search picks a fresh
    /// current match instead of keeping the old one.
    fresh: bool,
    /// Cached compiled `RegexSearch` for `(query, opts)` so output refreshes don't recompile.
    compiled: Option<(String, FindOptions, RegexSearch)>,
    /// Grid metadata from the last completed scan, for incremental tail refreshes.
    last_epoch: u64,
    last_cols: usize,
    last_screen_lines: usize,
    last_alt_screen: bool,
    last_scrolled: Option<i64>,
    /// A search that is still going (see [`Scan`]); the list above is the one before it.
    scan: Option<Scan>,
    scan_prev: Option<Span>,
    scan_fresh: bool,
    scan_anchor: Option<Pos>,
    /// The last search gave up after this many steps (or matches).
    stopped_at: Option<usize>,
}

impl Finder {
    pub fn new() -> Finder {
        Finder::default()
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn options(&self) -> FindOptions {
        self.opts
    }

    /// Set the query. `true` when it changed (the list is stale until the next [`Finder::search`]).
    pub fn set_query(&mut self, q: &str) -> bool {
        if self.query.chars().eq(q.chars().take(MAX_QUERY_CHARS)) {
            return false;
        }
        self.query = q.chars().take(MAX_QUERY_CHARS).collect();
        self.fresh = true;
        true
    }

    pub fn set_options(&mut self, o: FindOptions) -> bool {
        if self.opts == o {
            return false;
        }
        self.opts = o;
        self.fresh = true;
        true
    }

    #[cfg(test)]
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.matches.len()
    }

    /// All currently known matches in ascending grid order (used by the scrollbar overview rail).
    pub fn matches(&self) -> &[Span] {
        &self.matches
    }

    pub fn current_index(&self) -> Option<usize> {
        self.current
    }

    pub fn current(&self) -> Option<Span> {
        self.current.and_then(|i| self.matches.get(i).copied())
    }

    #[cfg(test)]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// The matches that touch stable rows `first..=last`, with their index in the list.
    pub fn visible(&self, first: i64, last: i64) -> impl Iterator<Item = (usize, &Span)> {
        let from = self.matches.partition_point(|m| m.end.row < first);
        self.matches
            .iter()
            .enumerate()
            .skip(from)
            .take_while(move |(_, m)| m.start.row <= last)
    }

    /// Search the whole grid again, all at once (what the tests and a caller with nothing else to
    /// do use). The bar uses [`Finder::begin`] and [`Finder::advance`] in time slices instead.
    pub fn search<T>(&mut self, term: &Term<T>, anchor: Pos) {
        self.begin(anchor);
        while !self.advance(term, std::time::Duration::MAX) {}
    }

    /// Compile and cache the regex for the current query and options (safe to call without
    /// holding the terminal lock).
    pub fn prepare(&mut self) {
        if self.query.is_empty() {
            self.compiled = None;
            self.error = None;
            return;
        }
        if self
            .compiled
            .as_ref()
            .is_some_and(|(q, o, _)| q == &self.query && *o == self.opts)
        {
            self.error = None;
            return;
        }
        // If an earlier scan for the same (query, opts) owns the compiled regex, take it back.
        if let Some(mut old_scan) = self.scan.take()
            && old_scan.key.as_ref() == Some(&(self.query.clone(), self.opts))
            && let Some(r) = old_scan.regex.take()
        {
            self.compiled = Some((self.query.clone(), self.opts, r));
            self.error = None;
            return;
        }
        match RegexSearch::new(&pattern(&self.query, self.opts)) {
            Ok(r) => {
                self.compiled = Some((self.query.clone(), self.opts, r));
                self.error = None;
            }
            Err(why) => {
                self.compiled = None;
                self.matches.clear();
                self.current = None;
                self.truncated = false;
                self.last_scrolled = None;
                self.error = Some(short_reason(&*why));
            }
        }
    }

    /// Force the next search to rescan the whole grid (after a resize or session replacement).
    pub fn invalidate_incremental(&mut self) {
        self.last_scrolled = None;
    }

    /// Abort an in-flight multi-slice scan, preserving its compiled regex if it still matches
    /// `(query, opts)`.
    pub fn abort_scan(&mut self) {
        if let Some(mut old_scan) = self.scan.take()
            && old_scan.key.as_ref() == Some(&(self.query.clone(), self.opts))
            && let Some(r) = old_scan.regex.take()
        {
            self.compiled = Some((self.query.clone(), self.opts, r));
        }
        self.scan_prev = None;
        self.scan_fresh = false;
        self.scan_anchor = None;
    }

    /// Clear cached matches and abort any running scan (e.g., when a session restarts).
    pub fn clear_matches(&mut self) {
        self.abort_scan();
        self.matches.clear();
        self.current = None;
        self.truncated = false;
        self.stopped_at = None;
        self.last_scrolled = None;
        self.fresh = true;
    }

    /// Start a search. A new query (or new options) picks the match nearest above `anchor` (the
    /// bottom of what is shown; the first match when none is above), because what people look for
    /// is usually recent; a search of the same query (output arrived, a resize) keeps the current
    /// match, or the next one after it when it is gone. The list before stays until the search
    /// ends ([`Finder::advance`] says when).
    pub fn begin(&mut self, anchor: Pos) {
        self.scan_prev = self.current();
        self.scan_fresh = std::mem::take(&mut self.fresh);
        self.scan_anchor = Some(anchor);
        let was_stopped = self.stopped_at.take().is_some();
        self.prepare();
        if self.error.is_some() {
            self.scan = None;
            return;
        }
        let regex = self.compiled.take();
        let incremental =
            (!self.scan_fresh && !self.truncated && !was_stopped && self.error.is_none())
                .then_some(self.last_scrolled)
                .flatten()
                .map(|s| {
                    (
                        self.last_epoch,
                        self.last_cols,
                        self.last_screen_lines,
                        self.last_alt_screen,
                        s,
                    )
                });
        let mut s = Scan::from_compiled(regex);
        s.incremental = incremental;
        self.scan = Some(s);
    }

    /// Work on the search for at most `budget` (the caller holds the terminal's lock only for the
    /// call). `true` when no search is going any more: it ended, or there was none.
    pub fn advance<T>(&mut self, term: &Term<T>, budget: std::time::Duration) -> bool {
        let Some(scan) = self.scan.as_mut() else {
            return true;
        };
        if scan.started_at_scrolled.is_none() {
            let base = i64::try_from(term.grid().scrolled_lines()).unwrap_or(i64::MAX);
            let epoch = term.grid().epoch();
            let cols = term.columns();
            let screen_lines = term.screen_lines();
            let alt_screen = term.mode().contains(TermMode::ALT_SCREEN);
            scan.started_at_scrolled = Some(base);
            scan.epoch = epoch;
            scan.cols = cols;
            scan.screen_lines = screen_lines;
            scan.alt_screen = alt_screen;
            if let Some((prev_epoch, prev_cols, prev_rows, prev_alt, prev_scrolled)) =
                scan.incremental.take()
                && epoch == prev_epoch
                && cols == prev_cols
                && screen_lines == prev_rows
                && alt_screen == prev_alt
                && base >= prev_scrolled
            {
                let top = base.saturating_add(i64::from(term.topmost_line().0));
                let bottom = base.saturating_add(i64::from(term.bottommost_line().0));
                let mut from = prev_scrolled.max(top).min(bottom.saturating_add(1));
                let last_col = term.last_column();
                let mut backed = 0;
                while from > top
                    && backed < MAX_WRAP_EXTEND
                    && term.grid()[Line((from - 1 - base) as i32)][last_col]
                        .flags
                        .contains(alacritty_terminal::term::cell::Flags::WRAPLINE)
                {
                    from -= 1;
                    backed += 1;
                }
                if from > top && backed < MAX_WRAP_EXTEND {
                    let lo = self.matches.partition_point(|m| m.start.row < top);
                    let hi = lo + self.matches[lo..].partition_point(|m| m.end.row < from);
                    scan.prefix_keep = Some((lo, hi));
                    scan.next_row = from;
                    scan.existing_matches = hi.saturating_sub(lo);
                }
            }
        } else if term.grid().epoch() != scan.epoch
            || term.columns() != scan.cols
            || term.screen_lines() != scan.screen_lines
            || term.mode().contains(TermMode::ALT_SCREEN) != scan.alt_screen
            || i64::try_from(term.grid().scrolled_lines()).unwrap_or(i64::MAX)
                < scan.started_at_scrolled.unwrap_or(0)
        {
            // Grid reset, resized, or switched screens mid-scan: restart as a clean full scan.
            scan.prefix_keep = None;
            scan.existing_matches = 0;
            scan.spans.clear();
            scan.next_row = i64::MIN;
            scan.steps = 0;
            scan.truncated = false;
            scan.stopped_at = None;
            scan.empty = false;
            scan.done = scan.regex.is_none();
            scan.epoch = term.grid().epoch();
            scan.cols = term.columns();
            scan.screen_lines = term.screen_lines();
            scan.alt_screen = term.mode().contains(TermMode::ALT_SCREEN);
            scan.started_at_scrolled =
                Some(i64::try_from(term.grid().scrolled_lines()).unwrap_or(i64::MAX));
        }
        if !scan.step(term, budget) {
            return false;
        }
        let Some(mut scan) = self.scan.take() else {
            return true;
        };
        if let (Some((q, o)), Some(r)) = (scan.key.take(), scan.regex.take())
            && q == self.query
            && o == self.opts
        {
            self.compiled = Some((q, o, r));
        }
        if scan.empty {
            self.matches.clear();
            self.current = None;
            self.truncated = false;
            self.last_scrolled = None;
            self.error = Some("The pattern matches empty text".to_string());
            return true;
        }
        if let Some((lo, hi)) = scan.prefix_keep {
            self.matches.drain(hi..);
            self.matches.drain(..lo);
            let cur_top = stable_row(term, term.topmost_line());
            let drop_scrolled = self.matches.partition_point(|m| m.start.row < cur_top);
            if drop_scrolled > 0 {
                self.matches.drain(..drop_scrolled);
            }
            self.matches.extend(scan.spans);
        } else {
            self.matches = scan.spans;
        }
        self.last_epoch = scan.epoch;
        self.last_cols = scan.cols;
        self.last_screen_lines = scan.screen_lines;
        self.last_alt_screen = scan.alt_screen;
        self.last_scrolled = scan.started_at_scrolled;
        self.truncated = scan.truncated;
        self.stopped_at = scan.stopped_at;
        let (previous, fresh) = (self.scan_prev.take(), self.scan_fresh);
        let anchor = self.scan_anchor.take().unwrap_or(Pos { row: 0, col: 0 });
        self.current = match previous {
            _ if self.matches.is_empty() => None,
            Some(prev) if !fresh => {
                let i = self.matches.partition_point(|m| m.start < prev.start);
                Some(i.min(self.matches.len() - 1))
            }
            _ => {
                let k = self.matches.partition_point(|m| m.start <= anchor);
                Some(k.saturating_sub(1))
            }
        };
        true
    }

    /// A search is going (the list shown is the one before it).
    pub fn is_scanning(&self) -> bool {
        self.scan.is_some()
    }

    /// The query or options changed and no search has started for them yet.
    pub fn is_stale(&self) -> bool {
        self.fresh
    }

    /// Go to the next match; after the last one, the first.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Step {
        self.step(true)
    }

    /// Go to the previous match; before the first one, the last.
    pub fn previous(&mut self) -> Step {
        self.step(false)
    }

    fn step(&mut self, forward: bool) -> Step {
        let n = self.matches.len();
        if n == 0 {
            self.current = None;
            return Step::None;
        }
        let Some(i) = self.current.filter(|i| *i < n) else {
            self.current = Some(if forward { 0 } else { n - 1 });
            return Step::Moved;
        };
        let (next, wrapped) = match (forward, i) {
            (true, i) if i + 1 == n => (0, true),
            (true, i) => (i + 1, false),
            (false, 0) => (n - 1, true),
            (false, i) => (i - 1, false),
        };
        self.current = Some(next);
        if wrapped { Step::Wrapped } else { Step::Moved }
    }

    /// Set the current match to the first match covering `stable_row` (or starting on it).
    /// Returns `true` when a match on that row was selected.
    pub fn set_current_for_row(&mut self, stable_row: i64) -> bool {
        if let Some(i) = self
            .matches
            .iter()
            .position(|m| m.start.row <= stable_row && m.end.row >= stable_row)
        {
            self.current = Some(i);
            return true;
        }
        false
    }

    /// "3 of 17" for the bar; "No matches"; "Not a valid pattern" for a regex that does not
    /// compile; empty without a query.
    pub fn label(&self) -> String {
        if self.query.is_empty() {
            return String::new();
        }
        if self.error.is_some() {
            return "Not a valid pattern".to_string();
        }
        if self.fresh || self.scan.is_some() {
            return "Searching...".to_string();
        }
        let stopped = self
            .stopped_at
            .map(|n| format!(" (search stopped at {n})"))
            .unwrap_or_default();
        match self.current {
            Some(i) => format!(
                "{} of {}{}{stopped}",
                i + 1,
                self.matches.len(),
                if self.truncated { "+" } else { "" }
            ),
            None => format!("No matches{stopped}"),
        }
    }
}

/// The stable row of a grid line.
pub fn stable_row<T>(term: &Term<T>, line: Line) -> i64 {
    let base = i64::try_from(term.grid().scrolled_lines()).unwrap_or(i64::MAX);
    base.saturating_add(i64::from(line.0))
}

/// The grid line of a stable row (it may be above the history: the caller checks).
pub fn line_of_row<T>(term: &Term<T>, row: i64) -> i64 {
    let base = i64::try_from(term.grid().scrolled_lines()).unwrap_or(i64::MAX);
    row.saturating_sub(base)
}

/// The cell at the bottom right of what is shown (where a fresh search looks upwards from).
pub fn viewport_anchor<T>(term: &Term<T>) -> Pos {
    let line = term.screen_lines() as i64 - 1 - term.grid().display_offset() as i64;
    Pos {
        row: stable_row(term, Line(line as i32)),
        col: term.columns().saturating_sub(1),
    }
}

/// Escape `text` so a regex matches it literally.
pub fn escape_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        if "\\.+*?()|[]{}^$#&-~".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The pattern the emulator's search is given: the query (escaped unless it is a regex), with the
/// case rule written into it, because the emulator's own default is "smart case".
fn pattern(query: &str, opts: FindOptions) -> String {
    let body = if opts.regex {
        query.to_string()
    } else {
        escape_literal(query)
    };
    let flag = if opts.case_sensitive { "(?-i)" } else { "(?i)" };
    format!("{flag}(?:{body})")
}

/// How long one slice of a search may hold the terminal for.
pub const SLICE: std::time::Duration = std::time::Duration::from_millis(5);

/// Lines searched between two looks at the clock.
const CHUNK_LINES: i64 = 200;

/// The most regex hits (empty ones included) one search looks at before it stops.
const MAX_STEPS: usize = 100_000;

/// The most rows added to a chunk to keep a wrapped line whole.
const MAX_WRAP_EXTEND: i64 = 10_000;

/// A search of the whole grid, done in pieces: a chunk of lines at a time, so the caller can stop
/// between pieces (let go of the terminal's lock, draw a frame, read keys) and so a huge
/// scrollback or a pattern that matches everywhere cannot hold anything for long. Rows are stable
/// rows (see the module doc), so output arriving between two pieces does not move the place.
#[derive(Debug)]
pub struct Scan {
    key: Option<(String, FindOptions)>,
    regex: Option<RegexSearch>,
    whole_word: bool,
    max_matches: usize,
    next_row: i64,
    spans: Vec<Span>,
    existing_matches: usize,
    prefix_keep: Option<(usize, usize)>,
    incremental: Option<(u64, usize, usize, bool, i64)>,
    started_at_scrolled: Option<i64>,
    epoch: u64,
    cols: usize,
    screen_lines: usize,
    alt_screen: bool,
    steps: usize,
    truncated: bool,
    stopped_at: Option<usize>,
    /// The pattern matched empty text: it is refused (it marks nothing and costs a step a cell).
    empty: bool,
    done: bool,
}

impl Scan {
    fn from_compiled(compiled: Option<(String, FindOptions, RegexSearch)>) -> Scan {
        Self::from_compiled_with_limit(compiled, MAX_MATCHES)
    }

    fn from_compiled_with_limit(
        compiled: Option<(String, FindOptions, RegexSearch)>,
        max_matches: usize,
    ) -> Scan {
        let whole_word = compiled.as_ref().is_some_and(|(_, o, _)| o.whole_word);
        let (key, regex) = match compiled {
            Some((q, o, r)) => (Some((q, o)), Some(r)),
            None => (None, None),
        };
        Scan {
            done: regex.is_none(),
            key,
            regex,
            whole_word,
            max_matches: max_matches.max(1),
            next_row: i64::MIN,
            spans: Vec::new(),
            existing_matches: 0,
            prefix_keep: None,
            incremental: None,
            started_at_scrolled: None,
            epoch: 0,
            cols: 0,
            screen_lines: 0,
            alt_screen: false,
            steps: 0,
            truncated: false,
            stopped_at: None,
            empty: false,
        }
    }

    /// An empty query has nothing to find; `Err` is a short reason for a pattern that does not
    /// compile.
    pub fn new(query: &str, opts: FindOptions) -> Result<Scan, String> {
        Self::with_max_matches(query, opts, MAX_MATCHES)
    }

    /// Like [`Scan::new`], with a custom cap on retained matches (used by cross-tab search).
    pub fn with_max_matches(
        query: &str,
        opts: FindOptions,
        max_matches: usize,
    ) -> Result<Scan, String> {
        let compiled = if query.is_empty() {
            None
        } else {
            let trimmed: String = query.chars().take(MAX_QUERY_CHARS).collect();
            let r = RegexSearch::new(&pattern(&trimmed, opts)).map_err(|e| short_reason(&*e))?;
            Some((trimmed, opts, r))
        };
        Ok(Self::from_compiled_with_limit(compiled, max_matches))
    }

    pub fn spans(&self) -> &[Span] {
        &self.spans
    }

    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    pub fn is_empty_match(&self) -> bool {
        self.empty
    }

    /// Search on for at most `budget` (checked between chunks of lines). `true` when finished.
    pub fn step<T>(&mut self, term: &Term<T>, budget: std::time::Duration) -> bool {
        let started = std::time::Instant::now();
        let base = i64::try_from(term.grid().scrolled_lines()).unwrap_or(i64::MAX);
        let top = base.saturating_add(i64::from(term.topmost_line().0));
        let bottom = base.saturating_add(i64::from(term.bottommost_line().0));
        let last_col = term.last_column();
        while !self.done {
            let Some(regex) = self.regex.as_mut() else {
                self.done = true;
                break;
            };
            let from = self.next_row.max(top);
            if from > bottom {
                self.done = true;
                break;
            }
            let mut to = (from + CHUNK_LINES - 1).min(bottom);
            // A match never crosses the end of a line, but a line may wrap over many rows: keep
            // it whole (up to a limit).
            let limit = (to + MAX_WRAP_EXTEND).min(bottom);
            while to < limit
                && term.grid()[Line((to - base) as i32)][last_col]
                    .flags
                    .contains(alacritty_terminal::term::cell::Flags::WRAPLINE)
            {
                to += 1;
            }
            let start = Point::new(Line((from - base) as i32), Column(0));
            let end = Point::new(Line((to - base) as i32), last_col);
            for m in RegexIter::new(start, end, Direction::Right, term, regex) {
                self.steps += 1;
                let (a, b) = (*m.start(), *m.end());
                if (b.line, b.column) < (a.line, a.column) {
                    self.empty = true;
                    self.done = true;
                    break;
                }
                if self.steps >= MAX_STEPS {
                    self.stopped_at = Some(self.steps);
                    self.done = true;
                    break;
                }
                if self.whole_word && !span_has_word_boundaries(term, a, b) {
                    continue;
                }
                if self.existing_matches + self.spans.len() == self.max_matches {
                    self.truncated = true;
                    self.stopped_at = Some(self.max_matches);
                    self.done = true;
                    break;
                }
                self.spans.push(Span {
                    start: Pos {
                        row: stable_row(term, a.line),
                        col: a.column.0,
                    },
                    end: Pos {
                        row: stable_row(term, b.line),
                        col: b.column.0,
                    },
                });
            }
            self.next_row = to + 1;
            if !self.done && started.elapsed() >= budget {
                break;
            }
        }
        self.done
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Step one cell backward on the same logical line (crossing `Flags::WRAPLINE` upward).
fn step_back_logical<T>(term: &Term<T>, p: Point) -> Option<Point> {
    if p.column.0 > 0 {
        return Some(Point::new(p.line, Column(p.column.0 - 1)));
    }
    if p.line <= term.topmost_line() {
        return None;
    }
    let prev_line = Line(p.line.0 - 1);
    let last_col = term.last_column();
    if term.grid()[prev_line][last_col]
        .flags
        .contains(alacritty_terminal::term::cell::Flags::WRAPLINE)
    {
        Some(Point::new(prev_line, last_col))
    } else {
        None
    }
}

/// Step one cell forward on the same logical line (crossing `Flags::WRAPLINE` downward).
fn step_forward_logical<T>(term: &Term<T>, p: Point) -> Option<Point> {
    let last_col = term.last_column();
    if p.column < last_col {
        return Some(Point::new(p.line, Column(p.column.0 + 1)));
    }
    if p.line >= term.bottommost_line() {
        return None;
    }
    if term.grid()[p.line][last_col]
        .flags
        .contains(alacritty_terminal::term::cell::Flags::WRAPLINE)
    {
        Some(Point::new(Line(p.line.0 + 1), Column(0)))
    } else {
        None
    }
}

fn is_spacer(flags: alacritty_terminal::term::cell::Flags) -> bool {
    use alacritty_terminal::term::cell::Flags;
    flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
}

/// Logical preceding character before `p` (skipping wide-char spacers, staying within the same
/// wrapped logical line).
fn prev_logical_char<T>(term: &Term<T>, p: Point) -> Option<char> {
    let mut cur = p;
    for _ in 0..4 {
        cur = step_back_logical(term, cur)?;
        let cell = &term.grid()[cur];
        if !is_spacer(cell.flags) {
            return Some(cell.c);
        }
    }
    None
}

/// Logical following character after `p` (skipping wide-char spacers, staying within the same
/// wrapped logical line).
fn next_logical_char<T>(term: &Term<T>, p: Point) -> Option<char> {
    let mut cur = p;
    for _ in 0..4 {
        cur = step_forward_logical(term, cur)?;
        let cell = &term.grid()[cur];
        if !is_spacer(cell.flags) {
            return Some(cell.c);
        }
    }
    None
}

/// Resolve `start` off a wide-char spacer onto the wide character's base cell:
/// - `WIDE_CHAR_SPACER` sits immediately after the base cell, so step backward.
/// - `LEADING_WIDE_CHAR_SPACER` sits at the end of a wrapped row before the base cell on the
///   next row, so step forward.
fn resolve_start_point<T>(term: &Term<T>, p: Point) -> Point {
    use alacritty_terminal::term::cell::Flags;
    let flags = term.grid()[p].flags;
    if flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
        let mut cur = p;
        for _ in 0..4 {
            let Some(next) = step_forward_logical(term, cur) else {
                break;
            };
            cur = next;
            if !is_spacer(term.grid()[cur].flags) {
                return cur;
            }
        }
    } else if flags.contains(Flags::WIDE_CHAR_SPACER) {
        let mut cur = p;
        for _ in 0..4 {
            let Some(prev) = step_back_logical(term, cur) else {
                break;
            };
            cur = prev;
            if !is_spacer(term.grid()[cur].flags) {
                return cur;
            }
        }
    }
    p
}

/// Resolve `end` off a trailing `WIDE_CHAR_SPACER` onto the wide character's base cell.
fn resolve_end_point<T>(term: &Term<T>, p: Point) -> Point {
    use alacritty_terminal::term::cell::Flags;
    if term.grid()[p].flags.contains(Flags::WIDE_CHAR_SPACER) {
        let mut cur = p;
        for _ in 0..4 {
            let Some(prev) = step_back_logical(term, cur) else {
                break;
            };
            cur = prev;
            if !is_spacer(term.grid()[cur].flags) {
                return cur;
            }
        }
    }
    p
}

/// Enforce whole-word boundaries on the matched cell range `[start, end]`:
/// - If the first matched char is a word char (`c.is_alphanumeric() || c == '_'`), the logical
///   preceding cell (crossing `Flags::WRAPLINE` and skipping wide-char spacers) must not be a word
///   char.
/// - Symmetrically, if the last matched char is a word char, the logical following cell must not
///   be a word char.
pub fn span_has_word_boundaries<T>(term: &Term<T>, start: Point, end: Point) -> bool {
    let start_base = resolve_start_point(term, start);
    let first_c = term.grid()[start_base].c;
    if is_word_char(first_c) && prev_logical_char(term, start_base).is_some_and(is_word_char) {
        return false;
    }
    let end_base = resolve_end_point(term, end);
    let last_c = term.grid()[end_base].c;
    if is_word_char(last_c) && next_logical_char(term, end_base).is_some_and(is_word_char) {
        return false;
    }
    true
}

/// Maximum characters extracted for one matching logical line.
const MAX_EXTRACTED_LINE_CHARS: usize = 4_096;

/// Extract unique logical lines containing at least one match in `spans`, up to `max_lines`.
///
/// Returns `(lines, truncated)` where each item is `(match_stable_row, line_text)`. Soft-wrapped
/// continuations (`Flags::WRAPLINE`) are joined into a single logical line and deduplicated so a
/// wrapped line with multiple matches appears once; control characters are tidied to spaces.
pub fn extract_matching_lines<T>(
    term: &Term<T>,
    spans: &[Span],
    max_lines: usize,
) -> (Vec<(i64, String)>, bool) {
    use alacritty_terminal::term::cell::Flags;
    if spans.is_empty() || max_lines == 0 {
        return (Vec::new(), !spans.is_empty());
    }
    let base = i64::try_from(term.grid().scrolled_lines()).unwrap_or(i64::MAX);
    let top = base.saturating_add(i64::from(term.topmost_line().0));
    let bottom = base.saturating_add(i64::from(term.bottommost_line().0));
    let cols = term.columns();
    if cols == 0 {
        return (Vec::new(), false);
    }
    let last_col = term.last_column();

    let mut out: Vec<(i64, String)> = Vec::new();
    let mut last_logical_start: Option<i64> = None;
    let mut truncated = false;

    for span in spans {
        let row = span.start.row;
        if row < top || row > bottom {
            continue;
        }
        // Walk up across WRAPLINE to find the logical line's first row.
        let mut logical_start = row;
        let mut back = 0;
        while logical_start > top
            && back < MAX_WRAP_EXTEND
            && term.grid()[Line((logical_start - 1 - base) as i32)][last_col]
                .flags
                .contains(Flags::WRAPLINE)
        {
            logical_start -= 1;
            back += 1;
        }
        if last_logical_start == Some(logical_start) {
            continue;
        }
        if out.len() >= max_lines {
            truncated = true;
            break;
        }
        last_logical_start = Some(logical_start);

        // Join this logical line forward across WRAPLINE continuations.
        let mut text = String::new();
        let mut cur_row = logical_start;
        let mut chars_pushed = 0usize;
        let mut fwd = 0;
        loop {
            let line = Line((cur_row - base) as i32);
            let grid_row = &term.grid()[line];
            for col in 0..cols {
                let cell = &grid_row[Column(col)];
                if is_spacer(cell.flags) {
                    continue;
                }
                if chars_pushed >= MAX_EXTRACTED_LINE_CHARS {
                    break;
                }
                let ch = if cell.c.is_control() { ' ' } else { cell.c };
                text.push(ch);
                chars_pushed += 1;
            }
            if chars_pushed >= MAX_EXTRACTED_LINE_CHARS
                || cur_row >= bottom
                || fwd >= MAX_WRAP_EXTEND
                || !grid_row[last_col].flags.contains(Flags::WRAPLINE)
            {
                break;
            }
            cur_row += 1;
            fwd += 1;
        }
        let trimmed = text.trim_end().to_string();
        out.push((row, trimmed));
    }

    (out, truncated)
}

#[cfg(test)]
/// Every match of `query` over the whole grid, scrollback included, top to bottom, and whether
/// the list was cut at [`MAX_MATCHES`]. An empty query has none. `Err` carries a short reason for
/// a pattern that does not compile or that matches empty text. All at once: see [`Scan`] for the
/// pieces.
pub fn find_all<T>(
    term: &Term<T>,
    query: &str,
    opts: FindOptions,
) -> Result<(Vec<Span>, bool), String> {
    let mut scan = Scan::new(query, opts)?;
    scan.step(term, std::time::Duration::MAX);
    if scan.empty {
        return Err("The pattern matches empty text".to_string());
    }
    Ok((scan.spans, scan.truncated))
}

fn short_reason(e: &dyn std::fmt::Display) -> String {
    let text = e.to_string();
    text.lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(120)
        .collect()
}

/// The display offset that shows `line` (a grid line, negative in the scrollback), or `None` when
/// it is shown already. A line that is not shown is brought to about the middle of the screen.
/// `covered_top` rows at the top are under the find bar: a match there is not shown either.
pub fn offset_to_show(
    line: i64,
    display_offset: usize,
    screen_lines: usize,
    history: usize,
    covered_top: usize,
) -> Option<usize> {
    let row_now = line + display_offset as i64;
    let first_seen = (covered_top as i64).min(screen_lines as i64 / 2);
    if row_now >= first_seen && row_now < screen_lines as i64 {
        return None;
    }
    let wanted = (screen_lines as i64 / 2) - line;
    let wanted = wanted.clamp(0, history as i64) as usize;
    (wanted != display_offset).then_some(wanted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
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

    /// A terminal fed known text.
    fn term_with(cols: usize, rows: usize, history: usize, text: &str) -> Term<VoidListener> {
        let config = Config {
            scrolling_history: history,
            ..Config::default()
        };
        let mut t = Term::new(config, &Dims(cols, rows), VoidListener);
        Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new()
            .advance(&mut t, text.as_bytes());
        t
    }

    fn lines(n: usize, f: impl Fn(usize) -> String) -> String {
        (0..n).map(|i| format!("{}\r\n", f(i))).collect()
    }

    fn opts(case_sensitive: bool, regex: bool) -> FindOptions {
        FindOptions {
            case_sensitive,
            whole_word: false,
            regex,
        }
    }

    fn opts_word(case_sensitive: bool, whole_word: bool, regex: bool) -> FindOptions {
        FindOptions {
            case_sensitive,
            whole_word,
            regex,
        }
    }

    fn found(t: &Term<VoidListener>, q: &str, o: FindOptions) -> Vec<Span> {
        find_all(t, q, o).expect("pattern").0
    }

    #[test]
    fn a_plain_query_finds_every_occurrence_on_screen_and_in_the_scrollback() {
        // 30 lines into a 5-row screen: most are in the scrollback.
        let t = term_with(40, 5, 100, &lines(30, |i| format!("row {i} needle")));
        let m = found(&t, "needle", opts(false, false));
        assert_eq!(m.len(), 30);
        assert!(
            m.windows(2).all(|w| w[0].start < w[1].start),
            "top to bottom"
        );
        // Each match is the six cells of the word, on its own row.
        for s in &m {
            assert_eq!(s.start.row, s.end.row);
            assert_eq!(s.end.col - s.start.col, 5);
        }
        let first_line = line_of_row(&t, m[0].start.row);
        assert!(first_line < 0, "the first match is in the scrollback");
    }

    #[test]
    fn an_empty_query_finds_nothing() {
        let t = term_with(20, 3, 10, "abc\r\n");
        assert_eq!(found(&t, "", opts(false, false)), vec![]);
    }

    #[test]
    fn case_is_ignored_unless_asked_for_even_with_capitals_in_the_query() {
        let t = term_with(30, 4, 10, "Error error ERROR\r\n");
        assert_eq!(found(&t, "error", opts(false, false)).len(), 3);
        assert_eq!(found(&t, "Error", opts(false, false)).len(), 3);
        assert_eq!(found(&t, "error", opts(true, false)).len(), 1);
        assert_eq!(found(&t, "ERROR", opts(true, false)).len(), 1);
    }

    #[test]
    fn a_literal_query_treats_regex_characters_as_text() {
        let t = term_with(30, 4, 10, "a.b axb (x) [y]\r\n");
        assert_eq!(found(&t, "a.b", opts(false, false)).len(), 1);
        assert_eq!(found(&t, "a.b", opts(false, true)).len(), 2);
        assert_eq!(found(&t, "(x)", opts(false, false)).len(), 1);
        assert_eq!(found(&t, "[y]", opts(false, false)).len(), 1);
    }

    #[test]
    fn a_regex_query_matches_a_pattern() {
        let t = term_with(40, 4, 10, "id=12 id=7 id=x\r\n");
        let m = found(&t, r"id=\d+", opts(false, true));
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].end.col - m[0].start.col, 4);
        assert_eq!(m[1].end.col - m[1].start.col, 3);
    }

    #[test]
    fn a_pattern_that_does_not_compile_is_an_error_not_a_panic() {
        let t = term_with(20, 3, 10, "abc\r\n");
        assert!(find_all(&t, "(unclosed", opts(false, true)).is_err());
        assert!(find_all(&t, "[", opts(false, true)).is_err());
        // The same text as a literal is fine.
        assert!(find_all(&t, "(unclosed", opts(false, false)).is_ok());
        let mut f = Finder::new();
        f.set_options(opts(false, true));
        f.set_query("(unclosed");
        f.search(&t, viewport_anchor(&t));
        assert_eq!(f.label(), "Not a valid pattern");
        assert!(f.error().is_some());
    }

    #[test]
    fn a_pattern_that_can_match_nothing_is_refused_or_gives_no_empty_matches() {
        let t = term_with(20, 3, 10, "xxabxx\r\n");
        for q in ["q*", "x*", "^", "$"] {
            match find_all(&t, q, opts(false, true)) {
                Err(_) => {}
                Ok((m, _)) => assert!(m.iter().all(|s| s.start <= s.end), "{q:?}: {m:?}"),
            }
        }
    }

    #[test]
    fn a_search_in_slices_finds_what_a_search_at_once_finds() {
        // Longer than a chunk, with a line that wraps over a chunk's end.
        let mut text = lines_of(398, "plain line with needle");
        text.push_str("0123456789needle0123456789needle\r\n");
        text.push_str(&lines_of(900, "another needle line"));
        let t = term_with(10, 5, 5000, &text);
        let all = find_all(&t, "needle", opts(false, false)).expect("all").0;
        assert!(all.len() > 900);
        let mut scan = Scan::new("needle", opts(false, false)).expect("scan");
        let mut slices = 0;
        // No time at all: each call does one chunk and no more.
        while !scan.step(&t, std::time::Duration::ZERO) {
            slices += 1;
            assert!(slices < 10_000, "a slice must make progress");
        }
        assert!(slices >= 2, "it really was in pieces ({slices})");
        assert_eq!(scan.spans, all);
    }

    #[test]
    fn output_between_slices_does_not_confuse_the_place() {
        let mut t = term_with(40, 5, 5000, &lines_of(1200, "hit hit"));
        let mut f = Finder::new();
        f.set_query("hit");
        f.begin(viewport_anchor(&t));
        assert!(
            !f.advance(&t, std::time::Duration::ZERO),
            "not done after one chunk"
        );
        assert!(f.is_scanning());
        assert_eq!(f.label(), "Searching...");
        // Output arrives and scrolls the rows while the search is half done.
        Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new()
            .advance(&mut t, lines_of(50, "hit hit").as_bytes());
        while !f.advance(&t, std::time::Duration::ZERO) {}
        assert_eq!(f.len(), 2 * 1250, "every line once, none twice");
    }

    #[test]
    fn a_search_that_hits_the_match_limit_says_where_it_stopped() {
        let text = lines_of(1000, &"a ".repeat(75));
        let t = term_with(150, 50, 5000, &text);
        let mut f = Finder::new();
        f.set_options(opts(false, true));
        f.set_query("a");
        f.search(&t, viewport_anchor(&t));
        assert_eq!(f.len(), MAX_MATCHES);
        assert!(
            f.label().contains("search stopped at 10000"),
            "{}",
            f.label()
        );
    }

    #[test]
    fn a_line_that_wrapped_over_rows_is_one_line_for_a_match() {
        // 10 columns: "abcdefghijklmnop" wraps after "j".
        let t = term_with(10, 4, 10, "abcdefghijklmnop\r\nxyz\r\n");
        let m = found(&t, "hijkl", opts(false, false));
        assert_eq!(m.len(), 1, "found across the wrap");
        let s = m[0];
        assert_eq!(s.end.row, s.start.row + 1, "it spans two rows");
        assert_eq!((s.start.col, s.end.col), (7, 1));
        // The columns it covers on each row.
        assert_eq!(s.cols_on(s.start.row, 10), Some(7..=9));
        assert_eq!(s.cols_on(s.end.row, 10), Some(0..=1));
        assert_eq!(s.cols_on(s.end.row + 1, 10), None);
        // A match does not run over a real line break.
        assert!(found(&t, "pxyz", opts(false, false)).is_empty());
    }

    #[test]
    fn next_and_previous_go_round() {
        let t = term_with(30, 4, 10, "a a a\r\n");
        let mut f = Finder::new();
        f.set_query("a");
        f.search(&t, Pos { row: -1, col: 0 });
        assert_eq!(f.len(), 3);
        // Nothing is before the anchor: the first match is the current one.
        assert_eq!(f.current_index(), Some(0));
        assert_eq!(f.label(), "1 of 3");
        assert_eq!(f.next(), Step::Moved);
        assert_eq!(f.next(), Step::Moved);
        assert_eq!(f.label(), "3 of 3");
        assert_eq!(f.next(), Step::Wrapped);
        assert_eq!(f.label(), "1 of 3");
        assert_eq!(f.previous(), Step::Wrapped);
        assert_eq!(f.label(), "3 of 3");
        assert_eq!(f.previous(), Step::Moved);
        assert_eq!(f.label(), "2 of 3");
    }

    #[test]
    fn stepping_with_no_matches_does_nothing() {
        let t = term_with(30, 4, 10, "abc\r\n");
        let mut f = Finder::new();
        assert_eq!(f.label(), "");
        f.set_query("zzz");
        f.search(&t, viewport_anchor(&t));
        assert_eq!(f.label(), "No matches");
        assert_eq!(f.next(), Step::None);
        assert_eq!(f.previous(), Step::None);
        assert_eq!(f.current(), None);
    }

    #[test]
    fn a_new_query_starts_at_the_match_nearest_above_the_bottom_of_the_view() {
        let t = term_with(30, 4, 100, &lines(20, |i| format!("hit {i}")));
        let mut f = Finder::new();
        f.set_query("hit");
        f.search(&t, viewport_anchor(&t));
        assert_eq!(f.len(), 20);
        // The newest line of the screen is the cursor's (empty) row; the match above it is last.
        assert_eq!(f.current_index(), Some(19));
        // Scrolled back by ten lines, the search starts ten rows earlier.
        let mut t = t;
        t.scroll_display(alacritty_terminal::grid::Scroll::Delta(10));
        let mut g = Finder::new();
        g.set_query("hit");
        g.search(&t, viewport_anchor(&t));
        assert_eq!(g.current_index(), Some(10));
    }

    #[test]
    fn a_search_of_the_same_query_keeps_the_current_match_while_output_scrolls() {
        let mut t = term_with(30, 4, 100, &lines(10, |i| format!("hit {i}")));
        let mut f = Finder::new();
        f.set_query("hit");
        f.search(&t, viewport_anchor(&t));
        f.previous();
        f.previous();
        let before = f.current().expect("current");
        let label = f.label();
        // More output pushes every line up; the stable rows do not change.
        Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new()
            .advance(&mut t, lines(5, |i| format!("hit more {i}")).as_bytes());
        f.search(&t, viewport_anchor(&t));
        assert_eq!(f.current(), Some(before), "the same match is current");
        assert_eq!(f.len(), 15);
        assert_ne!(f.label(), label, "the count moved on");
        assert_eq!(f.current_index(), Some(7));
    }

    #[test]
    fn a_current_match_that_scrolled_out_of_the_history_moves_to_the_next_one() {
        let mut t = term_with(20, 3, 4, &lines(5, |i| format!("hit {i}")));
        let mut f = Finder::new();
        f.set_query("hit");
        f.search(&t, viewport_anchor(&t));
        while f.current_index() != Some(0) {
            f.previous();
        }
        Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new()
            .advance(&mut t, lines(6, |i| format!("hit n{i}")).as_bytes());
        f.search(&t, viewport_anchor(&t));
        assert!(f.current().is_some());
        assert_eq!(f.current_index(), Some(0), "the oldest one still kept");
    }

    #[test]
    fn changing_an_option_searches_afresh() {
        let t = term_with(30, 4, 10, "Aa Aa\r\n");
        let mut f = Finder::new();
        f.set_query("a");
        f.search(&t, viewport_anchor(&t));
        assert_eq!(f.len(), 4);
        assert!(f.set_options(opts(true, false)));
        assert!(
            !f.set_options(opts(true, false)),
            "no change, no new search"
        );
        f.search(&t, viewport_anchor(&t));
        assert_eq!(f.len(), 2);
    }

    #[test]
    fn more_matches_than_the_cap_are_cut_and_the_label_says_so() {
        let t = term_with(200, 50, 5000, &lines(100, |_| "a".repeat(120)));
        let mut f = Finder::new();
        f.set_options(opts(false, true));
        f.set_query("a");
        f.search(&t, viewport_anchor(&t));
        assert_eq!(f.len(), MAX_MATCHES);
        assert!(f.label().contains("of 10000+"), "{}", f.label());
    }

    #[test]
    fn wide_characters_and_text_after_them_are_found_at_their_cells() {
        let t = term_with(20, 3, 10, "日本語 日本\r\n");
        let m = found(&t, "日本", opts(false, false));
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].start.col, 0);
    }

    /// A big terminal: `lines` lines of 150 characters in a history of that size.
    fn big(lines: usize) -> Term<VoidListener> {
        let text = "the quick brown fox jumps over the lazy dog ".repeat(4);
        term_with(150, 50, lines, &lines_of(lines, &text))
    }

    fn lines_of(n: usize, text: &str) -> String {
        let mut s = String::with_capacity(n * (text.len() + 2));
        for _ in 0..n {
            s.push_str(text);
            s.push_str("\r\n");
        }
        s
    }

    #[test]
    fn patterns_that_match_nothing_cannot_freeze_a_big_search() {
        let t = big(30_000);
        for q in ["^", "$", "x*", r"\b", "(?:)", "a?", ".*"] {
            let started = std::time::Instant::now();
            let r = find_all(&t, q, opts(false, true));
            let took = started.elapsed();
            assert!(
                took < std::time::Duration::from_secs(3),
                "{q:?} took {took:?}"
            );
            // Either refused as a pattern or cut short: never a million matches.
            match r {
                Err(_) => {}
                Ok((m, _)) => assert!(m.len() <= MAX_MATCHES, "{q:?}"),
            }
        }
    }

    #[test]
    fn a_query_is_cut_to_a_thousand_characters() {
        let mut f = Finder::new();
        f.set_query(&"a".repeat(5000));
        assert_eq!(f.query().chars().count(), MAX_QUERY_CHARS);
    }
    #[test]
    fn escaping_covers_every_regex_metacharacter() {
        assert_eq!(
            escape_literal(r"a.b*c?(d)[e]{f}|g^h$i+\j"),
            r"a\.b\*c\?\(d\)\[e\]\{f\}\|g\^h\$i\+\\j"
        );
        assert_eq!(escape_literal("plain text"), "plain text");
    }

    #[test]
    fn the_view_scrolls_only_when_the_match_is_out_of_sight() {
        // Screen of 10 rows, 100 lines of history, at the bottom (offset 0).
        assert_eq!(offset_to_show(3, 0, 10, 100, 0), None);
        assert_eq!(offset_to_show(0, 0, 10, 100, 0), None);
        assert_eq!(offset_to_show(9, 0, 10, 100, 0), None);
        // A line 40 up is brought to the middle of the screen.
        assert_eq!(offset_to_show(-40, 0, 10, 100, 0), Some(45));
        // Scrolled back by 50: line -40 is at row 10, off the screen.
        assert_eq!(offset_to_show(-40, 50, 10, 100, 0), Some(45));
        assert_eq!(offset_to_show(-45, 50, 10, 100, 0), None);
        // The oldest line cannot be centred: the offset stops at the history size.
        assert_eq!(offset_to_show(-100, 0, 10, 100, 0), Some(100));
        // A line at the bottom while scrolled up comes back down.
        assert_eq!(offset_to_show(2, 30, 10, 100, 0), Some(3));
    }

    #[test]
    fn a_match_under_the_find_bar_is_scrolled_into_sight() {
        // rc.4 on-screen follow-up: the current match sat on the top row, under the bar.
        // Two rows are covered: a match on row 0 or 1 is not shown; row 2 is.
        assert_eq!(offset_to_show(-50, 50, 10, 100, 2), Some(55));
        assert_eq!(offset_to_show(-49, 50, 10, 100, 2), Some(54));
        assert_eq!(offset_to_show(-48, 50, 10, 100, 2), None);
        // With no history to scroll there is nothing to do.
        assert_eq!(offset_to_show(0, 0, 10, 0, 2), None);
    }

    #[test]
    fn incremental_tail_scan_matches_full_scan_and_reuses_compiled_regex() {
        let mut t = term_with(12, 4, 20, &lines(10, |i| format!("hit {i} tail")));
        let mut f = Finder::new();
        f.set_query("hit");
        f.prepare();
        assert!(f.compiled.is_some());
        f.search(&t, viewport_anchor(&t));
        assert!(f.compiled.is_some(), "compiled regex returned to cache");
        assert_eq!(f.len(), 10);

        // Appending wrapped lines and scrolling history incrementally matches a fresh full scan.
        let mut proc = Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new();
        proc.advance(
            &mut t,
            b"0123456789abcdefghijhit wrapped\r\nhit 10\r\nhit 11\r\n",
        );
        f.search(&t, viewport_anchor(&t));
        assert!(f.compiled.is_some());

        let (full, trunc) = find_all(&t, "hit", opts(false, false)).expect("full");
        assert!(!trunc);
        assert_eq!(f.matches, full);

        // Editing the live screen in place (CR overwrite) also updates matches accurately.
        proc.advance(&mut t, b"\rhit live");
        f.search(&t, viewport_anchor(&t));
        let (full2, _) = find_all(&t, "hit", opts(false, false)).expect("full2");
        assert_eq!(f.matches, full2);

        // Pushing past history_size prunes scrolled-off matches cleanly.
        proc.advance(&mut t, lines(30, |i| format!("hit trim {i}")).as_bytes());
        f.search(&t, viewport_anchor(&t));
        let (full3, _) = find_all(&t, "hit", opts(false, false)).expect("full3");
        assert_eq!(f.matches, full3);

        // Full reset (RIS) changes grid epoch and falls back to a clean full scan.
        proc.advance(&mut t, b"\x1bchit reset\r\n");
        f.search(&t, viewport_anchor(&t));
        let (full4, _) = find_all(&t, "hit", opts(false, false)).expect("full4");
        assert_eq!(f.matches, full4);
    }

    #[test]
    fn advance_partition_point_keeps_and_recovers_current_match() {
        let mut t = term_with(30, 4, 4, &lines(5, |i| format!("m {i}")));
        let mut f = Finder::new();
        f.set_query("m ");
        f.search(&t, viewport_anchor(&t));
        // Pick match at index 2 (not first, not last).
        f.current = Some(2);
        let kept = f.current().expect("kept");
        let mut proc = Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new();
        proc.advance(&mut t, b"m 5\r\n");
        f.search(&t, viewport_anchor(&t));
        assert_eq!(f.current(), Some(kept));

        // When all matches before the current match are gone and current scrolled off, pick 0.
        proc.advance(&mut t, lines(8, |i| format!("m new {i}")).as_bytes());
        f.search(&t, viewport_anchor(&t));
        assert!(f.current().is_some());
    }

    #[test]
    fn stopped_search_does_not_reuse_incremental_tail() {
        let mut t = term_with(30, 4, 20, &lines(8, |i| format!("hit {i}")));
        let mut f = Finder::new();
        f.set_query("hit");
        f.search(&t, viewport_anchor(&t));
        assert_eq!(f.len(), 8);

        // Simulate a prior search that stopped early (e.g. MAX_STEPS or MAX_MATCHES):
        // the next begin() must not schedule an incremental tail scan.
        f.stopped_at = Some(MAX_STEPS);
        f.matches.truncate(2);
        let mut proc = Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new();
        proc.advance(&mut t, b"hit 8\r\n");
        f.begin(viewport_anchor(&t));
        assert!(
            f.scan.as_ref().unwrap().incremental.is_none(),
            "stopped_at must disable incremental reuse"
        );
        while !f.advance(&t, std::time::Duration::MAX) {}
        assert_eq!(f.len(), 9, "full rescan recovered all matches");
    }

    #[test]
    fn alt_screen_and_height_resize_invalidate_incremental_reuse() {
        let mut t = term_with(20, 4, 50, &lines(10, |i| format!("hit {i}")));
        let mut f = Finder::new();
        f.set_query("hit");
        f.search(&t, viewport_anchor(&t));
        assert_eq!(f.len(), 10);

        // Entering the alternate screen changes alt_screen (even with same epoch/cols/rows):
        // matches must reflect ONLY the alternate screen, never stale primary scrollback.
        let mut proc = Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new();
        proc.advance(&mut t, b"\x1b[?1049hhit alt\r\n");
        f.search(&t, viewport_anchor(&t));
        let (full_alt, _) = find_all(&t, "hit", opts(false, false)).expect("alt");
        assert_eq!(f.matches, full_alt);
        assert_eq!(f.len(), 1);

        // Leaving the alternate screen returns to primary: must also rescan cleanly.
        proc.advance(&mut t, b"\x1b[?1049l");
        f.search(&t, viewport_anchor(&t));
        let (full_pri, _) = find_all(&t, "hit", opts(false, false)).expect("pri");
        assert_eq!(f.matches, full_pri);
        assert_eq!(f.len(), 10);

        // Height-only resize (same cols=20, rows 4 -> 6) changes screen_lines and moves lines
        // between scrollback and live screen: must rescan rather than keeping stale prefix.
        t.resize(Dims(20, 6));
        f.search(&t, viewport_anchor(&t));
        let (full_resized, _) = find_all(&t, "hit", opts(false, false)).expect("resized");
        assert_eq!(f.matches, full_resized);

        // Explicit invalidate_incremental() also forces a full rescan.
        f.invalidate_incremental();
        f.begin(viewport_anchor(&t));
        assert!(f.scan.as_ref().unwrap().incremental.is_none());
        while !f.advance(&t, std::time::Duration::MAX) {}
        assert_eq!(f.matches, full_resized);
    }

    #[test]
    fn finder_matches_identical_after_scrollback_compaction() {
        let mut t = term_with(
            80,
            4,
            100,
            &lines(40, |i| {
                if i % 4 == 0 {
                    String::new()
                } else {
                    format!("needle row {i}")
                }
            }),
        );
        let mut before = Finder::new();
        before.set_query("needle");
        before.search(&t, viewport_anchor(&t));
        assert!(!before.matches.is_empty());

        assert!(t.grid_mut().compact_scrollback() > 0);

        let mut after = Finder::new();
        after.set_query("needle");
        after.search(&t, viewport_anchor(&t));
        assert_eq!(after.matches, before.matches);
    }

    #[test]
    fn full_multislice_scan_restarts_cleanly_on_midscan_resize_and_reset() {
        // 500 lines (> CHUNK_LINES=200) so `advance(Duration::ZERO)` stops after 1 chunk.
        let mut t = term_with(
            40,
            6,
            1000,
            &lines(500, |i| format!("hit row {i:03} extra text")),
        );
        let mut f = Finder::new();
        f.set_query("hit");
        f.begin(viewport_anchor(&t));
        assert!(
            !f.advance(&t, std::time::Duration::ZERO),
            "first chunk of full scan must yield"
        );
        assert!(f.scan.as_ref().unwrap().prefix_keep.is_none());

        // Resize mid-scan (reflows width 40 -> 20, changing cols and line numbering).
        t.resize(Dims(20, 6));
        while !f.advance(&t, std::time::Duration::ZERO) {}
        let (expected_after_resize, _) =
            find_all(&t, "hit", opts(false, false)).expect("after resize");
        assert_eq!(f.matches, expected_after_resize);
        assert_eq!(f.len(), 500);

        // Now start another full scan and issue RIS (\x1bc) mid-scan.
        f.set_query("fresh");
        f.begin(viewport_anchor(&t));
        // Ensure `fresh` is on the grid before reset, then reset and write only 2 matches.
        let mut proc = Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new();
        assert!(!f.advance(&t, std::time::Duration::ZERO) || !f.is_scanning());
        // Force a 2-chunk scan with 300 lines matching `fresh`, yield after chunk 1, then RIS.
        let mut t2 = term_with(40, 6, 1000, &lines(300, |i| format!("fresh {i:03}")));
        let mut f2 = Finder::new();
        f2.set_query("fresh");
        f2.begin(viewport_anchor(&t2));
        assert!(!f2.advance(&t2, std::time::Duration::ZERO));
        assert!(!f2.scan.as_ref().unwrap().spans.is_empty());

        proc.advance(&mut t2, b"\x1bc");
        proc.advance(&mut t2, b"fresh only_one\r\n");
        while !f2.advance(&t2, std::time::Duration::MAX) {}
        assert_eq!(
            f2.len(),
            1,
            "pre-RIS spans from chunk 1 must be discarded on full-scan restart"
        );

        // `abort_scan` preserves compiled regex and drops in-flight scan; `clear_matches` clears results.
        f2.begin(viewport_anchor(&t2));
        f2.abort_scan();
        assert!(!f2.is_scanning());
        assert_eq!(f2.len(), 1);
        f2.clear_matches();
        assert_eq!(f2.len(), 0);
        assert!(f2.is_stale());
    }

    #[test]
    fn matches_in_cleared_scrollback_are_not_found_again() {
        use crate::output::clear_scrollback;
        let mut t = term_with(10, 3, 100, "hit\r\nx\r\nhit\r\ny\r\nhit\r\nz\r\nhit");
        let mut f = Finder::new();
        f.set_query("hit");
        f.search(&t, viewport_anchor(&t));
        assert_eq!(f.len(), 4);
        clear_scrollback(&mut t);
        f.clear_matches();
        assert_eq!(f.len(), 0, "the old list is gone with the history");
        f.search(&t, viewport_anchor(&t));
        assert_eq!(f.len(), 2, "only the matches still on the screen");
        let m = f.current().expect("current");
        assert!(line_of_row(&t, m.start.row) >= 0);
        assert_eq!(f.matches().len(), 2);
        assert!(f.matches().contains(&m));
    }

    #[test]
    fn whole_word_filters_substrings_and_handles_wraps_and_wide_chars() {
        let t = term_with(40, 6, 20, "foo foobar barfoo _foo foo_ (foo) foo1\r\n");
        // Without whole_word: 7 occurrences of "foo".
        assert_eq!(found(&t, "foo", opts_word(false, false, false)).len(), 7);
        // With whole_word: only standalone "foo" at col 0 and "(foo)".
        let hits = found(&t, "foo", opts_word(false, true, false));
        assert_eq!(hits.len(), 2, "hits={hits:?}");
        assert_eq!(hits[0].start.col, 0);
        assert_eq!(hits[1].start.col, 29);

        // Wrapped across lines: "0123456789foo" where '9' is at col 9 (WRAPLINE) and "foo" starts col 0 next line.
        let t_wrap_joined = term_with(10, 4, 10, "0123456789foo bar\r\n");
        assert_eq!(
            found(&t_wrap_joined, "foo", opts_word(false, true, false)).len(),
            0,
            "preceding word char across WRAPLINE must reject whole-word match"
        );
        let t_wrap_boundary = term_with(10, 4, 10, "012345678 foo bar\r\n");
        assert_eq!(
            found(&t_wrap_boundary, "foo", opts_word(false, true, false)).len(),
            1,
            "space at col 9 across WRAPLINE allows whole-word match"
        );
        let t_wrap_end_joined = term_with(10, 4, 10, "xxxxxxxfoobaz\r\n");
        assert_eq!(
            found(&t_wrap_end_joined, "foo", opts_word(false, true, false)).len(),
            0
        );
        let t_wrap_end_ok = term_with(10, 4, 10, "xxxxxx foo baz\r\n");
        assert_eq!(
            found(&t_wrap_end_ok, "foo", opts_word(false, true, false)).len(),
            1
        );

        // Wide characters adjacent to ASCII word.
        let t_wide = term_with(20, 4, 10, "日本 foo 日本\r\n日本foo\r\n");
        assert_eq!(
            found(&t_wide, "foo", opts_word(false, true, false)).len(),
            1,
            "CJK alphanumeric adjacent without space is a word char; space separates"
        );

        // Regex + whole_word works without using DFA-rejected \b.
        let t_re = term_with(40, 4, 10, "err100 myerr100 err200x err300\r\n");
        let hits_re = found(&t_re, r"err\d+", opts_word(false, true, true));
        assert_eq!(hits_re.len(), 2, "hits_re={hits_re:?}");

        // Direct boundary check when `start` sits on a WIDE_CHAR_SPACER or LEADING_WIDE_CHAR_SPACER:
        // " 日 " places '日' at col 1 and its WIDE_CHAR_SPACER at col 2, bounded by spaces at cols 0 & 3.
        let t_spacer = term_with(10, 4, 10, " 日 \r\n");
        assert!(
            span_has_word_boundaries(
                &t_spacer,
                Point::new(Line(0), Column(2)),
                Point::new(Line(0), Column(2))
            ),
            "start on WIDE_CHAR_SPACER must resolve to its base cell before stepping backward"
        );
        // "a日 " places 'a' at col 0, '日' at col 1, spacer at col 2 -> preceded by word char 'a' -> false.
        let t_spacer_adj = term_with(10, 4, 10, "a日 \r\n");
        assert!(!span_has_word_boundaries(
            &t_spacer_adj,
            Point::new(Line(0), Column(2)),
            Point::new(Line(0), Column(2))
        ));
        // Wrap a wide char onto line 1 so line 0 last col (col 4) gets LEADING_WIDE_CHAR_SPACER:
        // "    日 " in a 5-col terminal puts spaces at 0..4, LEADING_WIDE_CHAR_SPACER at col 4, '日' at (1,0).
        let t_lead = term_with(5, 4, 10, "    日 \r\n");
        assert!(
            span_has_word_boundaries(
                &t_lead,
                Point::new(Line(0), Column(4)),
                Point::new(Line(1), Column(1))
            ),
            "start on LEADING_WIDE_CHAR_SPACER must resolve forward to base cell on wrapped line"
        );
    }

    #[test]
    fn extract_matching_lines_deduplicates_joins_wraps_and_caps() {
        // 10 cols: line 0 wraps over 2 rows with two matches ("hit"); line 1 has no match;
        // line 2 has one match.
        let t = term_with(10, 6, 20, "hit 123456hit end\r\nno match\r\nsecond hit\r\n");
        let spans = found(&t, "hit", opts(false, false));
        assert_eq!(spans.len(), 3);
        let (extracted, trunc) = extract_matching_lines(&t, &spans, 10);
        assert!(!trunc);
        assert_eq!(
            extracted.len(),
            2,
            "wrapped line with 2 matches deduplicated to 1"
        );
        assert_eq!(extracted[0].1, "hit 123456hit end");
        assert_eq!(extracted[1].1, "second hit");

        // Cap at 1 line reports truncated=true.
        let (capped, trunc2) = extract_matching_lines(&t, &spans, 1);
        assert!(trunc2);
        assert_eq!(capped.len(), 1);
        assert_eq!(capped[0].1, "hit 123456hit end");

        // set_current_for_row selects the match on the second line.
        let mut f = Finder::new();
        f.set_query("hit");
        f.search(&t, viewport_anchor(&t));
        assert!(f.set_current_for_row(extracted[1].0));
        assert_eq!(f.current().map(|s| s.start.row), Some(extracted[1].0));
    }
}
