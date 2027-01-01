//! The visible grid copied out of the emulator, with colours and attributes
//! resolved, so painting happens without the terminal lock.
//!
//! A [`Snapshot`] is kept between frames and refreshed in place: buffers are
//! reused, and when alacritty_terminal's damage tracking says only some lines
//! changed only those rows are copied again. Each row carries a generation
//! number, bumped whenever its contents are re-copied, which the painter uses
//! to keep shaped text for unchanged rows.
//!
//! The selection and the cursor are not baked into the cells: they are kept
//! as data (`selection`, `cursor`) and drawn on top, so moving the cursor or
//! the selection never invalidates a row.

use crate::runs::{CellView, TextStyle, Underline};
use crate::theme::{Theme, dim};
use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::selection::SelectionRange;
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::{Term, TermDamage};
use alacritty_terminal::vte::ansi::{CursorShape, Rgb};
use std::ops::RangeInclusive;
use std::sync::Arc;

/// Zero-width characters kept per cell. A hostile stream can attach any number
/// to one cell; more than this is never useful.
const MAX_ZEROWIDTH_PER_CELL: usize = 8;
/// Most distinct OSC 8 hyperlink URIs kept per row.
const MAX_LINKS_PER_ROW: usize = 64;
/// Longest OSC 8 hyperlink URI kept per cell (matches `term_menu::URL_MAX`).
const MAX_LINK_URI_BYTES: usize = 2048;

/// One row of the visible grid.
#[derive(Default, Clone)]
pub struct RowView {
    pub cells: Vec<CellView>,
    /// Zero-width characters of this row's cells (see [`CellView::zerowidth`]).
    pub zw: Vec<char>,
    /// Deduplicated OSC 8 hyperlink URIs referenced by [`CellView::link`] (1-based).
    pub links: Vec<Arc<str>>,
    /// Whether this row soft-wrapped onto the following row (`Flags::WRAPLINE`).
    pub wrapped: bool,
    /// Bumped each time the row is copied again from the emulator.
    pub generation: u64,
}

impl RowView {
    /// OSC 8 hyperlink URI attached to cell `col`, if any.
    pub fn hyperlink(&self, col: usize) -> Option<&str> {
        let cell = self.cells.get(col)?;
        let idx = if cell.link != 0 {
            cell.link
        } else if cell.width == 0 && col > 0 {
            self.cells.get(col - 1)?.link
        } else {
            0
        };
        if idx == 0 {
            None
        } else {
            self.links.get(idx as usize - 1).map(|s| &**s)
        }
    }
}

impl crate::term_menu::LinkRowSource for RowView {
    fn cols(&self) -> usize {
        self.cells.len()
    }

    fn wrapped(&self) -> bool {
        self.wrapped
    }

    fn cell_char(&self, col: usize) -> char {
        match self.cells.get(col) {
            Some(c) if c.width == 0 => '\0',
            Some(c) => c.ch,
            None => ' ',
        }
    }

    fn cell_hyperlink(&self, col: usize) -> Option<&str> {
        self.hyperlink(col)
    }
}

/// Where the cursor is and what it looks like, in viewport coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorView {
    pub row: usize,
    pub col: usize,
    /// 2 when the cursor sits on a wide character (leading cell and spacer), else 1.
    pub cols: usize,
    pub shape: CursorShape,
    /// Whether the emulator wants the cursor to blink (DECSCUSR / DEC mode 12).
    pub blinking: bool,
}

/// How much work the last [`Snapshot::update`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Refreshed {
    pub rows: usize,
    pub full: bool,
    pub scroll_delta: isize,
}

#[derive(Default)]
pub struct Snapshot {
    pub cols: usize,
    pub rows: Vec<RowView>,
    pub cursor: Option<CursorView>,
    pub selection: Option<SelectionRange>,
    pub display_offset: usize,
    pub history_size: usize,
    pub first_stable_row: i64,
    grid_epoch: u64,
    dirty: Vec<bool>,
    next_generation: u64,
}

fn underline_of(flags: Flags) -> Underline {
    if flags.contains(Flags::UNDERCURL) {
        Underline::Curly
    } else if flags.contains(Flags::DOUBLE_UNDERLINE) {
        Underline::Double
    } else if flags.contains(Flags::DOTTED_UNDERLINE) {
        Underline::Dotted
    } else if flags.contains(Flags::DASHED_UNDERLINE) {
        Underline::Dashed
    } else if flags.contains(Flags::UNDERLINE) {
        Underline::Single
    } else {
        Underline::None
    }
}

/// The colour a cell's background shows as: in a see-through window a cell with its own
/// background is drawn at the window opacity, over the window's own background (the closest
/// known colour to what is behind). Text contrast is measured against this, not the opaque
/// colour, or a light bar's text turns dark and is lost on a dark window. With a window tint the
/// window's own colour is the tint: a default-background cell shows the tint itself, and a
/// coloured cell is mixed with it.
fn shown_bg(bg: Rgb, theme: &Theme) -> Rgb {
    let d = theme.window_fill();
    if bg == theme.background {
        return d;
    }
    let a = theme.cell_bg_alpha.clamp(0.0, 1.0);
    if a >= 1.0 {
        return bg;
    }
    let m = |c: u8, d: u8| (f32::from(c) * a + f32::from(d) * (1.0 - a)).round() as u8;
    Rgb {
        r: m(bg.r, d.r),
        g: m(bg.g, d.g),
        b: m(bg.b, d.b),
    }
}

