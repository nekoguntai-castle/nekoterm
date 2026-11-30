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
use alacritty_terminal::term::Term;
use alacritty_terminal::term::search::{RegexIter, RegexSearch};

/// The most matches kept. A search that finds more says so ("10000+") and still works over the
/// first ones; it never grows without bound on a pattern like `.`.
pub const MAX_MATCHES: usize = 10_000;

/// The longest query kept.
pub const MAX_QUERY_CHARS: usize = 1_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FindOptions {
    /// Letters must match in case. Off: `a` finds `A`.
    pub case_sensitive: bool,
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
    pub fn len(&self) -> usize {
        self.matches.len()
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

    #[cfg(test)]
    /// Search the whole grid again, all at once (what the tests and a caller with nothing else to
    /// do use). The bar uses [`Finder::begin`] and [`Finder::advance`] in time slices instead.
    pub fn search<T>(&mut self, term: &Term<T>, anchor: Pos) {
        self.begin(anchor);
        while !self.advance(term, std::time::Duration::MAX) {}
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
        self.stopped_at = None;
        match Scan::new(&self.query, self.opts) {
            Ok(s) => {
                self.error = None;
                self.scan = Some(s);
            }
            Err(why) => {
                self.scan = None;
                self.matches.clear();
                self.current = None;
                self.truncated = false;
                self.error = Some(why);
            }
        }
    }

    /// Work on the search for at most `budget` (the caller holds the terminal's lock only for the
    /// call). `true` when no search is going any more: it ended, or there was none.
    pub fn advance<T>(&mut self, term: &Term<T>, budget: std::time::Duration) -> bool {
        let Some(scan) = self.scan.as_mut() else {
            return true;
        };
        if !scan.step(term, budget) {
            return false;
        }
        let Some(scan) = self.scan.take() else {
            return true;
        };
        if scan.empty {
            self.matches.clear();
            self.current = None;
            self.truncated = false;
            self.error = Some("The pattern matches empty text".to_string());
            return true;
        }
        self.matches = scan.spans;
        self.truncated = scan.truncated;
        self.stopped_at = scan.stopped_at;
        let (previous, fresh) = (self.scan_prev.take(), self.scan_fresh);
        let anchor = self.scan_anchor.take().unwrap_or(Pos { row: 0, col: 0 });
        self.current = match previous {
            _ if self.matches.is_empty() => None,
            Some(prev) if !fresh => self
                .matches
                .iter()
                .position(|m| *m == prev)
                .or_else(|| self.matches.iter().position(|m| m.start >= prev.start))
                .or(Some(self.matches.len() - 1)),
            _ => Some(
                self.matches
                    .iter()
                    .rposition(|m| m.start <= anchor)
                    .unwrap_or(0),
            ),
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
pub const SLICE: std::time::Duration = std::time::Duration::from_millis(20);

/// Lines searched between two looks at the clock.
const CHUNK_LINES: i64 = 400;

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
    regex: Option<RegexSearch>,
    next_row: i64,
    spans: Vec<Span>,
    steps: usize,
    truncated: bool,
    stopped_at: Option<usize>,
    /// The pattern matched empty text: it is refused (it marks nothing and costs a step a cell).
    empty: bool,
    done: bool,
}

impl Scan {
    /// An empty query has nothing to find; `Err` is a short reason for a pattern that does not
    /// compile.
    pub fn new(query: &str, opts: FindOptions) -> Result<Scan, String> {
        let regex = if query.is_empty() {
            None
        } else {
            Some(RegexSearch::new(&pattern(query, opts)).map_err(|e| short_reason(&*e))?)
        };
        Ok(Scan {
            done: regex.is_none(),
            regex,
            next_row: i64::MIN,
            spans: Vec::new(),
            steps: 0,
            truncated: false,
            stopped_at: None,
            empty: false,
        })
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
                if self.spans.len() == MAX_MATCHES {
                    self.truncated = true;
                    self.stopped_at = Some(MAX_MATCHES);
                    self.done = true;
                    break;
                }
                if self.steps >= MAX_STEPS {
                    self.stopped_at = Some(self.steps);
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
}
