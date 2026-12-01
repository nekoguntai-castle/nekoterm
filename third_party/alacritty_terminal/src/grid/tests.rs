//! Tests for the Grid.

use super::*;

use crate::term::cell::Cell;

impl GridCell for usize {
    fn default_cell() -> &'static Self {
        static DEFAULT: usize = 0;
        &DEFAULT
    }

    fn is_empty(&self) -> bool {
        *self == 0
    }

    fn reset(&mut self, template: &Self) {
        *self = *template;
    }

    fn flags(&self) -> &Flags {
        unimplemented!();
    }

    fn flags_mut(&mut self) -> &mut Flags {
        unimplemented!();
    }
}

// Scroll up moves lines upward.
#[test]
fn scroll_up() {
    let mut grid = Grid::<usize>::new(10, 1, 0);
    for i in 0..10 {
        grid[Line(i as i32)][Column(0)] = i;
    }

    grid.scroll_up::<usize>(&(Line(0)..Line(10)), 2);

    assert_eq!(grid[Line(0)][Column(0)], 2);
    assert_eq!(grid[Line(0)].occ, 1);
    assert_eq!(grid[Line(1)][Column(0)], 3);
    assert_eq!(grid[Line(1)].occ, 1);
    assert_eq!(grid[Line(2)][Column(0)], 4);
    assert_eq!(grid[Line(2)].occ, 1);
    assert_eq!(grid[Line(3)][Column(0)], 5);
    assert_eq!(grid[Line(3)].occ, 1);
    assert_eq!(grid[Line(4)][Column(0)], 6);
    assert_eq!(grid[Line(4)].occ, 1);
    assert_eq!(grid[Line(5)][Column(0)], 7);
    assert_eq!(grid[Line(5)].occ, 1);
    assert_eq!(grid[Line(6)][Column(0)], 8);
    assert_eq!(grid[Line(6)].occ, 1);
    assert_eq!(grid[Line(7)][Column(0)], 9);
    assert_eq!(grid[Line(7)].occ, 1);
    assert_eq!(grid[Line(8)][Column(0)], 0); // was 0.
    assert_eq!(grid[Line(8)].occ, 0);
    assert_eq!(grid[Line(9)][Column(0)], 0); // was 1.
    assert_eq!(grid[Line(9)].occ, 0);
}

// Scroll down moves lines downward.
#[test]
fn scroll_down() {
    let mut grid = Grid::<usize>::new(10, 1, 0);
    for i in 0..10 {
        grid[Line(i as i32)][Column(0)] = i;
    }

    grid.scroll_down::<usize>(&(Line(0)..Line(10)), 2);

    assert_eq!(grid[Line(0)][Column(0)], 0); // was 8.
    assert_eq!(grid[Line(0)].occ, 0);
    assert_eq!(grid[Line(1)][Column(0)], 0); // was 9.
    assert_eq!(grid[Line(1)].occ, 0);
    assert_eq!(grid[Line(2)][Column(0)], 0);
    assert_eq!(grid[Line(2)].occ, 1);
    assert_eq!(grid[Line(3)][Column(0)], 1);
    assert_eq!(grid[Line(3)].occ, 1);
    assert_eq!(grid[Line(4)][Column(0)], 2);
    assert_eq!(grid[Line(4)].occ, 1);
    assert_eq!(grid[Line(5)][Column(0)], 3);
    assert_eq!(grid[Line(5)].occ, 1);
    assert_eq!(grid[Line(6)][Column(0)], 4);
    assert_eq!(grid[Line(6)].occ, 1);
    assert_eq!(grid[Line(7)][Column(0)], 5);
    assert_eq!(grid[Line(7)].occ, 1);
    assert_eq!(grid[Line(8)][Column(0)], 6);
    assert_eq!(grid[Line(8)].occ, 1);
    assert_eq!(grid[Line(9)][Column(0)], 7);
    assert_eq!(grid[Line(9)].occ, 1);
}

