//! Keyboard Vi / Copy Mode state machine, key decoder, and `alacritty_terminal` execution
//! helpers. Pure terminal logic with zero UI dependencies.

use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Boundary, Column, Direction, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::search::RegexSearch;
use alacritty_terminal::term::{Term, TermMode};
use alacritty_terminal::vi_mode::ViMotion;

/// Maximum length of an inline Copy Mode search query, in characters.
pub const MAX_SEARCH_QUERY_CHARS: usize = 256;

/// Active visual selection kind inside Copy Mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisualKind {
    Char,
    Line,
    Block,
}

impl VisualKind {
    pub fn selection_type(self) -> SelectionType {
        match self {
            VisualKind::Char => SelectionType::Simple,
            VisualKind::Line => SelectionType::Lines,
            VisualKind::Block => SelectionType::Block,
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            VisualKind::Char => "VISUAL",
            VisualKind::Line => "V-LINE",
            VisualKind::Block => "V-BLOCK",
        }
    }
}

/// Direction of an inline Copy Mode search (`/` forward, `?` backward).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchDir {
    Forward,
    Backward,
}

impl SearchDir {
    fn alacritty_dir(self) -> Direction {
        match self {
            SearchDir::Forward => Direction::Right,
            SearchDir::Backward => Direction::Left,
        }
    }

    fn opposite(self) -> Self {
        match self {
            SearchDir::Forward => SearchDir::Backward,
            SearchDir::Backward => SearchDir::Forward,
        }
    }

    pub fn prefix(self) -> &'static str {
        match self {
            SearchDir::Forward => "/",
            SearchDir::Backward => "?",
        }
    }
}

/// Active inline search prompt state (`/` or `?`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchPrompt {
    pub dir: SearchDir,
    pub query: String,
    pub saved_cursor: Point,
    pub saved_display_offset: usize,
}

/// Most recently committed Copy Mode search for `n` / `N` navigation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LastSearch {
    pub dir: SearchDir,
    pub query: String,
}

/// Active Copy Mode state stored by a terminal view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyModeState {
    pub visual: Option<VisualKind>,
    pub saved_display_offset: usize,
    pub pending_g: bool,
    pub search_prompt: Option<SearchPrompt>,
    pub last_search: Option<LastSearch>,
}

impl CopyModeState {
    /// Enter Copy Mode on `term`: records current `display_offset`, clears any prior mouse
    /// selection, and enables `TermMode::VI`.
    pub fn enter<T: EventListener>(term: &mut Term<T>) -> Self {
        let saved_display_offset = term.grid().display_offset();
        term.selection = None;
        if !term.mode().contains(TermMode::VI) {
            term.toggle_vi_mode();
        }
        Self {
            visual: None,
            saved_display_offset,
            pending_g: false,
            search_prompt: None,
            last_search: None,
        }
    }

    /// Exit Copy Mode on `term`: clears selection, disables `TermMode::VI`, and optionally
    /// restores `saved_display_offset`.
    pub fn exit<T: EventListener>(&self, term: &mut Term<T>, restore_scroll: bool) {
        term.selection = None;
        if term.mode().contains(TermMode::VI) {
            term.toggle_vi_mode();
        }
        if restore_scroll {
            restore_display_offset(term, self.saved_display_offset);
        }
    }

    /// Short uppercase badge for the status bar and floating pill.
    pub fn badge(&self) -> &'static str {
        match self.visual {
            Some(v) => v.badge(),
            None => "COPY",
        }
    }
}

/// Decoded Copy Mode command from a single key press.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CopyModeCmd {
    Motion(ViMotion),
    GotoTop,
    GotoBottom,
    Page { half: bool, up: bool },
    ToggleVisual(VisualKind),
    Yank,
    Escape,
    Exit,
    StartSearch(SearchDir),
    SearchChar(String),
    SearchBackspace,
    SearchCommit,
    SearchCancel,
    SearchRepeat { reverse: bool },
    PendingG,
    Noop,
}

/// Result of applying a [`CopyModeCmd`] to `CopyModeState` + `Term`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CopyModeOutcome {
    /// Stay in Copy Mode (possibly with updated cursor, scroll, selection, or prompt).
    Continue,
    /// Copy Mode exited without yanking (`Esc`, `q`, `Ctrl+c`).
    Exit,
    /// Visual selection was yanked and Copy Mode exited.
    Yanked(String),
}

