//! Turns one row of terminal cells into the few draw operations needed to
//! paint it: background spans (adjacent cells with the same colour merged) and
//! text segments (adjacent cells with the same style merged into one shaped
//! run). Pure data in, pure data out, so it is unit-tested without a window.

use alacritty_terminal::vte::ansi::Rgb;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Underline {
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

/// Everything that affects how a glyph looks except the background.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextStyle {
    pub fg: Rgb,
    pub bold: bool,
    pub italic: bool,
    pub underline: Underline,
    pub underline_color: Option<Rgb>,
    pub strike: bool,
}

/// One grid cell as the renderer sees it, after colours were resolved and
/// inverse / selection / cursor were applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CellView {
    pub ch: char,
    /// Columns occupied: 1, 2 for a wide character, 0 for the spacer cell that
    /// follows a wide character.
    pub width: u8,
    pub style: TextStyle,
    pub bg: Rgb,
    /// Zero-width characters attached to this cell (combining marks, ZWJ,
    /// variation selectors): `zw_len` chars starting at `zw_start` in the row's pool.
    pub zw_start: u32,
    pub zw_len: u8,
    /// 1-based index into `RowView::links` when this cell carries an OSC 8 hyperlink; 0 = none.
    pub link: u16,
}

impl CellView {
    /// A cell without attached zero-width characters.
    pub fn new(ch: char, width: u8, style: TextStyle, bg: Rgb) -> CellView {
        CellView {
            ch,
            width,
            style,
            bg,
            zw_start: 0,
            zw_len: 0,
            link: 0,
        }
    }

    /// The zero-width characters of this cell out of the row's pool.
    pub fn zerowidth<'a>(&self, pool: &'a [char]) -> &'a [char] {
        let start = self.zw_start as usize;
        pool.get(start..start + usize::from(self.zw_len))
            .unwrap_or(&[])
    }
}

const ZWJ: char = '\u{200d}';

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BgSpan {
    pub col: usize,
    pub cols: usize,
    pub color: Rgb,
}

/// A run of glyphs sharing a style and a per-glyph width.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub col: usize,
    /// Columns per glyph (1 or 2).
    pub glyph_cols: u8,
    pub text: String,
    pub style: TextStyle,
    /// The text contains zero-width characters (or a ZWJ sequence spanning cells):
    /// shape it with natural glyph positions instead of one fixed advance per
    /// glyph, which would push the marks into columns of their own.
    pub natural: bool,
}

/// Merge adjacent cells with the same non-default background.
pub fn bg_spans(row: &[CellView], default_bg: Rgb) -> Vec<BgSpan> {
    let mut out: Vec<BgSpan> = Vec::new();
    for (col, cell) in row.iter().enumerate() {
        if cell.bg == default_bg {
            continue;
        }
        match out.last_mut() {
            Some(last) if last.col + last.cols == col && last.color == cell.bg => last.cols += 1,
            _ => out.push(BgSpan {
                col,
                cols: 1,
                color: cell.bg,
            }),
        }
    }
    out
}

fn is_blank(c: &CellView) -> bool {
    matches!(c.ch, ' ' | '\0')
        && c.zw_len == 0
        && c.style.underline == Underline::None
        && !c.style.strike
}

