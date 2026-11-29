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
use alacritty_terminal::vte::ansi::CursorShape;
use std::ops::RangeInclusive;

/// Zero-width characters kept per cell. A hostile stream can attach any number
/// to one cell; more than this is never useful.
const MAX_ZEROWIDTH_PER_CELL: usize = 8;

/// One row of the visible grid.
#[derive(Default, Clone)]
pub struct RowView {
    pub cells: Vec<CellView>,
    /// Zero-width characters of this row's cells (see [`CellView::zerowidth`]).
    pub zw: Vec<char>,
    /// Bumped each time the row is copied again from the emulator.
    pub generation: u64,
}

/// Where the cursor is and what it looks like, in viewport coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorView {
    pub row: usize,
    pub col: usize,
    /// 2 when the cursor sits on a wide character (leading cell and spacer), else 1.
    pub cols: usize,
    pub shape: CursorShape,
}

/// How much work the last [`Snapshot::update`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Refreshed {
    pub rows: usize,
    pub full: bool,
}

#[derive(Default)]
pub struct Snapshot {
    pub cols: usize,
    pub rows: Vec<RowView>,
    pub cursor: Option<CursorView>,
    pub selection: Option<SelectionRange>,
    pub display_offset: usize,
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

/// The renderer's view of one emulator cell. Pure: no selection, no cursor.
pub fn cell_view(
    cell: &Cell,
    theme: &Theme,
    colors: &alacritty_terminal::term::color::Colors,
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
    // is moved toward black or white. A hidden cell is left alone (it is meant to vanish).
    if theme.min_contrast > 1.0 && !flags.contains(Flags::HIDDEN) {
        fg = crate::readable::ensure(fg, bg, theme.min_contrast);
    }
    if flags.contains(Flags::HIDDEN) {
        fg = bg;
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

impl Snapshot {
    /// Refresh from the emulator. `cols` x `rows` is the size the view shows
    /// (normally the emulator's own). Copies only damaged rows when it can.
    pub fn update<T: EventListener>(
        &mut self,
        term: &mut Term<T>,
        theme: &Theme,
        cols: usize,
        rows: usize,
    ) -> Refreshed {
        let mut dirty = vec![false; rows];
        let offset = term.grid().display_offset();
        let mut full =
            self.rows.len() != rows || self.cols != cols || offset != 0 || self.display_offset != 0;
        match term.damage() {
            TermDamage::Full => full = true,
            TermDamage::Partial(it) => {
                for d in it {
                    if let Some(f) = dirty.get_mut(d.line) {
                        *f = true;
                    }
                }
            }
        }
        term.reset_damage();

        if full {
            self.rows.resize_with(rows, RowView::default);
            self.rows.truncate(rows);
            dirty.iter_mut().for_each(|d| *d = true);
        }
        self.cols = cols;
        self.display_offset = offset;

        let content = term.renderable_content();
        let colors = content.colors;
        let blank_cell = blank(theme);
        let mut refreshed = 0;
        for (r, row_dirty) in dirty.iter().enumerate() {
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
            let n = cols.min(term.grid().columns());
            for c in 0..n {
                let cell = &src[Column(c)];
                let mut v = cell_view(cell, theme, colors);
                if let Some(zw) = cell.zerowidth().filter(|z| !z.is_empty()) {
                    v.zw_start = row.zw.len() as u32;
                    let take = zw.len().min(MAX_ZEROWIDTH_PER_CELL);
                    v.zw_len = take as u8;
                    row.zw.extend_from_slice(&zw[..take]);
                }
                row.cells.push(v);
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
            });
        }
        Refreshed {
            rows: refreshed,
            full,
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
}