/// Decode a keyboard event into a [`CopyModeCmd`]. Pure function of key + modifiers + state.
pub fn decode_key(
    key: &str,
    key_char: Option<&str>,
    ctrl: bool,
    alt: bool,
    shift: bool,
    state: &CopyModeState,
) -> CopyModeCmd {
    let key_lower = key.to_ascii_lowercase();

    // 1. Inline search prompt consumes typing until Enter / Escape / Ctrl+c.
    if state.search_prompt.is_some() {
        if key_lower == "escape" || (ctrl && !alt && !shift && key_lower == "c") {
            return CopyModeCmd::SearchCancel;
        }
        if key_lower == "enter" && !ctrl && !alt {
            return CopyModeCmd::SearchCommit;
        }
        if key_lower == "backspace" && !ctrl && !alt {
            return CopyModeCmd::SearchBackspace;
        }
        if !ctrl && !alt {
            if let Some(ch) = key_char.filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
            {
                return CopyModeCmd::SearchChar(ch.to_string());
            }
            if key.chars().count() == 1 && !key.chars().any(char::is_control) {
                let s = if shift {
                    key.to_uppercase()
                } else {
                    key.to_string()
                };
                return CopyModeCmd::SearchChar(s);
            }
        }
        return CopyModeCmd::Noop;
    }

    // Effective printable text (preferring shifted `key_char` when available without Ctrl/Alt).
    let ch = if !ctrl && !alt {
        key_char
            .filter(|s| s.chars().count() == 1)
            .and_then(|s| s.chars().next())
            .or_else(|| {
                if key.chars().count() == 1 {
                    let c = key.chars().next()?;
                    Some(if shift { shift_ascii_fallback(c) } else { c })
                } else {
                    None
                }
            })
    } else {
        None
    };

    // 2. Pending `g` chord (`gg`, `ge`, `gE`).
    if state.pending_g {
        if key_lower == "escape" {
            return CopyModeCmd::Noop;
        }
        if ctrl && !alt && !shift && key_lower == "c" {
            return CopyModeCmd::Exit;
        }
        return match ch {
            Some('g') => CopyModeCmd::GotoTop,
            Some('e') => CopyModeCmd::Motion(ViMotion::SemanticLeftEnd),
            Some('E') => CopyModeCmd::Motion(ViMotion::WordLeftEnd),
            _ => CopyModeCmd::Noop,
        };
    }

    // 3. Ctrl chords (without Alt).
    if ctrl && !alt {
        return match key_lower.as_str() {
            "c" if !shift => CopyModeCmd::Exit,
            "v" if !shift => CopyModeCmd::ToggleVisual(VisualKind::Block),
            "u" if !shift => CopyModeCmd::Page {
                half: true,
                up: true,
            },
            "d" if !shift => CopyModeCmd::Page {
                half: true,
                up: false,
            },
            "b" if !shift => CopyModeCmd::Page {
                half: false,
                up: true,
            },
            "f" if !shift => CopyModeCmd::Page {
                half: false,
                up: false,
            },
            _ => CopyModeCmd::Noop,
        };
    }

    if alt {
        return CopyModeCmd::Noop;
    }

    // 4. Named navigation / action keys.
    match key_lower.as_str() {
        "escape" => return CopyModeCmd::Escape,
        "enter" => return CopyModeCmd::Yank,
        "left" => return CopyModeCmd::Motion(ViMotion::Left),
        "down" => return CopyModeCmd::Motion(ViMotion::Down),
        "up" => return CopyModeCmd::Motion(ViMotion::Up),
        "right" => return CopyModeCmd::Motion(ViMotion::Right),
        "home" => return CopyModeCmd::Motion(ViMotion::First),
        "end" => return CopyModeCmd::Motion(ViMotion::Last),
        "pageup" => {
            return CopyModeCmd::Page {
                half: false,
                up: true,
            };
        }
        "pagedown" => {
            return CopyModeCmd::Page {
                half: false,
                up: false,
            };
        }
        _ => {}
    }

    // 5. Single-character Vi commands.
    match ch {
        Some('h') => CopyModeCmd::Motion(ViMotion::Left),
        Some('j') => CopyModeCmd::Motion(ViMotion::Down),
        Some('k') => CopyModeCmd::Motion(ViMotion::Up),
        Some('l') => CopyModeCmd::Motion(ViMotion::Right),
        Some('0') => CopyModeCmd::Motion(ViMotion::First),
        Some('^') => CopyModeCmd::Motion(ViMotion::FirstOccupied),
        Some('$') => CopyModeCmd::Motion(ViMotion::Last),
        Some('w') => CopyModeCmd::Motion(ViMotion::SemanticRight),
        Some('b') => CopyModeCmd::Motion(ViMotion::SemanticLeft),
        Some('e') => CopyModeCmd::Motion(ViMotion::SemanticRightEnd),
        Some('W') => CopyModeCmd::Motion(ViMotion::WordRight),
        Some('B') => CopyModeCmd::Motion(ViMotion::WordLeft),
        Some('E') => CopyModeCmd::Motion(ViMotion::WordRightEnd),
        Some('H') => CopyModeCmd::Motion(ViMotion::High),
        Some('M') => CopyModeCmd::Motion(ViMotion::Middle),
        Some('L') => CopyModeCmd::Motion(ViMotion::Low),
        Some('%') => CopyModeCmd::Motion(ViMotion::Bracket),
        Some('{') => CopyModeCmd::Motion(ViMotion::ParagraphUp),
        Some('}') => CopyModeCmd::Motion(ViMotion::ParagraphDown),
        Some('g') => CopyModeCmd::PendingG,
        Some('G') => CopyModeCmd::GotoBottom,
        Some('v') => CopyModeCmd::ToggleVisual(VisualKind::Char),
        Some('V') => CopyModeCmd::ToggleVisual(VisualKind::Line),
        Some('y') => CopyModeCmd::Yank,
        Some('/') => CopyModeCmd::StartSearch(SearchDir::Forward),
        Some('?') => CopyModeCmd::StartSearch(SearchDir::Backward),
        Some('n') => CopyModeCmd::SearchRepeat { reverse: false },
        Some('N') => CopyModeCmd::SearchRepeat { reverse: true },
        Some('q') => CopyModeCmd::Exit,
        _ => CopyModeCmd::Noop,
    }
}