/// The renderer's view of one emulator cell. Pure: no selection, no cursor.
pub fn cell_view(
    cell: &Cell,
    theme: &Theme,
    colors: &alacritty_terminal::term::color::Colors,
    contrast: Option<&mut crate::readable::ContrastCache>,
) -> CellView {
    let flags = cell.flags;
    let mut fg = theme.resolve(cell.fg, colors);
    let mut bg = theme.resolve(cell.bg, colors);
    if flags.contains(Flags::INVERSE) {
        std::mem::swap(&mut fg, &mut bg);
    }
    if flags.contains(Flags::DIM) && !flags.contains(Flags::BOLD) {
        fg = dim(fg);
    }
    // Minimum contrast (a setting): text that would be hard to read on its own cell background
    // is moved toward black or white. A hidden cell and blank space cells without decorations
    // are left alone.
    let has_visible_fg = !(cell.c == ' '
        && cell.zerowidth().is_none_or(|z| z.is_empty())
        && !flags.intersects(Flags::ALL_UNDERLINES | Flags::STRIKEOUT));
    if theme.min_contrast > 1.0 && !flags.contains(Flags::HIDDEN) && has_visible_fg {
        fg = match contrast {
            Some(cache) => cache.ensure(fg, shown_bg(bg, theme)),
            None => crate::readable::ensure(fg, shown_bg(bg, theme), theme.min_contrast),
        };
    }
    if flags.contains(Flags::HIDDEN) {
        // Hidden text takes the colour it is drawn on (the tint on a default cell).
        fg = if bg == theme.background {
            theme.window_fill()
        } else {
            bg
        };
    }
    let (ch, width) = if flags.contains(Flags::WIDE_CHAR_SPACER) {
        (' ', 0)
    } else if flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
        (' ', 1)
    } else {
        let ch = if cell.c.is_control() { ' ' } else { cell.c };
        (
            ch,
            if flags.contains(Flags::WIDE_CHAR) {
                2
            } else {
                1
            },
        )
    };
    CellView::new(
        ch,
        width,
        TextStyle {
            fg,
            bold: flags.contains(Flags::BOLD),
            italic: flags.contains(Flags::ITALIC),
            underline: underline_of(flags),
            underline_color: cell.underline_color().map(|c| theme.resolve(c, colors)),
            strike: flags.contains(Flags::STRIKEOUT),
        },
        bg,
    )
}

fn blank(theme: &Theme) -> CellView {
    CellView::new(
        ' ',
        1,
        TextStyle {
            fg: theme.foreground,
            bold: false,
            italic: false,
            underline: Underline::None,
            underline_color: None,
            strike: false,
        },
        theme.background,
    )
}

fn intern_row_link(links: &mut Vec<Arc<str>>, uri: &str) -> u16 {
    if uri.is_empty() || uri.len() > MAX_LINK_URI_BYTES {
        return 0;
    }
    if links.last().is_some_and(|s| &**s == uri) {
        return links.len() as u16;
    }
    if let Some(pos) = links.iter().position(|s| &**s == uri) {
        return (pos + 1) as u16;
    }
    if links.len() >= MAX_LINKS_PER_ROW {
        return 0;
    }
    links.push(Arc::from(uri));
    links.len() as u16
}

impl Snapshot {
    /// Update only the selection range without touching rows or resetting damage.
    pub fn sync_selection<T>(&mut self, term: &Term<T>) {
        self.selection = term.selection.as_ref().and_then(|s| s.to_range(term));
    }

    /// Refresh from the emulator. `cols` x `rows` is the size the view shows
    /// (normally the emulator's own). Copies only damaged rows when it can.
    #[cfg(test)]
    pub fn update<T: EventListener>(
        &mut self,
        term: &mut Term<T>,
        theme: &Theme,
        cols: usize,
        rows: usize,
    ) -> Refreshed {
        self.update_incremental(term, theme, cols, rows, false)
    }

