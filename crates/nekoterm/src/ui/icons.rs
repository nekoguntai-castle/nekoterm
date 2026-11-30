//! Small line icons drawn with paths (like the magnifier of the settings search), so they look the
//! same on every system: a font glyph may fall back to a colour emoji or read as another
//! platform's key. An icon is a list of line segments in a 16 x 16 box; the geometry is plain data
//! so a test can check it.

use gpui::{Canvas, Hsla, PathBuilder, Styled, canvas, point, px};

/// Side of the box every icon is drawn in, in pixels.
pub const SIZE: f32 = 16.0;

type Seg = ((f32, f32), (f32, f32));

/// A keyboard: the outline, two rows of keys and a space bar.
pub const KEYBOARD: &[Seg] = &[
    // outline
    ((1.0, 3.5), (15.0, 3.5)),
    ((15.0, 3.5), (15.0, 12.5)),
    ((15.0, 12.5), (1.0, 12.5)),
    ((1.0, 12.5), (1.0, 3.5)),
    // top row of keys
    ((3.5, 6.0), (4.5, 6.0)),
    ((6.5, 6.0), (7.5, 6.0)),
    ((9.5, 6.0), (10.5, 6.0)),
    ((12.0, 6.0), (13.0, 6.0)),
    // second row
    ((3.5, 8.5), (4.5, 8.5)),
    ((6.5, 8.5), (7.5, 8.5)),
    ((9.5, 8.5), (10.5, 8.5)),
    ((12.0, 8.5), (13.0, 8.5)),
    // space bar
    ((4.5, 10.8), (11.5, 10.8)),
];

/// The command palette: a window with a field on top and two rows of commands under it.
pub const PALETTE: &[Seg] = &[
    // outline
    ((1.5, 2.5), (14.5, 2.5)),
    ((14.5, 2.5), (14.5, 13.5)),
    ((14.5, 13.5), (1.5, 13.5)),
    ((1.5, 13.5), (1.5, 2.5)),
    // the field's underline
    ((1.5, 6.0), (14.5, 6.0)),
    // commands
    ((4.0, 8.5), (11.0, 8.5)),
    ((4.0, 11.0), (9.0, 11.0)),
];

/// Settings: a gear (a ring with eight teeth and a hub). Drawn, not the U+2699 character, which
/// Windows shows as a grey colour emoji whatever the text colour: it had too little contrast on
/// the light theme (rc.4 on-screen follow-up).
pub const GEAR: &[Seg] = &[
    // ring
    ((12.2, 9.8), (9.8, 12.2)),
    ((9.8, 12.2), (6.2, 12.2)),
    ((6.2, 12.2), (3.8, 9.8)),
    ((3.8, 9.8), (3.8, 6.2)),
    ((3.8, 6.2), (6.2, 3.8)),
    ((6.2, 3.8), (9.8, 3.8)),
    ((9.8, 3.8), (12.2, 6.2)),
    ((12.2, 6.2), (12.2, 9.8)),
    // teeth
    ((12.2, 8.0), (15.0, 8.0)),
    ((11.0, 11.0), (12.9, 12.9)),
    ((8.0, 12.2), (8.0, 15.0)),
    ((5.0, 11.0), (3.1, 12.9)),
    ((3.8, 8.0), (1.0, 8.0)),
    ((5.0, 5.0), (3.1, 3.1)),
    ((8.0, 3.8), (8.0, 1.0)),
    ((11.0, 5.0), (12.9, 3.1)),
    // hub
    ((9.8, 8.0), (8.9, 9.6)),
    ((8.9, 9.6), (7.1, 9.6)),
    ((7.1, 9.6), (6.2, 8.0)),
    ((6.2, 8.0), (7.1, 6.4)),
    ((7.1, 6.4), (8.9, 6.4)),
    ((8.9, 6.4), (9.8, 8.0)),
];

/// An icon of `segs` in `color`, 16 x 16 pixels.
pub fn icon(segs: &'static [Seg], color: Hsla) -> Canvas<()> {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let o = bounds.origin;
            for ((x0, y0), (x1, y1)) in segs {
                let mut b = PathBuilder::stroke(px(1.4));
                b.move_to(point(o.x + px(*x0), o.y + px(*y0)));
                b.line_to(point(o.x + px(*x1), o.y + px(*y1)));
                if let Ok(path) = b.build() {
                    window.paint_path(path, color);
                }
            }
        },
    )
    .w(px(SIZE))
    .h(px(SIZE))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_segment_is_inside_the_box_and_not_a_point() {
        for (name, segs) in [("keyboard", KEYBOARD), ("palette", PALETTE), ("gear", GEAR)] {
            assert!(!segs.is_empty());
            for ((x0, y0), (x1, y1)) in segs {
                for v in [x0, y0, x1, y1] {
                    assert!((0.0..=SIZE).contains(v), "{name}: {v}");
                }
                assert!(x0 != x1 || y0 != y1, "{name}: a point");
            }
        }
    }
}