#[test]
fn scroll_down_with_history() {
    let mut grid = Grid::<usize>::new(10, 1, 1);
    grid.increase_scroll_limit(1);
    for i in 0..10 {
        grid[Line(i as i32)][Column(0)] = i;
    }

    grid.scroll_down::<usize>(&(Line(0)..Line(10)), 2);

    assert_eq!(grid[Line(0)][Column(0)], 0); // was 8.
    assert_eq!(grid[Line(0)].occ, 0);
    assert_eq!(grid[Line(1)][Column(0)], 0); // was 9.
    assert_eq!(grid[Line(1)].occ, 0);
    assert_eq!(grid[Line(2)][Column(0)], 0);
    assert_eq!(grid[Line(2)].occ, 1);
    assert_eq!(grid[Line(3)][Column(0)], 1);
    assert_eq!(grid[Line(3)].occ, 1);
    assert_eq!(grid[Line(4)][Column(0)], 2);
    assert_eq!(grid[Line(4)].occ, 1);
    assert_eq!(grid[Line(5)][Column(0)], 3);
    assert_eq!(grid[Line(5)].occ, 1);
    assert_eq!(grid[Line(6)][Column(0)], 4);
    assert_eq!(grid[Line(6)].occ, 1);
    assert_eq!(grid[Line(7)][Column(0)], 5);
    assert_eq!(grid[Line(7)].occ, 1);
    assert_eq!(grid[Line(8)][Column(0)], 6);
    assert_eq!(grid[Line(8)].occ, 1);
    assert_eq!(grid[Line(9)][Column(0)], 7);
    assert_eq!(grid[Line(9)].occ, 1);
}

// Test that GridIterator works.
#[test]
fn test_iter() {
    let assert_indexed = |value: usize, indexed: Option<Indexed<&usize>>| {
        assert_eq!(Some(&value), indexed.map(|indexed| indexed.cell));
    };

    let mut grid = Grid::<usize>::new(5, 5, 0);
    for i in 0..5 {
        for j in 0..5 {
            grid[Line(i)][Column(j)] = i as usize * 5 + j;
        }
    }

    let mut iter = grid.iter_from(Point::new(Line(0), Column(0)));

    assert_eq!(None, iter.prev());
    assert_indexed(1, iter.next());
    assert_eq!(Column(1), iter.point().column);
    assert_eq!(0, iter.point().line);

    assert_indexed(2, iter.next());
    assert_indexed(3, iter.next());
    assert_indexed(4, iter.next());

    // Test line-wrapping.
    assert_indexed(5, iter.next());
    assert_eq!(Column(0), iter.point().column);
    assert_eq!(1, iter.point().line);

    assert_indexed(4, iter.prev());
    assert_eq!(Column(4), iter.point().column);
    assert_eq!(0, iter.point().line);

    // Make sure iter.cell() returns the current iterator position.
    assert_eq!(&4, iter.cell());

    // Test that iter ends at end of grid.
    let mut final_iter = grid.iter_from(Point { line: Line(4), column: Column(4) });
    assert_eq!(None, final_iter.next());
    assert_indexed(23, final_iter.prev());
}

#[test]
fn shrink_reflow() {
    let mut grid = Grid::<Cell>::new(1, 5, 2);
    grid[Line(0)][Column(0)] = cell('1');
    grid[Line(0)][Column(1)] = cell('2');
    grid[Line(0)][Column(2)] = cell('3');
    grid[Line(0)][Column(3)] = cell('4');
    grid[Line(0)][Column(4)] = cell('5');

    grid.resize(true, 1, 2);

    assert_eq!(grid.total_lines(), 3);

    assert_eq!(grid[Line(-2)].len(), 2);
    assert_eq!(grid[Line(-2)][Column(0)], cell('1'));
    assert_eq!(grid[Line(-2)][Column(1)], wrap_cell('2'));

    assert_eq!(grid[Line(-1)].len(), 2);
    assert_eq!(grid[Line(-1)][Column(0)], cell('3'));
    assert_eq!(grid[Line(-1)][Column(1)], wrap_cell('4'));

    assert_eq!(grid[Line(0)].len(), 2);
    assert_eq!(grid[Line(0)][Column(0)], cell('5'));
    assert_eq!(grid[Line(0)][Column(1)], Cell::default());
}