    /// Like [`Snapshot::update`], with `pure_scroll` indicating that no grid content mutated since
    /// the last snapshot (only `scroll_display` moved the viewport), allowing `self.rows` rotation
    /// and copying only the newly exposed rows.
    pub fn update_incremental<T: EventListener>(
        &mut self,
        term: &mut Term<T>,
        theme: &Theme,
        cols: usize,
        rows: usize,
        pure_scroll: bool,
    ) -> Refreshed {
        self.dirty.clear();
        self.dirty.resize(rows, false);
        let offset = term.grid().display_offset();
        let scrolled = i64::try_from(term.grid().scrolled_lines()).unwrap_or(i64::MAX);
        let first_stable_row = scrolled - offset as i64;
        let grid_epoch = term.grid().epoch();
        let same_dims = self.rows.len() == rows && self.cols == cols;
        let same_epoch = grid_epoch == self.grid_epoch;
        let delta = first_stable_row - self.first_stable_row;

        let mut scroll_delta: isize = 0;
        let mut full = !same_dims || !same_epoch;
        let mut reuse_scroll = false;

        if !full {
            match term.damage() {
                TermDamage::Full => {
                    if pure_scroll && delta != 0 && delta.unsigned_abs() < rows as u64 {
                        reuse_scroll = true;
                    } else if delta != 0 || !pure_scroll {
                        full = true;
                    }
                }
                TermDamage::Partial(it) => {
                    if delta == 0 {
                        for d in it {
                            if let Some(f) = self.dirty.get_mut(d.line) {
                                *f = true;
                            }
                        }
                    } else if delta.unsigned_abs() < rows as u64 {
                        reuse_scroll = true;
                        for d in it {
                            if let Some(f) = self.dirty.get_mut(d.line) {
                                *f = true;
                            }
                        }
                    } else {
                        full = true;
                    }
                }
            }
        }
        term.reset_damage();

        if full {
            self.rows.resize_with(rows, RowView::default);
            self.rows.truncate(rows);
            self.dirty.fill(true);
        } else if reuse_scroll {
            let d = delta as isize;
            scroll_delta = d;
            if d > 0 {
                let k = d as usize;
                self.rows.rotate_left(k);
                self.dirty[rows - k..rows].fill(true);
            } else {
                let k = (-d) as usize;
                self.rows.rotate_right(k);
                self.dirty[0..k].fill(true);
            }
        }
        self.cols = cols;
        self.display_offset = offset;
        self.history_size = term.grid().history_size();
        self.first_stable_row = first_stable_row;
        self.grid_epoch = grid_epoch;

        let cursor_blinking = term.cursor_style().blinking;
        let any_dirty = self.dirty.iter().any(|&d| d);
        let mut contrast = (theme.min_contrast > 1.0 && any_dirty)
            .then(|| crate::readable::ContrastCache::new(theme.min_contrast));

        // Defensively clamp vi_mode_cursor before `renderable_content()` so a grid shrink,
        // scrollback reduction, or alt-screen swap can never index out of bounds.
        if term.mode().contains(alacritty_terminal::term::TermMode::VI) {
            term.vi_mode_cursor.point.line = term
                .vi_mode_cursor
                .point
                .line
                .grid_clamp(term, alacritty_terminal::index::Boundary::Grid);
            term.vi_mode_cursor.point.column =
                term.vi_mode_cursor.point.column.min(term.last_column());
        }
        let content = term.renderable_content();
        let colors = content.colors;
        let blank_cell = blank(theme);
        let default_view = cell_view(&Cell::DEFAULT, theme, colors, contrast.as_mut());
        let mut refreshed = 0;
        for (r, row_dirty) in self.dirty.iter().enumerate() {
            if !*row_dirty {
                continue;
            }
            refreshed += 1;
            let line = Line(r as i32 - offset as i32);
            let src = &term.grid()[line];
            self.next_generation += 1;
            let row = &mut self.rows[r];
            row.generation = self.next_generation;
            row.cells.clear();
            row.zw.clear();
            row.links.clear();
            let grid_cols = term.grid().columns();
            row.wrapped = grid_cols > 0
                && src.len() >= grid_cols
                && src[Column(grid_cols - 1)].flags.contains(Flags::WRAPLINE);
            let n = cols.min(grid_cols);
            let stored = n.min(src.len());
            for c in 0..stored {
                let cell = &src[Column(c)];
                let mut v = cell_view(cell, theme, colors, contrast.as_mut());
                if let Some(zw) = cell.zerowidth().filter(|z| !z.is_empty()) {
                    v.zw_start = row.zw.len() as u32;
                    let take = zw.len().min(MAX_ZEROWIDTH_PER_CELL);
                    v.zw_len = take as u8;
                    row.zw.extend_from_slice(&zw[..take]);
                }
                if let Some(hl) = cell.hyperlink() {
                    v.link = intern_row_link(&mut row.links, hl.uri());
                }
                row.cells.push(v);
            }
            if stored < n {
                row.cells.resize(n, default_view);
            }
            row.cells.resize(cols, blank_cell);
        }

        // Cursor and selection: cheap, always recomputed.
        self.selection = content.selection;
        let cp = content.cursor.point;
        let shape = content.cursor.shape;
        let crow = cp.line.0 + offset as i32;
        self.cursor = None;
        if shape != CursorShape::Hidden && crow >= 0 && (crow as usize) < rows && cp.column.0 < cols
        {
            let row = &self.rows[crow as usize];
            let (col, width) = match row.cells.get(cp.column.0) {
                Some(c) if c.width == 2 => (cp.column.0, 2),
                Some(c) if c.width == 0 && cp.column.0 > 0 => (cp.column.0 - 1, 2),
                _ => (cp.column.0, 1),
            };
            self.cursor = Some(CursorView {
                row: crow as usize,
                col,
                cols: width,
                shape,
                blinking: cursor_blinking,
            });
        }
        Refreshed {
            rows: refreshed,
            full,
            scroll_delta,
        }
    }
}