fn shift_ascii_fallback(c: char) -> char {
    match c {
        'a'..='z' => c.to_ascii_uppercase(),
        '4' => '$',
        '5' => '%',
        '6' => '^',
        '/' => '?',
        '[' => '{',
        ']' => '}',
        _ => c,
    }
}

/// Clamp a grid `Point` into the current valid grid bounds (`topmost_line..=bottommost_line`,
/// `0..=last_column`), preventing out-of-bounds panics after scrollback clears, history shrinks,
/// resizes, or alt-screen swaps.
pub fn clamp_point<T>(term: &Term<T>, point: Point) -> Point {
    Point::new(
        point.line.grid_clamp(term, Boundary::Grid),
        Column(point.column.0.min(term.last_column().0)),
    )
}

/// Apply a decoded [`CopyModeCmd`] to `state` and `term`.
pub fn apply_command<T: EventListener>(
    state: &mut CopyModeState,
    term: &mut Term<T>,
    cmd: CopyModeCmd,
) -> CopyModeOutcome {
    // Ensure Vi mode flag is active on the terminal and cursor/visual state are valid.
    if !term.mode().contains(TermMode::VI) {
        term.toggle_vi_mode();
    }
    term.vi_mode_cursor.point = clamp_point(term, term.vi_mode_cursor.point);
    if state.visual.is_some() && term.selection.is_none() {
        state.visual = None;
    }

    // Any command other than `PendingG` clears `pending_g`.
    if !matches!(cmd, CopyModeCmd::PendingG) {
        state.pending_g = false;
    }

    match cmd {
        CopyModeCmd::PendingG => {
            state.pending_g = true;
            CopyModeOutcome::Continue
        }
        CopyModeCmd::Noop => CopyModeOutcome::Continue,
        CopyModeCmd::Motion(motion) => {
            term.vi_motion(motion);
            CopyModeOutcome::Continue
        }
        CopyModeCmd::GotoTop => {
            let top = term.topmost_line();
            term.vi_goto_point(Point::new(top, Column(0)));
            CopyModeOutcome::Continue
        }
        CopyModeCmd::GotoBottom => {
            let bottom = term.bottommost_line();
            term.vi_goto_point(Point::new(bottom, Column(0)));
            CopyModeOutcome::Continue
        }
        CopyModeCmd::Page { half, up } => {
            let screen = term.screen_lines() as i32;
            let step = if half {
                (screen / 2).max(1)
            } else {
                screen.max(1)
            };
            let delta = if up { step } else { -step };
            let next_cursor = term.vi_mode_cursor.scroll(&*term, delta);
            term.scroll_display(Scroll::Delta(delta));
            term.vi_goto_point(next_cursor.point);
            CopyModeOutcome::Continue
        }
        CopyModeCmd::ToggleVisual(kind) => {
            if state.visual == Some(kind) {
                state.visual = None;
                term.selection = None;
            } else {
                let ty = kind.selection_type();
                if state.visual.is_some()
                    && let Some(sel) = term.selection.as_mut()
                {
                    sel.ty = ty;
                    sel.update(term.vi_mode_cursor.point, Side::Left);
                    sel.include_all();
                } else {
                    let mut sel = Selection::new(ty, term.vi_mode_cursor.point, Side::Left);
                    sel.include_all();
                    term.selection = Some(sel);
                }
                state.visual = Some(kind);
            }
            CopyModeOutcome::Continue
        }
        CopyModeCmd::Yank => {
            let text = term.selection_to_string().filter(|s| !s.is_empty());
            if let Some(text) = text {
                state.visual = None;
                state.exit(term, true);
                CopyModeOutcome::Yanked(text)
            } else {
                CopyModeOutcome::Continue
            }
        }
        CopyModeCmd::Escape => {
            if state.visual.take().is_some() || term.selection.is_some() {
                term.selection = None;
                CopyModeOutcome::Continue
            } else {
                state.exit(term, true);
                CopyModeOutcome::Exit
            }
        }
        CopyModeCmd::Exit => {
            state.visual = None;
            state.exit(term, true);
            CopyModeOutcome::Exit
        }
        CopyModeCmd::StartSearch(dir) => {
            state.search_prompt = Some(SearchPrompt {
                dir,
                query: String::new(),
                saved_cursor: term.vi_mode_cursor.point,
                saved_display_offset: term.grid().display_offset(),
            });
            CopyModeOutcome::Continue
        }
        CopyModeCmd::SearchChar(chars) => {
            if let Some(prompt) = state.search_prompt.as_mut() {
                let cur_chars = prompt.query.chars().count();
                let room = MAX_SEARCH_QUERY_CHARS.saturating_sub(cur_chars);
                if room > 0 {
                    prompt.query.extend(chars.chars().take(room));
                }
                let q = prompt.query.clone();
                let dir = prompt.dir;
                let saved_cursor = prompt.saved_cursor;
                let saved_offset = prompt.saved_display_offset;
                preview_search(term, &q, dir, saved_cursor, saved_offset);
            }
            CopyModeOutcome::Continue
        }
        CopyModeCmd::SearchBackspace => {
            if let Some(prompt) = state.search_prompt.as_mut() {
                prompt.query.pop();
                let q = prompt.query.clone();
                let dir = prompt.dir;
                let saved_cursor = prompt.saved_cursor;
                let saved_offset = prompt.saved_display_offset;
                preview_search(term, &q, dir, saved_cursor, saved_offset);
            }
            CopyModeOutcome::Continue
        }
        CopyModeCmd::SearchCancel => {
            if let Some(prompt) = state.search_prompt.take() {
                restore_display_offset(term, prompt.saved_display_offset);
                let target = clamp_point(term, prompt.saved_cursor);
                term.vi_goto_point(target);
            }
            CopyModeOutcome::Continue
        }
        CopyModeCmd::SearchCommit => {
            if let Some(prompt) = state.search_prompt.take()
                && !prompt.query.is_empty()
            {
                preview_search(
                    term,
                    &prompt.query,
                    prompt.dir,
                    prompt.saved_cursor,
                    prompt.saved_display_offset,
                );
                state.last_search = Some(LastSearch {
                    dir: prompt.dir,
                    query: prompt.query,
                });
            }
            CopyModeOutcome::Continue
        }
        CopyModeCmd::SearchRepeat { reverse } => {
            if let Some(last) = &state.last_search {
                let dir = if reverse {
                    last.dir.opposite()
                } else {
                    last.dir
                };
                if let Some(pt) = search_step(term, &last.query, dir, term.vi_mode_cursor.point) {
                    term.vi_goto_point(pt);
                }
            }
            CopyModeOutcome::Continue
        }
    }
}