#[test]
fn shrink_reflow_twice() {
    let mut grid = Grid::<Cell>::new(1, 5, 2);
    grid[Line(0)][Column(0)] = cell('1');
    grid[Line(0)][Column(1)] = cell('2');
    grid[Line(0)][Column(2)] = cell('3');
    grid[Line(0)][Column(3)] = cell('4');
    grid[Line(0)][Column(4)] = cell('5');

    grid.resize(true, 1, 4);
    grid.resize(true, 1, 2);

    assert_eq!(grid.total_lines(), 3);

    assert_eq!(grid[Line(-2)].len(), 2);
    assert_eq!(grid[Line(-2)][Column(0)], cell('1'));
    assert_eq!(grid[Line(-2)][Column(1)], wrap_cell('2'));

    assert_eq!(grid[Line(-1)].len(), 2);
    assert_eq!(grid[Line(-1)][Column(0)], cell('3'));
    assert_eq!(grid[Line(-1)][Column(1)], wrap_cell('4'));

    assert_eq!(grid[Line(0)].len(), 2);
    assert_eq!(grid[Line(0)][Column(0)], cell('5'));
    assert_eq!(grid[Line(0)][Column(1)], Cell::default());
}

#[test]
fn shrink_reflow_empty_cell_inside_line() {
    let mut grid = Grid::<Cell>::new(1, 5, 3);
    grid[Line(0)][Column(0)] = cell('1');
    grid[Line(0)][Column(1)] = Cell::default();
    grid[Line(0)][Column(2)] = cell('3');
    grid[Line(0)][Column(3)] = cell('4');
    grid[Line(0)][Column(4)] = Cell::default();

    grid.resize(true, 1, 2);

    assert_eq!(grid.total_lines(), 2);

    assert_eq!(grid[Line(-1)].len(), 2);
    assert_eq!(grid[Line(-1)][Column(0)], cell('1'));
    assert_eq!(grid[Line(-1)][Column(1)], wrap_cell(' '));

    assert_eq!(grid[Line(0)].len(), 2);
    assert_eq!(grid[Line(0)][Column(0)], cell('3'));
    assert_eq!(grid[Line(0)][Column(1)], cell('4'));

    grid.resize(true, 1, 1);

    assert_eq!(grid.total_lines(), 4);

    assert_eq!(grid[Line(-3)].len(), 1);
    assert_eq!(grid[Line(-3)][Column(0)], wrap_cell('1'));

    assert_eq!(grid[Line(-2)].len(), 1);
    assert_eq!(grid[Line(-2)][Column(0)], wrap_cell(' '));

    assert_eq!(grid[Line(-1)].len(), 1);
    assert_eq!(grid[Line(-1)][Column(0)], wrap_cell('3'));

    assert_eq!(grid[Line(0)].len(), 1);
    assert_eq!(grid[Line(0)][Column(0)], cell('4'));
}

#[test]
fn grow_reflow() {
    let mut grid = Grid::<Cell>::new(2, 2, 0);
    grid[Line(0)][Column(0)] = cell('1');
    grid[Line(0)][Column(1)] = wrap_cell('2');
    grid[Line(1)][Column(0)] = cell('3');
    grid[Line(1)][Column(1)] = Cell::default();

    grid.resize(true, 2, 3);

    assert_eq!(grid.total_lines(), 2);

    assert_eq!(grid[Line(0)].len(), 3);
    assert_eq!(grid[Line(0)][Column(0)], cell('1'));
    assert_eq!(grid[Line(0)][Column(1)], cell('2'));
    assert_eq!(grid[Line(0)][Column(2)], cell('3'));

    // Make sure rest of grid is empty.
    assert_eq!(grid[Line(1)].len(), 3);
    assert_eq!(grid[Line(1)][Column(0)], Cell::default());
    assert_eq!(grid[Line(1)][Column(1)], Cell::default());
    assert_eq!(grid[Line(1)][Column(2)], Cell::default());
}