/// Columns of viewport row `row` covered by the selection, if any. A wide
/// character selected at the end of the range includes its spacer cell.
pub fn selection_cols(
    sel: &SelectionRange,
    row: usize,
    display_offset: usize,
    cells: &[CellView],
) -> Option<RangeInclusive<usize>> {
    let cols = cells.len();
    if cols == 0 {
        return None;
    }
    let line = Line(row as i32 - display_offset as i32);
    if line < sel.start.line || line > sel.end.line {
        return None;
    }
    let (start, end) = if sel.is_block {
        (sel.start.column.0, sel.end.column.0)
    } else {
        (
            if line == sel.start.line {
                sel.start.column.0
            } else {
                0
            },
            if line == sel.end.line {
                sel.end.column.0
            } else {
                cols - 1
            },
        )
    };
    let end = end.min(cols - 1);
    if start > end {
        return None;
    }
    let end = if cells[end].width == 2 {
        (end + 1).min(cols - 1)
    } else {
        end
    };
    Some(start..=end)
}

/// The cell a screen position maps to, as a point in grid coordinates
/// (negative lines are scrollback) and which half of the cell was hit.
pub fn grid_point(col: usize, row: usize, display_offset: usize) -> Point {
    Point::new(Line(row as i32 - display_offset as i32), Column(col))
}