fn compile_literal_search(query: &str) -> Option<RegexSearch> {
    if query.is_empty() {
        return None;
    }
    let pattern = format!("(?i){}", crate::find::escape_literal(query));
    RegexSearch::new(&pattern).ok()
}

/// Live incremental preview during `/` or `?`: searches from `saved_cursor` (inclusive) and moves
/// the Vi cursor to the first match, or restores `saved_cursor`/`saved_offset` if none.
fn preview_search<T: EventListener>(
    term: &mut Term<T>,
    query: &str,
    dir: SearchDir,
    saved_cursor: Point,
    saved_offset: usize,
) {
    let clamped = clamp_point(term, saved_cursor);
    if let Some(mut regex) = compile_literal_search(query)
        && let Some(m) =
            term.search_next(&mut regex, clamped, dir.alacritty_dir(), Side::Left, None)
    {
        term.vi_goto_point(*m.start());
        return;
    }
    restore_display_offset(term, saved_offset);
    term.vi_goto_point(clamped);
}

/// Step one match in `dir` starting strictly past `cursor` (with grid wrap-around).
fn search_step<T: EventListener>(
    term: &Term<T>,
    query: &str,
    dir: SearchDir,
    cursor: Point,
) -> Option<Point> {
    let mut regex = compile_literal_search(query)?;
    let alacritty_dir = dir.alacritty_dir();
    let origin = match alacritty_dir {
        Direction::Right => term
            .expand_wide(cursor, Direction::Right)
            .add(term, Boundary::None, 1),
        Direction::Left => term
            .expand_wide(cursor, Direction::Left)
            .sub(term, Boundary::None, 1),
    };
    let m = term.search_next(&mut regex, origin, alacritty_dir, Side::Left, None)?;
    Some(*m.start())
}