#[test]
fn grow_reflow_multiline() {
    let mut grid = Grid::<Cell>::new(3, 2, 0);
    grid[Line(0)][Column(0)] = cell('1');
    grid[Line(0)][Column(1)] = wrap_cell('2');
    grid[Line(1)][Column(0)] = cell('3');
    grid[Line(1)][Column(1)] = wrap_cell('4');
    grid[Line(2)][Column(0)] = cell('5');
    grid[Line(2)][Column(1)] = cell('6');

    grid.resize(true, 3, 6);

    assert_eq!(grid.total_lines(), 3);

    assert_eq!(grid[Line(0)].len(), 6);
    assert_eq!(grid[Line(0)][Column(0)], cell('1'));
    assert_eq!(grid[Line(0)][Column(1)], cell('2'));
    assert_eq!(grid[Line(0)][Column(2)], cell('3'));
    assert_eq!(grid[Line(0)][Column(3)], cell('4'));
    assert_eq!(grid[Line(0)][Column(4)], cell('5'));
    assert_eq!(grid[Line(0)][Column(5)], cell('6'));

    // Make sure rest of grid is empty.
    for r in (1..3).map(Line::from) {
        assert_eq!(grid[r].len(), 6);
        for c in 0..6 {
            assert_eq!(grid[r][Column(c)], Cell::default());
        }
    }
}

#[test]
fn grow_reflow_disabled() {
    let mut grid = Grid::<Cell>::new(2, 2, 0);
    grid[Line(0)][Column(0)] = cell('1');
    grid[Line(0)][Column(1)] = wrap_cell('2');
    grid[Line(1)][Column(0)] = cell('3');
    grid[Line(1)][Column(1)] = Cell::default();

    grid.resize(false, 2, 3);

    assert_eq!(grid.total_lines(), 2);

    assert_eq!(grid[Line(0)].len(), 3);
    assert_eq!(grid[Line(0)][Column(0)], cell('1'));
    assert_eq!(grid[Line(0)][Column(1)], wrap_cell('2'));
    assert_eq!(grid[Line(0)][Column(2)], Cell::default());

    assert_eq!(grid[Line(1)].len(), 3);
    assert_eq!(grid[Line(1)][Column(0)], cell('3'));
    assert_eq!(grid[Line(1)][Column(1)], Cell::default());
    assert_eq!(grid[Line(1)][Column(2)], Cell::default());
}

#[test]
fn shrink_reflow_disabled() {
    let mut grid = Grid::<Cell>::new(1, 5, 2);
    grid[Line(0)][Column(0)] = cell('1');
    grid[Line(0)][Column(1)] = cell('2');
    grid[Line(0)][Column(2)] = cell('3');
    grid[Line(0)][Column(3)] = cell('4');
    grid[Line(0)][Column(4)] = cell('5');

    grid.resize(false, 1, 2);

    assert_eq!(grid.total_lines(), 1);

    assert_eq!(grid[Line(0)].len(), 2);
    assert_eq!(grid[Line(0)][Column(0)], cell('1'));
    assert_eq!(grid[Line(0)][Column(1)], cell('2'));
}

#[test]
fn accurate_size_hint() {
    let grid = Grid::<Cell>::new(5, 5, 2);

    size_hint_matches_count(grid.iter_from(Point::new(Line(0), Column(0))));
    size_hint_matches_count(grid.iter_from(Point::new(Line(2), Column(3))));
    size_hint_matches_count(grid.iter_from(Point::new(Line(4), Column(4))));
    size_hint_matches_count(grid.iter_from(Point::new(Line(4), Column(2))));
    size_hint_matches_count(grid.iter_from(Point::new(Line(10), Column(10))));
    size_hint_matches_count(grid.iter_from(Point::new(Line(2), Column(10))));

    let mut iterator = grid.iter_from(Point::new(Line(3), Column(1)));
    iterator.next();
    iterator.next();
    size_hint_matches_count(iterator);

    size_hint_matches_count(grid.display_iter());
}

fn size_hint_matches_count<T>(iter: impl Iterator<Item = T>) {
    let iterator = iter.into_iter();
    let (lower, upper) = iterator.size_hint();
    let count = iterator.count();
    assert_eq!(lower, count);
    assert_eq!(upper, Some(count));
}