/// Merge adjacent cells with the same style into segments. Blank cells never
/// start or end a segment but may sit inside one, so "a b" in one colour is one
/// segment; wide and narrow glyphs never share a segment because the shaper
/// positions every glyph of a segment at a fixed advance, and ASCII vs non-ASCII
/// cells stay separate so programming ligatures on ASCII never mix with
/// grid-locked non-ASCII glyphs (such as box-drawing borders). A cell that
/// carries zero-width characters is a segment of its own, shaped naturally;
/// when such a cell ends in a ZWJ the following cells join it (emoji ZWJ
/// sequences). `pool` holds the zero-width characters the cells refer to.
pub fn text_segments(row: &[CellView], pool: &[char]) -> Vec<Segment> {
    let mut out: Vec<Segment> = Vec::new();
    let mut cur: Option<Segment> = None;
    let mut cur_ascii = false;
    let mut pending_blanks = 0usize;
    // A sequence being extended because the previous cell ended in a ZWJ.
    let mut zwj_open = false;
    for (col, cell) in row.iter().enumerate() {
        if cell.width == 0 {
            continue;
        }
        if zwj_open {
            if !is_blank(cell) && out.last().is_some_and(|s| s.style == cell.style) {
                if let Some(s) = out.last_mut() {
                    s.text.push(cell.ch);
                    s.text.extend(cell.zerowidth(pool));
                    zwj_open = cell.zerowidth(pool).last() == Some(&ZWJ);
                }
                continue;
            }
            zwj_open = false;
        }
        if cell.zw_len > 0 {
            if let Some(s) = cur.take() {
                out.push(s);
            }
            pending_blanks = 0;
            let zw = cell.zerowidth(pool);
            let mut text = String::new();
            text.push(cell.ch);
            text.extend(zw);
            out.push(Segment {
                col,
                glyph_cols: cell.width,
                text,
                style: cell.style,
                natural: true,
            });
            zwj_open = zw.last() == Some(&ZWJ);
            continue;
        }
        if is_blank(cell) {
            if cell.width == 1 && cur.as_ref().is_some_and(|s| s.glyph_cols == 1) {
                pending_blanks += 1;
            } else if let Some(s) = cur.take() {
                out.push(s);
                pending_blanks = 0;
            }
            continue;
        }
        let cell_ascii = cell.ch.is_ascii();
        let joins = cur.as_ref().is_some_and(|s| {
            s.style == cell.style && s.glyph_cols == cell.width && cur_ascii == cell_ascii
        });
        if joins {
            if let Some(s) = cur.as_mut() {
                for _ in 0..pending_blanks {
                    s.text.push(' ');
                }
                s.text.push(cell.ch);
            }
        } else {
            if let Some(s) = cur.take() {
                out.push(s);
            }
            cur_ascii = cell_ascii;
            cur = Some(Segment {
                col,
                glyph_cols: cell.width,
                text: cell.ch.to_string(),
                style: cell.style,
                natural: false,
            });
        }
        pending_blanks = 0;
    }
    out.extend(cur);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const FG: Rgb = Rgb {
        r: 200,
        g: 200,
        b: 200,
    };
    const RED: Rgb = Rgb { r: 200, g: 0, b: 0 };
    const BG: Rgb = Rgb { r: 0, g: 0, b: 0 };
    const BLUE: Rgb = Rgb { r: 0, g: 0, b: 200 };

    fn style(fg: Rgb) -> TextStyle {
        TextStyle {
            fg,
            bold: false,
            italic: false,
            underline: Underline::None,
            underline_color: None,
            strike: false,
        }
    }

    fn cell(ch: char, s: TextStyle) -> CellView {
        CellView::new(ch, 1, s, BG)
    }

    fn row(text: &str, s: TextStyle) -> Vec<CellView> {
        text.chars().map(|c| cell(c, s)).collect()
    }

    #[test]
    fn same_style_is_one_segment() {
        let segs = text_segments(&row("hello", style(FG)), &[]);
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].text, "hello");
        assert_eq!(segs[0].col, 0);
    }

    #[test]
    fn style_change_splits() {
        let mut r = row("ab", style(FG));
        r.extend(row("cd", style(RED)));
        let mut bold = style(RED);
        bold.bold = true;
        r.extend(row("ef", bold));
        let segs = text_segments(&r, &[]);
        assert_eq!(segs.len(), 3);
        assert_eq!((segs[1].col, segs[1].text.as_str()), (2, "cd"));
        assert_eq!((segs[2].col, segs[2].text.as_str()), (4, "ef"));
    }

    #[test]
    fn interior_blanks_join_trailing_and_leading_are_trimmed() {
        let segs = text_segments(&row("  a  b  ", style(FG)), &[]);
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].col, 2);
        assert_eq!(segs[0].text, "a  b");
    }

    #[test]
    fn blank_with_other_colour_does_not_split() {
        let mut r = row("a", style(FG));
        r.push(cell(' ', style(RED)));
        r.extend(row("b", style(FG)));
        let segs = text_segments(&r, &[]);
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].text, "a b");
    }

    #[test]
    fn underlined_blank_is_text() {
        let mut u = style(FG);
        u.underline = Underline::Single;
        let segs = text_segments(&row("   ", u), &[]);
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].text, "   ");
    }

    #[test]
    fn wide_chars_get_their_own_segment_and_spacers_are_skipped() {
        let s = style(FG);
        let mut r = row("ab", s);
        r.push(CellView::new('日', 2, s, BG));
        r.push(CellView::new(' ', 0, s, BG));
        r.push(CellView::new('本', 2, s, BG));
        r.push(CellView::new(' ', 0, s, BG));
        r.extend(row("cd", s));
        let segs = text_segments(&r, &[]);
        assert_eq!(segs.len(), 3);
        assert_eq!(
            (segs[0].col, segs[0].glyph_cols, segs[0].text.as_str()),
            (0, 1, "ab")
        );
        assert_eq!(
            (segs[1].col, segs[1].glyph_cols, segs[1].text.as_str()),
            (2, 2, "日本")
        );
        assert_eq!(
            (segs[2].col, segs[2].glyph_cols, segs[2].text.as_str()),
            (6, 1, "cd")
        );
    }

    #[test]
    fn a_combining_mark_stays_with_its_base_and_is_shaped_naturally() {
        let s = style(FG);
        let mut r = row("ab", s);
        let mut e = CellView::new('e', 1, s, BG);
        e.zw_start = 0;
        e.zw_len = 1; // U+0301 combining acute
        r.push(e);
        r.extend(row("cd", s));
        let segs = text_segments(&r, &['\u{301}']);
        assert_eq!(segs.len(), 3, "{segs:?}");
        assert_eq!(segs[0].text, "ab");
        assert_eq!(
            (segs[1].col, segs[1].text.as_str(), segs[1].natural),
            (2, "e\u{301}", true)
        );
        assert_eq!(
            (segs[2].col, segs[2].text.as_str(), segs[2].natural),
            (3, "cd", false)
        );
    }

    #[test]
    fn a_zwj_sequence_spans_its_cells_in_one_segment() {
        let s = style(FG);
        // woman ZWJ woman: the first emoji carries the ZWJ, the second is a cell of its own.
        let mut r = vec![
            CellView::new('\u{1f469}', 2, s, BG),
            CellView::new(' ', 0, s, BG),
            CellView::new('\u{1f469}', 2, s, BG),
            CellView::new(' ', 0, s, BG),
        ];
        r[0].zw_len = 1;
        r.extend(row("x", s));
        let segs = text_segments(&r, &['\u{200d}']);
        assert_eq!(segs.len(), 2, "{segs:?}");
        assert_eq!(segs[0].text, "\u{1f469}\u{200d}\u{1f469}");
        assert!(segs[0].natural);
        assert_eq!((segs[1].col, segs[1].text.as_str()), (4, "x"));
    }

    #[test]
    fn a_blank_with_a_combining_mark_is_not_dropped() {
        let s = style(FG);
        let mut c = CellView::new(' ', 1, s, BG);
        c.zw_len = 1;
        let segs = text_segments(&[c], &['\u{301}']);
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].text, " \u{301}");
    }

    #[test]
    fn full_row_is_few_segments() {
        // 200 columns alternating between two colours every 20 cells: 10 segments, not 200.
        let mut r = Vec::new();
        for i in 0..10 {
            r.extend(row(
                &"x".repeat(20),
                style(if i % 2 == 0 { FG } else { RED }),
            ));
        }
        assert_eq!(text_segments(&r, &[]).len(), 10);
    }

    #[test]
    fn backgrounds_merge_and_skip_default() {
        let s = style(FG);
        let mut r = vec![cell('a', s)];
        for _ in 0..3 {
            r.push(CellView::new(' ', 1, s, BLUE));
        }
        r.push(CellView::new(' ', 1, s, RED));
        r.push(cell('b', s));
        let spans = bg_spans(&r, BG);
        assert_eq!(
            spans,
            vec![
                BgSpan {
                    col: 1,
                    cols: 3,
                    color: BLUE
                },
                BgSpan {
                    col: 4,
                    cols: 1,
                    color: RED
                }
            ]
        );
    }

    #[test]
    fn background_gap_does_not_merge() {
        let s = style(FG);
        let r = vec![
            CellView::new(' ', 1, s, BLUE),
            cell(' ', s),
            CellView::new(' ', 1, s, BLUE),
        ];
        assert_eq!(bg_spans(&r, BG).len(), 2);
    }

    #[test]
    fn ascii_and_non_ascii_split_at_segment_boundaries() {
        let s = style(FG);
        let segs = text_segments(&row("│ a != b │", s), &[]);
        assert_eq!(segs.len(), 3, "{segs:?}");
        assert_eq!((segs[0].col, segs[0].text.as_str()), (0, "│"));
        assert_eq!((segs[1].col, segs[1].text.as_str()), (2, "a != b"));
        assert_eq!((segs[2].col, segs[2].text.as_str()), (9, "│"));

        // Non-ASCII borders separated only by spaces stay in one non-ASCII segment.
        let box_segs = text_segments(&row("│   │", s), &[]);
        assert_eq!(box_segs.len(), 1);
        assert_eq!((box_segs[0].col, box_segs[0].text.as_str()), (0, "│   │"));
    }

    #[test]
    fn zwj_open_resets_on_blank_and_style_change() {
        let s1 = style(FG);
        let s2 = style(RED);
        let pool = [ZWJ];
        let zwj_cell = |ch: char, st: TextStyle| CellView {
            ch,
            width: 2,
            style: st,
            bg: BG,
            zw_start: 0,
            zw_len: 1,
            link: 0,
        };

        // 1. Trailing ZWJ followed by blank then ASCII text must not swallow the blank or text.
        let r1 = vec![
            zwj_cell('\u{1f468}', s1),
            CellView::new('\0', 0, s1, BG),
            cell(' ', s1),
            cell('x', s1),
        ];
        let segs1 = text_segments(&r1, &pool);
        assert_eq!(segs1.len(), 2, "{segs1:?}");
        assert_eq!(segs1[0].text, "\u{1f468}\u{200d}");
        assert_eq!((segs1[1].col, segs1[1].text.as_str()), (3, "x"));

        // 2. Trailing ZWJ followed by a different-style cell must not absorb it into s1's segment.
        let r2 = vec![
            zwj_cell('\u{1f468}', s1),
            CellView::new('\0', 0, s1, BG),
            cell('y', s2),
        ];
        let segs2 = text_segments(&r2, &pool);
        assert_eq!(segs2.len(), 2, "{segs2:?}");
        assert_eq!(segs2[0].text, "\u{1f468}\u{200d}");
        assert_eq!(segs2[0].style, s1);
        assert_eq!((segs2[1].col, segs2[1].text.as_str()), (2, "y"));
        assert_eq!(segs2[1].style, s2);

        // 3. Same-style non-blank ZWJ continuation still joins cleanly.
        let r3 = vec![
            zwj_cell('\u{1f468}', s1),
            CellView::new('\0', 0, s1, BG),
            CellView::new('\u{1f469}', 2, s1, BG),
            CellView::new('\0', 0, s1, BG),
        ];
        let segs3 = text_segments(&r3, &pool);
        assert_eq!(segs3.len(), 1, "{segs3:?}");
        assert_eq!(segs3[0].text, "\u{1f468}\u{200d}\u{1f469}");
    }
}