/// Restore `term`'s viewport `display_offset` to `target` (clamped to `0..=history_size`).
pub fn restore_display_offset<T: EventListener>(term: &mut Term<T>, target: usize) {
    let history = term.grid().history_size();
    let clamped = target.min(history);
    let cur = term.grid().display_offset();
    if clamped == cur {
        return;
    }
    if clamped == 0 {
        term.scroll_display(Scroll::Bottom);
    } else if clamped == history {
        term.scroll_display(Scroll::Top);
    } else {
        let delta =
            (clamped as isize - cur as isize).clamp(i32::MIN as isize, i32::MAX as isize) as i32;
        term.scroll_display(Scroll::Delta(delta));
    }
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

    fn run_key(
        state: &mut CopyModeState,
        term: &mut Term<VoidListener>,
        key: &str,
        key_char: Option<&str>,
        ctrl: bool,
        shift: bool,
    ) -> CopyModeOutcome {
        let cmd = decode_key(key, key_char, ctrl, false, shift, state);
        apply_command(state, term, cmd)
    }

    #[test]
    fn enter_and_basic_hjkl_and_line_motions() {
        let mut term = term_with(40, 6, 50, "  hello world\r\nsecond line\r\nthird");
        let mut st = CopyModeState::enter(&mut term);
        assert!(term.mode().contains(TermMode::VI));
        assert_eq!(st.badge(), "COPY");
        assert_eq!(term.vi_mode_cursor.point, Point::new(Line(2), Column(5)));

        // Move up twice to line 0 ("  hello world").
        run_key(&mut st, &mut term, "k", Some("k"), false, false);
        run_key(&mut st, &mut term, "k", Some("k"), false, false);
        assert_eq!(term.vi_mode_cursor.point.line, Line(0));

        // 0 -> col 0, ^ -> col 2 ('h'), $ -> col 12 ('d').
        run_key(&mut st, &mut term, "0", Some("0"), false, false);
        assert_eq!(term.vi_mode_cursor.point.column, Column(0));
        run_key(&mut st, &mut term, "6", Some("^"), false, true);
        assert_eq!(term.vi_mode_cursor.point.column, Column(2));
        run_key(&mut st, &mut term, "4", Some("$"), false, true);
        assert_eq!(term.vi_mode_cursor.point.column, Column(12));

        // h/l single-cell steps.
        run_key(&mut st, &mut term, "h", Some("h"), false, false);
        assert_eq!(term.vi_mode_cursor.point.column, Column(11));
        run_key(&mut st, &mut term, "l", Some("l"), false, false);
        assert_eq!(term.vi_mode_cursor.point.column, Column(12));
    }

    #[test]
    fn word_motions_and_gg_g_and_h_m_l() {
        let mut body = String::new();
        for i in 0..20 {
            body.push_str(&format!("line{i:02} alpha.beta gamma\r\n"));
        }
        let mut term = term_with(40, 6, 100, &body);
        let mut st = CopyModeState::enter(&mut term);

        // `gg` jumps to topmost scrollback line.
        run_key(&mut st, &mut term, "g", Some("g"), false, false);
        assert!(st.pending_g);
        run_key(&mut st, &mut term, "g", Some("g"), false, false);
        assert!(!st.pending_g);
        assert_eq!(term.vi_mode_cursor.point.line, term.topmost_line());
        assert!(term.grid().display_offset() > 0);

        // `w` / `W` / `e` / `E` / `b` / `B` / `ge` / `gE` on "line00 alpha.beta gamma".
        run_key(&mut st, &mut term, "w", Some("w"), false, false);
        assert_eq!(term.vi_mode_cursor.point.column, Column(7)); // 'a' of alpha.beta
        run_key(&mut st, &mut term, "W", Some("W"), false, true);
        assert_eq!(term.vi_mode_cursor.point.column, Column(18)); // 'g' of gamma
        run_key(&mut st, &mut term, "E", Some("E"), false, true);
        assert_eq!(term.vi_mode_cursor.point.column, Column(22)); // 'a' end of gamma
        run_key(&mut st, &mut term, "g", Some("g"), false, false);
        run_key(&mut st, &mut term, "E", Some("E"), false, true);
        assert_eq!(term.vi_mode_cursor.point.column, Column(16)); // 'a' end of alpha.beta
        run_key(&mut st, &mut term, "B", Some("B"), false, true);
        assert_eq!(term.vi_mode_cursor.point.column, Column(7));

        // `H`, `M`, `L` move within current viewport.
        let top_vis = Line(-(term.grid().display_offset() as i32));
        run_key(&mut st, &mut term, "l", Some("L"), false, true);
        assert_eq!(term.vi_mode_cursor.point.line, top_vis + 5);
        run_key(&mut st, &mut term, "h", Some("H"), false, true);
        assert_eq!(term.vi_mode_cursor.point.line, top_vis);
        run_key(&mut st, &mut term, "m", Some("M"), false, true);
        assert_eq!(term.vi_mode_cursor.point.line, top_vis + 2);

        // `G` jumps to bottommost line and scrolls back to offset 0.
        run_key(&mut st, &mut term, "g", Some("G"), false, true);
        assert_eq!(term.vi_mode_cursor.point.line, term.bottommost_line());
        assert_eq!(term.grid().display_offset(), 0);
    }

    #[test]
    fn page_scrolls_clamp_at_top_and_bottom() {
        let mut body = String::new();
        for i in 0..30 {
            body.push_str(&format!("row-{i:02}\r\n"));
        }
        let mut term = term_with(20, 6, 100, &body);
        let mut st = CopyModeState::enter(&mut term);

        // Ctrl+u moves up half a page (3 lines).
        let before = term.vi_mode_cursor.point.line;
        run_key(&mut st, &mut term, "u", None, true, false);
        assert_eq!(term.vi_mode_cursor.point.line, before - 3);

        // Repeated Ctrl+b clamps cleanly at topmost_line without panic.
        for _ in 0..20 {
            run_key(&mut st, &mut term, "b", None, true, false);
        }
        assert_eq!(term.vi_mode_cursor.point.line, term.topmost_line());
        assert_eq!(term.grid().display_offset(), term.grid().history_size());

        // Repeated Ctrl+f / PageDown clamps cleanly at bottommost_line.
        for _ in 0..20 {
            run_key(&mut st, &mut term, "pagedown", None, false, false);
        }
        assert_eq!(term.vi_mode_cursor.point.line, term.bottommost_line());
        assert_eq!(term.grid().display_offset(), 0);
    }

    #[test]
    fn visual_char_line_block_preserve_anchor_and_yank_restores_scroll() {
        let mut body = String::new();
        for i in 0..20 {
            body.push_str(&format!("r{i:02} abcdef\r\n"));
        }
        let mut term = term_with(20, 6, 100, &body);
        // Start with scrollback at 0, enter Copy Mode.
        let mut st = CopyModeState::enter(&mut term);
        assert_eq!(st.saved_display_offset, 0);

        // Go to top (`gg`), move right to 'a' (col 4), start Char visual (`v`).
        run_key(&mut st, &mut term, "g", Some("g"), false, false);
        run_key(&mut st, &mut term, "g", Some("g"), false, false);
        assert!(term.grid().display_offset() > 0);
        for _ in 0..4 {
            run_key(&mut st, &mut term, "l", Some("l"), false, false);
        }
        run_key(&mut st, &mut term, "v", Some("v"), false, false);
        assert_eq!(st.visual, Some(VisualKind::Char));
        assert_eq!(st.badge(), "VISUAL");
        // Single cell under cursor is already included (`include_all`).
        assert_eq!(term.selection_to_string().as_deref(), Some("a"));

        // Move right 2 -> "abc".
        run_key(&mut st, &mut term, "l", Some("l"), false, false);
        run_key(&mut st, &mut term, "l", Some("l"), false, false);
        assert_eq!(term.selection_to_string().as_deref(), Some("abc"));

        // Switch to Block visual (`Ctrl+v`) preserving anchor at col 4, move down 1 row -> 2x3 block.
        run_key(&mut st, &mut term, "v", None, true, false);
        assert_eq!(st.visual, Some(VisualKind::Block));
        assert_eq!(st.badge(), "V-BLOCK");
        run_key(&mut st, &mut term, "j", Some("j"), false, false);
        assert_eq!(term.selection_to_string().as_deref(), Some("abc\nabc"));

        // Switch to Line visual (`V`) preserving anchor on row 0 -> full lines 0 and 1.
        run_key(&mut st, &mut term, "v", Some("V"), false, true);
        assert_eq!(st.visual, Some(VisualKind::Line));
        assert_eq!(st.badge(), "V-LINE");
        let line_sel = term.selection_to_string().expect("line selection");
        assert!(line_sel.contains("r00 abcdef") && line_sel.contains("r01 abcdef"));

        // Yank (`y`) returns selected text, exits Copy Mode, and restores saved_display_offset.
        let out = run_key(&mut st, &mut term, "y", Some("y"), false, false);
        assert_eq!(out, CopyModeOutcome::Yanked(line_sel));
        assert!(!term.mode().contains(TermMode::VI));
        assert!(term.selection.is_none());
        assert_eq!(term.grid().display_offset(), 0);
    }

    #[test]
    fn escape_clears_visual_first_then_exits_and_restores_scroll_offset() {
        let mut body = String::new();
        for i in 0..20 {
            body.push_str(&format!("line-{i:02}\r\n"));
        }
        let mut term = term_with(20, 6, 100, &body);
        term.scroll_display(Scroll::Delta(4));
        assert_eq!(term.grid().display_offset(), 4);

        let mut st = CopyModeState::enter(&mut term);
        assert_eq!(st.saved_display_offset, 4);

        // Scroll to top and start visual selection.
        run_key(&mut st, &mut term, "g", Some("g"), false, false);
        run_key(&mut st, &mut term, "g", Some("g"), false, false);
        assert_ne!(term.grid().display_offset(), 4);
        run_key(&mut st, &mut term, "v", Some("v"), false, false);
        assert!(st.visual.is_some());

        // First Escape clears visual only (stays in Copy Mode).
        let out1 = run_key(&mut st, &mut term, "escape", None, false, false);
        assert_eq!(out1, CopyModeOutcome::Continue);
        assert!(st.visual.is_none());
        assert!(term.selection.is_none());
        assert!(term.mode().contains(TermMode::VI));

        // Second Escape exits Copy Mode and restores saved display_offset (4).
        let out2 = run_key(&mut st, &mut term, "escape", None, false, false);
        assert_eq!(out2, CopyModeOutcome::Exit);
        assert!(!term.mode().contains(TermMode::VI));
        assert_eq!(term.grid().display_offset(), 4);
    }

    #[test]
    fn inline_search_forward_backward_wrap_and_cancel() {
        let mut term = term_with(
            30,
            6,
            50,
            "alpha [one]\r\nbeta two\r\nalpha [three]\r\ngamma\r\n",
        );
        let mut st = CopyModeState::enter(&mut term);
        // Move cursor to top-left (line 0, col 0).
        run_key(&mut st, &mut term, "g", Some("g"), false, false);
        run_key(&mut st, &mut term, "g", Some("g"), false, false);

        // Start forward search `/alpha [` (tests literal escaping of `[`).
        run_key(&mut st, &mut term, "/", Some("/"), false, false);
        assert!(st.search_prompt.is_some());
        for c in "alpha [".chars() {
            let s = c.to_string();
            run_key(&mut st, &mut term, &s, Some(&s), false, false);
        }
        // Live preview matches line 0, col 0.
        assert_eq!(term.vi_mode_cursor.point, Point::new(Line(0), Column(0)));
        // Commit with Enter.
        run_key(&mut st, &mut term, "enter", None, false, false);
        assert!(st.search_prompt.is_none());

        // `n` jumps to second match on line 2, col 0.
        run_key(&mut st, &mut term, "n", Some("n"), false, false);
        assert_eq!(term.vi_mode_cursor.point, Point::new(Line(2), Column(0)));

        // `n` again wraps around back to line 0, col 0.
        run_key(&mut st, &mut term, "n", Some("n"), false, false);
        assert_eq!(term.vi_mode_cursor.point, Point::new(Line(0), Column(0)));

        // `N` searches backwards and wraps back to line 2, col 0.
        run_key(&mut st, &mut term, "n", Some("N"), false, true);
        assert_eq!(term.vi_mode_cursor.point, Point::new(Line(2), Column(0)));

        // `?beta` searches backward, then Esc cancels and restores cursor to line 2, col 0.
        run_key(&mut st, &mut term, "/", Some("?"), false, true);
        for c in "beta".chars() {
            let s = c.to_string();
            run_key(&mut st, &mut term, &s, Some(&s), false, false);
        }
        assert_eq!(term.vi_mode_cursor.point, Point::new(Line(1), Column(0)));
        run_key(&mut st, &mut term, "escape", None, false, false);
        assert!(st.search_prompt.is_none());
        assert_eq!(term.vi_mode_cursor.point, Point::new(Line(2), Column(0)));
    }

    #[test]
    fn search_cancel_and_preview_clamp_saved_cursor_after_shrink_and_clear_scrollback() {
        let mut body = String::new();
        for i in 0..40 {
            body.push_str(&format!("line-{i:02} col-marker-at-far-right\r\n"));
        }
        let mut term = term_with(40, 6, 100, &body);
        let mut st = CopyModeState::enter(&mut term);

        // Move into deep scrollback and far right column, then start search.
        run_key(&mut st, &mut term, "g", Some("g"), false, false);
        run_key(&mut st, &mut term, "g", Some("g"), false, false);
        run_key(&mut st, &mut term, "4", Some("$"), false, true);
        assert!(term.vi_mode_cursor.point.line.0 < -10);
        assert!(term.vi_mode_cursor.point.column.0 > 15);
        run_key(&mut st, &mut term, "/", Some("/"), false, false);

        // Clear scrollback and shrink columns while SearchPrompt holds the old saved_cursor.
        let _ = crate::output::clear_scrollback(&mut term);
        term.resize(Dims(10, 4));

        // Typing a non-matching query triggers `preview_search` fallback -> must clamp, no panic.
        run_key(&mut st, &mut term, "z", Some("z"), false, false);
        assert!(term.vi_mode_cursor.point.line >= term.topmost_line());
        assert!(term.vi_mode_cursor.point.column <= term.last_column());

        // Cancelling the search restores clamped saved_cursor without panicking.
        run_key(&mut st, &mut term, "escape", None, false, false);
        assert!(st.search_prompt.is_none());
        assert!(term.vi_mode_cursor.point.line >= term.topmost_line());
        assert!(term.vi_mode_cursor.point.column <= term.last_column());
        let _ = term.renderable_content();
    }

    #[test]
    fn swap_alt_and_set_options_clamp_vi_cursor_and_render_safely() {
        let mut body = String::new();
        for i in 0..40 {
            body.push_str(&format!("history-{i:02}\r\n"));
        }
        let mut term = term_with(30, 6, 100, &body);
        let mut st = CopyModeState::enter(&mut term);
        run_key(&mut st, &mut term, "g", Some("g"), false, false);
        run_key(&mut st, &mut term, "g", Some("g"), false, false);
        assert!(term.vi_mode_cursor.point.line.0 < -10);

        // Swapping to alternate screen (which has zero scrollback) must clamp vi_mode_cursor.
        term.swap_alt();
        assert!(term.vi_mode_cursor.point.line >= term.topmost_line());
        let _ = term.renderable_content();

        // Swap back to primary screen, scroll deep into history, then lower scrolling_history.
        term.swap_alt();
        run_key(&mut st, &mut term, "g", Some("g"), false, false);
        run_key(&mut st, &mut term, "g", Some("g"), false, false);
        assert!(term.vi_mode_cursor.point.line.0 < -10);
        term.set_options(Config {
            scrolling_history: 2,
            ..Config::default()
        });
        assert!(term.vi_mode_cursor.point.line >= term.topmost_line());
        let _ = term.renderable_content();
    }

    #[test]
    fn ctrl_shift_c_does_not_exit_or_cancel_search_and_external_selection_clear_reconciles_visual()
    {
        let mut term = term_with(30, 6, 50, "alpha beta\r\ngamma delta\r\n");
        let mut st = CopyModeState::enter(&mut term);

        // Ctrl+Shift+C must NOT decode as Exit or SearchCancel.
        assert_eq!(
            decode_key("c", Some("C"), true, false, true, &st),
            CopyModeCmd::Noop
        );
        run_key(&mut st, &mut term, "g", Some("g"), false, false);
        assert!(st.pending_g);
        assert_eq!(
            decode_key("c", Some("C"), true, false, true, &st),
            CopyModeCmd::Noop
        );
        run_key(&mut st, &mut term, "escape", None, false, false);
        assert!(!st.pending_g);
        run_key(&mut st, &mut term, "/", Some("/"), false, false);
        assert!(st.search_prompt.is_some());
        assert_eq!(
            decode_key("c", Some("C"), true, false, true, &st),
            CopyModeCmd::Noop
        );
        run_key(&mut st, &mut term, "escape", None, false, false);

        // Start visual mode, then simulate an external selection clear (e.g., grid mutation).
        run_key(&mut st, &mut term, "v", Some("v"), false, false);
        assert_eq!(st.visual, Some(VisualKind::Char));
        term.selection = None;

        // Pressing `v` again reconciles stale `visual` first and immediately starts a new selection.
        run_key(&mut st, &mut term, "v", Some("v"), false, false);
        assert_eq!(st.visual, Some(VisualKind::Char));
        assert!(term.selection.is_some());
    }
}