// https://github.com/rust-lang/rust-clippy/pull/6375
#[allow(clippy::all)]
fn cell(c: char) -> Cell {
    let mut cell = Cell::default();
    cell.c = c;
    cell
}

fn wrap_cell(c: char) -> Cell {
    let mut cell = cell(c);
    cell.flags.insert(Flags::WRAPLINE);
    cell
}

#[test]
fn row_size_matches_storage_swap_invariant() {
    assert_eq!(std::mem::size_of::<Row<Cell>>(), std::mem::size_of::<usize>() * 4);
}

#[test]
fn compact_blank_and_short_rows_reclaims_memory() {
    use crate::term::cell::{Hyperlink, LineLength};
    use crate::vte::ansi::{Color, NamedColor};

    // Blank 200-column row frees 100% of its cell buffer.
    let mut blank = Row::<Cell>::new(200);
    let freed_blank = blank.compact();
    assert_eq!(freed_blank, 200 * std::mem::size_of::<Cell>());
    assert_eq!(blank.len(), 0);
    assert_eq!(blank.line_length(), Column(0));
    assert_eq!(blank[Column(0)], Cell::default());
    assert_eq!(blank[Column(199)], Cell::default());
    assert_eq!(blank, Row::<Cell>::new(200));

    // Short 10-column row out of 200 columns frees >90% of its capacity.
    let mut short = Row::<Cell>::new(200);
    for c in 0..10 {
        short[Column(c)] = cell('x');
    }
    let uncompacted = short.clone();
    let before_bytes = short.capacity_bytes(std::mem::size_of::<Cell>());
    let freed_short = short.compact();
    let after_bytes = short.capacity_bytes(std::mem::size_of::<Cell>());
    assert!(freed_short > before_bytes * 9 / 10, "freed={freed_short}, before={before_bytes}");
    assert!(after_bytes <= before_bytes / 10, "after={after_bytes}, before={before_bytes}");
    assert_eq!(short.len(), 10);
    assert_eq!(short, uncompacted);
    assert_eq!(uncompacted, short);
    assert_eq!(short.line_length(), Column(10));
    assert_eq!(short[Column(9)], cell('x'));
    assert_eq!(short[Column(10)], Cell::default());
    assert_eq!(short[Column(199)], Cell::default());

    // Lossless preservation of BCE background, tab, SGR flags, WRAPLINE, LEADING_WIDE_CHAR_SPACER,
    // and CellExtra (hyperlink, underline color, zerowidth).
    let mut bce = Row::<Cell>::new(120);
    bce[Column(119)] = Cell::from(Color::Indexed(1));
    assert_eq!(bce.compact(), 0);
    assert_eq!(bce.len(), 120);

    let mut tab = Row::<Cell>::new(120);
    tab[Column(40)].c = '\t';
    let tab_orig = tab.clone();
    assert!(tab.compact() > 0);
    assert_eq!(tab.len(), 41);
    assert_eq!(tab, tab_orig);

    for flag in [Flags::BOLD, Flags::ITALIC, Flags::DIM, Flags::HIDDEN] {
        let mut flagged = Row::<Cell>::new(120);
        flagged[Column(30)].flags.insert(flag);
        let orig = flagged.clone();
        assert!(flagged.compact() > 0);
        assert_eq!(flagged.len(), 31);
        assert_eq!(flagged, orig);
        assert!(flagged[Column(30)].flags.contains(flag));
    }

    let mut wrapped = Row::<Cell>::new(120);
    wrapped[Column(119)].flags.insert(Flags::WRAPLINE);
    assert_eq!(wrapped.compact(), 0);
    assert_eq!(wrapped.len(), 120);

    let mut spacer = Row::<Cell>::new(120);
    spacer[Column(119)].flags.insert(Flags::LEADING_WIDE_CHAR_SPACER);
    assert_eq!(spacer.compact(), 0);
    assert_eq!(spacer.len(), 120);

    let mut linked = Row::<Cell>::new(120);
    linked[Column(25)].set_hyperlink(Some(Hyperlink::new(None::<&str>, "https://example.com".into())));
    let linked_orig = linked.clone();
    assert!(linked.compact() > 0);
    assert_eq!(linked.len(), 26);
    assert_eq!(linked, linked_orig);

    let mut ucolor = Row::<Cell>::new(120);
    ucolor[Column(25)].set_underline_color(Some(Color::Named(NamedColor::Red)));
    let ucolor_orig = ucolor.clone();
    assert!(ucolor.compact() > 0);
    assert_eq!(ucolor.len(), 26);
    assert_eq!(ucolor, ucolor_orig);

    let mut zw = Row::<Cell>::new(120);
    zw[Column(25)].push_zerowidth('\u{0301}');
    let zw_orig = zw.clone();
    assert!(zw.compact() > 0);
    assert_eq!(zw.len(), 26);
    assert_eq!(zw, zw_orig);
}