/// Visible text of the screen, one line per row (used by tests and the self-test).
pub fn screen_text<T: EventListener>(term: &Term<T>) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::grid::Scroll;
    use alacritty_terminal::index::Side;
    use alacritty_terminal::selection::{Selection, SelectionType};
    use alacritty_terminal::term::Config;
    use alacritty_terminal::vte::ansi::{Processor, Rgb};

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

    struct Rig {
        term: Term<VoidListener>,
        parser: Processor,
        theme: Theme,
        snap: Snapshot,
    }

    impl Rig {
        fn new(cols: usize, rows: usize) -> Rig {
            let config = Config {
                scrolling_history: 100,
                ..Config::default()
            };
            Rig {
                term: Term::new(config, &Dims(cols, rows), VoidListener),
                parser: Processor::new(),
                theme: Theme::default(),
                snap: Snapshot::default(),
            }
        }
        fn feed(&mut self, s: &str) {
            self.parser.advance(&mut self.term, s.as_bytes());
        }
        fn update(&mut self) -> Refreshed {
            let (c, r) = (self.term.columns(), self.term.screen_lines());
            self.snap.update(&mut self.term, &self.theme, c, r)
        }
        fn cell(&self, row: usize, col: usize) -> CellView {
            self.snap.rows[row].cells[col]
        }
    }

    #[test]
    fn plain_text_uses_the_theme_colours() {
        let mut r = Rig::new(20, 4);
        r.feed("hi");
        r.update();
        let c = r.cell(0, 0);
        assert_eq!(c.ch, 'h');
        assert_eq!(c.style.fg, r.theme.foreground);
        assert_eq!(c.bg, r.theme.background);
        assert_eq!(r.cell(0, 5).ch, ' ');
    }

    #[test]
    fn inverse_swaps_foreground_and_background() {
        let mut r = Rig::new(20, 4);
        r.feed("\x1b[7mx\x1b[0m");
        r.update();
        let c = r.cell(0, 0);
        assert_eq!(c.style.fg, r.theme.background);
        assert_eq!(c.bg, r.theme.foreground);
    }

    #[test]
    fn hidden_text_takes_the_background_colour() {
        let mut r = Rig::new(20, 4);
        r.feed("\x1b[8msecret\x1b[0m");
        r.update();
        let c = r.cell(0, 0);
        assert_eq!(c.ch, 's');
        assert_eq!(c.style.fg, c.bg);
    }

    #[test]
    fn dim_dims_unless_bold() {
        let mut r = Rig::new(20, 4);
        r.feed("\x1b[2md\x1b[0m\x1b[1;2mb\x1b[0m");
        r.update();
        assert_eq!(r.cell(0, 0).style.fg, dim(r.theme.foreground));
        assert_ne!(r.cell(0, 0).style.fg, r.theme.foreground);
        assert_eq!(
            r.cell(0, 1).style.fg,
            r.theme.foreground,
            "bold wins over dim"
        );
        assert!(r.cell(0, 1).style.bold);
    }

    #[test]
    fn attributes_are_carried() {
        let mut r = Rig::new(30, 4);
        r.feed("\x1b[3;4;9mz\x1b[0m\x1b[4:3mw\x1b[0m\x1b[4:2md");
        r.update();
        let z = r.cell(0, 0).style;
        assert!(z.italic && z.strike);
        assert_eq!(z.underline, Underline::Single);
        assert_eq!(r.cell(0, 1).style.underline, Underline::Curly);
        assert_eq!(r.cell(0, 2).style.underline, Underline::Double);
    }

    #[test]
    fn wide_characters_occupy_two_cells_with_a_spacer() {
        let mut r = Rig::new(20, 4);
        r.feed("a\u{65e5}b");
        r.update();
        assert_eq!((r.cell(0, 0).ch, r.cell(0, 0).width), ('a', 1));
        assert_eq!((r.cell(0, 1).ch, r.cell(0, 1).width), ('\u{65e5}', 2));
        assert_eq!(r.cell(0, 2).width, 0, "spacer");
        assert_eq!((r.cell(0, 3).ch, r.cell(0, 3).width), ('b', 1));
    }

    #[test]
    fn zero_width_characters_are_kept_with_their_cell() {
        let mut r = Rig::new(20, 4);
        // e + combining acute, then a ZWJ after a wide emoji, then a variation selector.
        r.feed("e\u{301}x\u{1f469}\u{200d}\u{1f469}\u{2764}\u{fe0f}");
        r.update();
        let row = &r.snap.rows[0];
        let e = row.cells[0];
        assert_eq!(e.ch, 'e');
        assert_eq!(e.zerowidth(&row.zw), &['\u{301}']);
        assert_eq!(row.cells[1].zerowidth(&row.zw), &[] as &[char]);
        let woman = row.cells[2];
        assert_eq!(woman.ch, '\u{1f469}');
        assert_eq!(woman.zerowidth(&row.zw), &['\u{200d}']);
        // The second emoji is a cell of its own (cols 4-5); the heart carries VS16.
        assert_eq!(row.cells[4].ch, '\u{1f469}');
        let heart_col = (0..20)
            .find(|&c| row.cells[c].ch == '\u{2764}')
            .expect("heart");
        assert_eq!(row.cells[heart_col].zerowidth(&row.zw), &['\u{fe0f}']);
        // And the segments the painter builds keep them.
        let segs = crate::runs::text_segments(&row.cells, &row.zw);
        let text: String = segs
            .iter()
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>()
            .join("|");
        assert!(text.contains("e\u{301}"), "{text:?}");
        assert!(text.contains("\u{1f469}\u{200d}\u{1f469}"), "{text:?}");
        assert!(text.contains("\u{2764}\u{fe0f}"), "{text:?}");
    }

    #[test]
    fn cursor_position_shape_and_width() {
        let mut r = Rig::new(20, 4);
        r.feed("ab");
        r.update();
        let c = r.snap.cursor.expect("cursor");
        assert_eq!(
            (c.row, c.col, c.cols, c.shape),
            (0, 2, 1, CursorShape::Block)
        );
        // On a wide character: both cells.
        r.feed("\r\u{65e5}\r");
        r.update();
        let c = r.snap.cursor.expect("cursor");
        assert_eq!((c.row, c.col, c.cols), (0, 0, 2));
        // Hidden cursor.
        r.feed("\x1b[?25l");
        r.update();
        assert!(r.snap.cursor.is_none());
        r.feed("\x1b[?25h\x1b[6 q"); // beam
        r.update();
        assert_eq!(r.snap.cursor.map(|c| c.shape), Some(CursorShape::Beam));
    }

    #[test]
    fn only_damaged_rows_are_copied_again() {
        let mut r = Rig::new(20, 10);
        let first = r.update();
        assert!(first.full);
        assert_eq!(first.rows, 10);
        let again = r.update();
        // Nothing changed: at most the cursor row is touched.
        assert!(!again.full);
        assert!(again.rows <= 1, "{again:?}");
        let gens: Vec<u64> = r.snap.rows.iter().map(|x| x.generation).collect();
        r.feed("\x1b[5;1Hhello");
        let upd = r.update();
        assert!(!upd.full);
        assert!(upd.rows >= 1 && upd.rows <= 2, "{upd:?}");
        assert_eq!(r.cell(4, 0).ch, 'h');
        let gens2: Vec<u64> = r.snap.rows.iter().map(|x| x.generation).collect();
        assert_ne!(gens[4], gens2[4], "the changed row is new");
        assert_eq!(
            gens[8], gens2[8],
            "an untouched row keeps its generation (and its shaped text)"
        );
    }

    #[test]
    fn scrolling_and_scrollback_refresh_everything_and_match_a_full_copy() {
        let mut r = Rig::new(10, 5);
        for i in 0..30 {
            r.feed(&format!("line{i}\r\n"));
        }
        r.update();
        r.term.scroll_display(Scroll::Delta(7));
        let u = r.update();
        assert!(u.full, "scrolled back: always a full copy");
        let mut fresh = Rig::new(10, 5);
        for i in 0..30 {
            fresh.feed(&format!("line{i}\r\n"));
        }
        fresh.term.scroll_display(Scroll::Delta(7));
        fresh.update();
        for row in 0..5 {
            let a: String = r.snap.rows[row].cells.iter().map(|c| c.ch).collect();
            let b: String = fresh.snap.rows[row].cells.iter().map(|c| c.ch).collect();
            assert_eq!(a, b);
        }
        assert_eq!(r.snap.display_offset, 7);
        // The cursor is below the viewport now.
        assert!(r.snap.cursor.is_none());
    }

    #[test]
    fn incremental_updates_match_a_full_copy() {
        let mut r = Rig::new(30, 8);
        for step in [
            "abc\r\n",
            "\x1b[3;5Hmid",
            "\x1b[2J",
            "x\x1b[1;31mred\x1b[0m\r\n",
            "\x1b[8;1Hbottom\r\nmore",
        ] {
            r.feed(step);
            r.update();
        }
        let mut f = Rig::new(30, 8);
        for step in [
            "abc\r\n",
            "\x1b[3;5Hmid",
            "\x1b[2J",
            "x\x1b[1;31mred\x1b[0m\r\n",
            "\x1b[8;1Hbottom\r\nmore",
        ] {
            f.feed(step);
        }
        f.update();
        for row in 0..8 {
            for col in 0..30 {
                let (a, b) = (r.cell(row, col), f.cell(row, col));
                assert_eq!(
                    (a.ch, a.style, a.bg, a.width),
                    (b.ch, b.style, b.bg, b.width),
                    "row {row} col {col}"
                );
            }
        }
    }

    #[test]
    fn selection_spans_follow_the_range() {
        let mut r = Rig::new(10, 5);
        r.feed("aaaaaaaaaa\r\nbbbbbbbbbb\r\ncccccccccc\r\n");
        r.term.selection = Some(Selection::new(
            SelectionType::Simple,
            Point::new(Line(0), Column(3)),
            Side::Left,
        ));
        if let Some(s) = r.term.selection.as_mut() {
            s.update(Point::new(Line(2), Column(4)), Side::Right);
        }
        r.update();
        let sel = r.snap.selection.expect("selection");
        let cells = &r.snap.rows[0].cells;
        assert_eq!(selection_cols(&sel, 0, 0, cells), Some(3..=9));
        assert_eq!(selection_cols(&sel, 1, 0, cells), Some(0..=9));
        assert_eq!(selection_cols(&sel, 2, 0, cells), Some(0..=4));
        assert_eq!(selection_cols(&sel, 3, 0, cells), None);
    }

    #[test]
    fn selection_rows_are_viewport_rows_shifted_by_the_display_offset() {
        let mut r = Rig::new(10, 5);
        for i in 0..20 {
            r.feed(&format!("l{i}\r\n"));
        }
        // Line(-3) is three lines into the scrollback. With the display scrolled
        // back by 5 it is drawn on viewport row 2.
        let range = SelectionRange::new(
            Point::new(Line(-3), Column(1)),
            Point::new(Line(-3), Column(2)),
            false,
        );
        let cells = vec![blank(&Theme::default()); 10];
        assert_eq!(selection_cols(&range, 2, 5, &cells), Some(1..=2));
        assert_eq!(selection_cols(&range, 3, 5, &cells), None);
        assert_eq!(selection_cols(&range, 2, 0, &cells), None);
    }

    #[test]
    fn selection_that_ends_on_a_wide_character_includes_its_spacer() {
        let mut cells = vec![blank(&Theme::default()); 6];
        cells[2] = CellView::new('\u{65e5}', 2, cells[0].style, Rgb { r: 0, g: 0, b: 0 });
        cells[3] = CellView::new(' ', 0, cells[0].style, Rgb { r: 0, g: 0, b: 0 });
        let range = SelectionRange::new(
            Point::new(Line(0), Column(1)),
            Point::new(Line(0), Column(2)),
            false,
        );
        assert_eq!(selection_cols(&range, 0, 0, &cells), Some(1..=3));
    }

    #[test]
    fn grid_points_carry_the_scrollback_offset() {
        assert_eq!(grid_point(4, 0, 0), Point::new(Line(0), Column(4)));
        assert_eq!(grid_point(4, 0, 5), Point::new(Line(-5), Column(4)));
        assert_eq!(grid_point(0, 3, 5), Point::new(Line(-2), Column(0)));
    }

    #[test]
    fn blank_cells_skip_contrast_math_and_cached_snapshot_matches_uncached() {
        let mut r = Rig::new(20, 4);
        r.theme.min_contrast = 4.5;
        // Low-contrast dark grey on dark background: visible text adjusts, plain space skips.
        r.feed("\x1b[38;2;40;40;50m \x1b[4m \x1b[0m\x1b[38;2;40;40;50mx");
        r.update();
        let raw_fg = Rgb {
            r: 40,
            g: 40,
            b: 50,
        };
        let adjusted = crate::readable::ensure(raw_fg, r.theme.background, 4.5);
        assert_ne!(adjusted, raw_fg);
        assert_eq!(r.cell(0, 0).style.fg, raw_fg, "plain blank skips contrast");
        assert_eq!(
            r.cell(0, 1).style.fg,
            adjusted,
            "underlined blank still checks contrast"
        );
        assert_eq!(r.cell(0, 2).style.fg, adjusted, "visible glyph matches");
    }

    #[test]
    fn contrast_on_a_coloured_cell_measures_the_see_through_colour() {
        // A light green bar with light text: on the opaque green the text darkens, but in a
        // window at 30% the bar shows mostly the dark window, where light text must stay light.
        let feed = "\x1b[48;2;80;200;120m\x1b[38;2;230;230;230mx";
        let mut solid = Rig::new(4, 2);
        solid.theme.min_contrast = 4.5;
        solid.feed(feed);
        solid.update();
        let mut clear = Rig::new(4, 2);
        clear.theme.min_contrast = 4.5;
        clear.theme.cell_bg_alpha = 0.3;
        clear.feed(feed);
        clear.update();
        let light = |c: Rgb| u16::from(c.r) + u16::from(c.g) + u16::from(c.b);
        assert!(
            light(solid.cell(0, 0).style.fg) < 300,
            "solid: text darkened on green"
        );
        assert!(
            light(clear.cell(0, 0).style.fg) > 600,
            "see-through: text stays light"
        );
        // The cell keeps its own colour; only the text check uses the shown colour.
        assert_eq!(clear.cell(0, 0).bg, solid.cell(0, 0).bg);
    }

    #[test]
    fn contrast_on_a_default_cell_measures_the_window_tint() {
        // Light default text on a dark theme; the window is tinted near-white. Without the tint
        // the text is fine as it is; on the tint it has to turn dark to stay readable.
        let feed = "\x1b[38;2;220;220;220mx";
        let tint = Rgb {
            r: 0xf5,
            g: 0xf5,
            b: 0xf4,
        };
        let mut plain = Rig::new(4, 2);
        plain.theme.min_contrast = 4.5;
        plain.theme.cell_bg_alpha = 0.8;
        plain.feed(feed);
        plain.update();
        let mut tinted = Rig::new(4, 2);
        tinted.theme.min_contrast = 4.5;
        tinted.theme.cell_bg_alpha = 0.8;
        tinted.theme.window_tint = Some(tint);
        tinted.feed(feed);
        tinted.update();
        let fg = tinted.cell(0, 0).style.fg;
        assert!(crate::readable::ratio(fg, tint) >= 4.5, "{fg:?}");
        assert_eq!(
            plain.cell(0, 0).style.fg,
            Rgb {
                r: 220,
                g: 220,
                b: 220
            }
        );
        // The cell keeps the theme background (it is the window fill that is tinted).
        assert_eq!(tinted.cell(0, 0).bg, tinted.theme.background);
    }

    #[test]
    fn a_coloured_cell_is_measured_over_the_tint_and_keeps_its_colour() {
        let bar = Rgb {
            r: 40,
            g: 40,
            b: 120,
        };
        let tint = Rgb {
            r: 250,
            g: 250,
            b: 250,
        };
        let mut theme = Theme::dark();
        theme.cell_bg_alpha = 0.5;
        let dark = shown_bg(bar, &theme);
        theme.window_tint = Some(tint);
        let light = shown_bg(bar, &theme);
        let sum = |c: Rgb| u16::from(c.r) + u16::from(c.g) + u16::from(c.b);
        assert!(sum(light) > sum(dark), "{light:?} {dark:?}");
        assert_eq!(shown_bg(theme.background, &theme), tint);
        theme.cell_bg_alpha = 1.0;
        assert_eq!(
            shown_bg(bar, &theme),
            bar,
            "solid cells show their own colour"
        );
    }

    #[test]
    fn scrolled_back_unchanged_viewport_copies_zero_rows() {
        let mut r = Rig::new(12, 5);
        for i in 0..20 {
            r.feed(&format!("line{i:02}\r\n"));
        }
        r.update();
        r.term.scroll_display(Scroll::Delta(6));
        let u1 = r.update();
        assert!(u1.full);
        assert_eq!(u1.rows, 5);

        // Cursor is below viewport (at row 4 + 6 = 10 >= 5), so a subsequent idle update with
        // unchanged scrollback offset copies 0 rows!
        let u2 = r.update();
        assert!(!u2.full);
        assert_eq!(u2.rows, 0);

        // If a cell on row 0 (visible in the scrolled-back window? No, visible rows 0..5 show
        // history, and cursor at grid line 4 is off screen; updating grid line 0 affects nothing
        // if offset == 6 >= 5; at offset == 2, grid line 0 maps to viewport row 2).
        r.term.scroll_display(Scroll::Delta(-4)); // offset = 2
        r.update();
        let gens_before: Vec<u64> = r.snap.rows.iter().map(|row| row.generation).collect();
        // Mutate grid line 0 (which is viewport row 2 at offset=2) without scrolling.
        r.feed("\x1b[1;1HEDIT");
        let u3 = r.update();
        assert!(!u3.full);
        // Only damaged rows (cursor / line 0) are copied; untouched scrollback rows 0..2 keep gen.
        assert!(u3.rows <= 2, "{u3:?}");
        assert_eq!(r.snap.rows[0].generation, gens_before[0]);
        assert_eq!(r.snap.rows[1].generation, gens_before[1]);
    }

    #[test]
    fn scroll_delta_rotates_and_copies_only_newly_exposed_rows() {
        let mut r = Rig::new(12, 6);
        for i in 0..30 {
            r.feed(&format!("row{i:02}\r\n"));
        }
        r.update();
        let mut fresh = Rig::new(12, 6);
        for i in 0..30 {
            fresh.feed(&format!("row{i:02}\r\n"));
        }

        // Scroll up 2 lines in scrollback (pure_scroll = true).
        r.term.scroll_display(Scroll::Delta(2));
        let u_up = r
            .snap
            .update_incremental(&mut r.term, &r.theme, 12, 6, true);
        assert!(!u_up.full);
        assert_eq!(u_up.scroll_delta, -2);
        assert_eq!(u_up.rows, 2);

        fresh.term.scroll_display(Scroll::Delta(2));
        fresh.update();
        for row in 0..6 {
            let a: String = r.snap.rows[row].cells.iter().map(|c| c.ch).collect();
            let b: String = fresh.snap.rows[row].cells.iter().map(|c| c.ch).collect();
            assert_eq!(a, b, "up row {row}");
        }

        // Scroll back down 1 line (pure_scroll = true).
        r.term.scroll_display(Scroll::Delta(-1));
        let u_down = r
            .snap
            .update_incremental(&mut r.term, &r.theme, 12, 6, true);
        assert!(!u_down.full);
        assert_eq!(u_down.scroll_delta, 1);
        assert_eq!(u_down.rows, 1);

        fresh.term.scroll_display(Scroll::Delta(-1));
        fresh.update();
        for row in 0..6 {
            let a: String = r.snap.rows[row].cells.iter().map(|c| c.ch).collect();
            let b: String = fresh.snap.rows[row].cells.iter().map(|c| c.ch).collect();
            assert_eq!(a, b, "down row {row}");
        }

        // TermDamage::Full from ED (pure_scroll = false) still refreshes all rows.
        r.term.scroll_display(Scroll::Bottom);
        r.update();
        r.feed("\x1b[2J");
        let u_clear = r
            .snap
            .update_incremental(&mut r.term, &r.theme, 12, 6, false);
        assert!(u_clear.full);
        assert_eq!(u_clear.rows, 6);
    }

    #[test]
    fn osc8_hyperlinks_are_extracted_deduplicated_and_capped() {
        let mut r = Rig::new(30, 4);
        r.feed("go \x1b]8;;https://example.com/a\x07link\x1b]8;;\x07 end");
        r.update();
        let row = &r.snap.rows[0];
        assert_eq!(row.hyperlink(2), None);
        for col in 3..=6 {
            assert_eq!(row.hyperlink(col), Some("https://example.com/a"));
        }
        assert_eq!(row.hyperlink(7), None);
        // Contiguous cells share a single interned URI entry in the row.
        assert_eq!(row.links.len(), 1);

        // Overlong URIs are safely dropped instead of bloating memory.
        let mut r2 = Rig::new(20, 2);
        let huge = format!(
            "https://example.com/{}",
            "x".repeat(MAX_LINK_URI_BYTES + 10)
        );
        r2.feed(&format!("\x1b]8;;{huge}\x07big\x1b]8;;\x07"));
        r2.update();
        assert_eq!(r2.snap.rows[0].hyperlink(0), None);
        assert!(r2.snap.rows[0].links.is_empty());
    }

    #[test]
    fn snapshot_tracks_wrapline_history_size_and_cursor_blinking() {
        let mut r = Rig::new(10, 3);
        r.feed("0123456789abc\r\n");
        r.update();
        assert!(r.snap.rows[0].wrapped, "row 0 soft-wrapped onto row 1");
        assert!(!r.snap.rows[1].wrapped, "row 1 ended with CR LF");
        assert_eq!(r.snap.history_size, 0);

        for i in 0..10 {
            r.feed(&format!("line{i}\r\n"));
        }
        r.update();
        assert!(r.snap.history_size > 0);

        // DECSCUSR 5 = blinking beam, DECSCUSR 6 = steady beam.
        r.feed("\x1b[5 q");
        r.update();
        let c = r.snap.cursor.expect("cursor");
        assert_eq!(c.shape, CursorShape::Beam);
        assert!(c.blinking);
        r.feed("\x1b[6 q");
        r.update();
        let c = r.snap.cursor.expect("cursor");
        assert_eq!(c.shape, CursorShape::Beam);
        assert!(!c.blinking);
    }

    #[test]
    fn snapshot_matches_byte_for_byte_after_scrollback_compaction() {
        let mut r = Rig::new(80, 6);
        for i in 0..50 {
            if i % 3 == 0 {
                r.feed("\r\n");
            } else if i % 3 == 1 {
                r.feed(&format!("\x1b[32mline {i:02}\x1b[0m\r\n"));
            } else {
                r.feed(&format!("plain {i:02}\x1b[41m \x1b[0m\r\n"));
            }
        }
        r.term.scroll_display(Scroll::Top);
        r.update();
        let rows_before: Vec<Vec<CellView>> =
            r.snap.rows.iter().map(|row| row.cells.clone()).collect();

        assert!(r.term.grid_mut().compact_scrollback() > 0);

        let mut after = Snapshot::default();
        after.update(&mut r.term, &r.theme, 80, 6);
        let rows_after: Vec<Vec<CellView>> =
            after.rows.iter().map(|row| row.cells.clone()).collect();
        assert_eq!(rows_after, rows_before);
    }
}