#[test]
fn compact_scrollback_saves_over_half_on_typical_output_and_preserves_grid() {
    use crate::vte::ansi::Color;

    let mut grid = Grid::<Cell>::new(24, 120, 2_000);
    let mut total_capacity_before = 0usize;
    let cell_size = std::mem::size_of::<Cell>();

    for i in 0..1_000 {
        grid.scroll_up::<Color>(&(Line(0)..Line(24)), 1);
        let fill = match i % 4 {
            0 => 0,
            1 => 20,
            2 => 45,
            _ => 80,
        };
        for c in 0..fill {
            grid[Line(23)][Column(c)] = cell(char::from(b'a' + ((i + c) % 26) as u8));
        }
    }
    // Push visible lines into history too so history has 1000 representative rows.
    for _ in 0..24 {
        grid.scroll_up::<Color>(&(Line(0)..Line(24)), 1);
    }

    for l in -(grid.history_size() as i32)..0 {
        total_capacity_before += grid[Line(l)].capacity_bytes(cell_size);
    }

    let expected_snapshot: Vec<Vec<Cell>> = (-(grid.history_size() as i32)..24)
        .map(|l| (0..120).map(|c| grid[Line(l)][Column(c)].clone()).collect())
        .collect();

    let freed = grid.compact_scrollback();

    let mut total_capacity_after = 0usize;
    for l in -(grid.history_size() as i32)..0 {
        total_capacity_after += grid[Line(l)].capacity_bytes(cell_size);
    }

    println!(
        "compaction measurement (1000 history rows @ 120 cols): before={total_capacity_before} B, after={total_capacity_after} B, freed={freed} B ({:.1}% row cell reduction)",
        (1.0 - total_capacity_after as f64 / total_capacity_before as f64) * 100.0
    );
    assert!(
        total_capacity_after * 2 <= total_capacity_before,
        "expected >50% reduction: before={total_capacity_before}, after={total_capacity_after}, freed={freed}"
    );
    assert!(freed >= total_capacity_before - total_capacity_after);

    // Every cell in history + visible matches 1:1 after compaction, and GridIterator works.
    let actual_snapshot: Vec<Vec<Cell>> = (-(grid.history_size() as i32)..24)
        .map(|l| (0..120).map(|c| grid[Line(l)][Column(c)].clone()).collect())
        .collect();
    assert_eq!(actual_snapshot, expected_snapshot);

    grid.scroll_display(Scroll::Top);
    let iterated: Vec<Cell> = grid.display_iter().map(|i| i.cell.clone()).collect();
    assert_eq!(iterated.len(), 24 * 120);
}

#[test]
fn compacted_rows_survive_scroll_wraparound_grow_lines_and_column_resize() {
    use crate::vte::ansi::Color;

    // 1. Ring-buffer wraparound (`scroll_up` recycling compacted history row into visible).
    let mut grid = Grid::<Cell>::new(4, 80, 10);
    for i in 0..10 {
        grid.scroll_up::<Color>(&(Line(0)..Line(4)), 1);
        if i % 2 == 0 {
            grid[Line(3)][Column(0)] = cell('A');
        }
    }
    grid.compact_scrollback();
    assert_eq!(grid[Line(-10)].len(), 0);
    assert_eq!(grid[Line(-6)].len(), 1);
    assert_eq!(grid[Line(-5)].len(), 0);
    // Scroll 10 more lines so compacted rows wrap into visible Line(3) and are mutated.
    for i in 0..10 {
        grid.scroll_up::<Color>(&(Line(0)..Line(4)), 1);
        assert_eq!(grid[Line(3)].len(), 80);
        grid[Line(3)][Column(79)] = cell(char::from(b'0' + i as u8));
    }

    // 2. Grid::grow_lines pulls compacted history rows back into visible viewport.
    grid.compact_scrollback();
    let history_before = grid.history_size();
    assert!(history_before >= 4);
    grid.resize::<Color>(true, 10, 80);
    for l in 0..10 {
        assert_eq!(grid[Line(l)].len(), 80);
        grid[Line(l)][Column(79)] = cell('Z');
    }

    // 3. WRAPLINE followed by compacted empty continuation row during grow_columns.
    let mut reflow_grid = Grid::<Cell>::new(2, 40, 10);
    reflow_grid[Line(0)][Column(0)] = cell('W');
    reflow_grid[Line(0)][Column(39)].flags.insert(Flags::WRAPLINE);
    // Line(1) is empty; scroll both into history and compact.
    reflow_grid.scroll_up::<Color>(&(Line(0)..Line(2)), 2);
    reflow_grid.compact_scrollback();
    assert_eq!(reflow_grid[Line(-2)].len(), 40);
    assert_eq!(reflow_grid[Line(-1)].len(), 0);
    // Grow columns (reflow=true) must not underflow on compacted empty continuation row.
    reflow_grid.resize::<Color>(true, 2, 80);
    assert_eq!(reflow_grid[Line(-1)][Column(0)], cell('W'));

    // 4. Shrink columns on compacted rows (both len == 0 and 0 < len < old_cols).
    let mut shrink_grid = Grid::<Cell>::new(2, 80, 10);
    shrink_grid[Line(0)][Column(0)] = cell('H');
    shrink_grid[Line(0)][Column(1)] = cell('i');
    shrink_grid.scroll_up::<Color>(&(Line(0)..Line(2)), 2);
    shrink_grid.compact_scrollback();
    assert_eq!(shrink_grid[Line(-2)].len(), 2);
    assert_eq!(shrink_grid[Line(-1)].len(), 0);
    shrink_grid.resize::<Color>(true, 2, 20);
    assert_eq!(shrink_grid[Line(-2)][Column(0)], cell('H'));
    assert_eq!(shrink_grid[Line(-2)][Column(1)], cell('i'));
    assert_eq!(shrink_grid[Line(0)].len(), 20);
    assert_eq!(shrink_grid[Line(1)].len(), 20);
}

#[test]
fn scroll_down_after_compaction_and_update_history_zero_reexpands_rows() {
    use crate::vte::ansi::Color;

    let cols = 80;
    let lines = 4;
    let mut grid = Grid::<Cell>::new(lines, cols, 20);
    for _ in 0..10 {
        grid.scroll_up::<Color>(&(Line(0)..Line(lines as i32)), 1);
    }
    grid.compact_scrollback();
    assert_eq!(grid[Line(-1)].len(), 0);

    // Lowering history limit to 0 keeps compacted rows in Storage's resize cache
    // (shrinkage <= MAX_CACHE_SIZE), which rotate_down pulls into visible Line(0..positions).
    grid.update_history(0);
    grid.scroll_down::<Color>(&(Line(0)..Line(lines as i32)), 2);

    assert_eq!(grid[Line(0)].len(), cols);
    assert_eq!(grid[Line(1)].len(), cols);
    grid[Line(0)][Column(cols - 1)] = cell('X');
    grid[Line(1)][Column(cols - 1)] = cell('Y');
    assert_eq!(grid[Line(0)][Column(cols - 1)], cell('X'));
    assert_eq!(grid[Line(1)][Column(cols - 1)], cell('Y'));
}
