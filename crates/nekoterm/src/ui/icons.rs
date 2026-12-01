//! Small line icons drawn with paths (like the magnifier of the settings search), so they look the
//! same on every system: a font glyph may fall back to a colour emoji or read as another
//! platform's key. An icon is a list of line segments in a 16 x 16 box; the geometry is plain data
//! so a test can check it.

use gpui::{Canvas, Hsla, PathBuilder, Styled, canvas, point, px};

/// Side of the box every icon is drawn in, in pixels.
pub const SIZE: f32 = 16.0;

pub type Seg = ((f32, f32), (f32, f32));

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

/// Up one folder: an arrow pointing up.
pub const UP: &[Seg] = &[
    ((8.0, 13.0), (8.0, 3.0)),
    ((8.0, 3.0), (4.0, 7.0)),
    ((8.0, 3.0), (12.0, 7.0)),
];

/// Read again: an open circle (eight chords) with an arrow head at its open end.
pub const REFRESH: &[Seg] = &[
    ((12.6, 5.5), (13.0, 8.0)),
    ((13.0, 8.0), (11.5, 11.5)),
    ((11.5, 11.5), (8.0, 13.0)),
    ((8.0, 13.0), (4.5, 11.5)),
    ((4.5, 11.5), (3.0, 8.0)),
    ((3.0, 8.0), (4.5, 4.5)),
    ((4.5, 4.5), (8.0, 3.0)),
    ((8.0, 3.0), (10.5, 3.6)),
    // the head
    ((12.6, 5.5), (12.8, 2.2)),
    ((12.6, 5.5), (9.4, 5.2)),
];

/// The home folder: a house.
pub const HOME: &[Seg] = &[
    ((2.0, 8.0), (8.0, 2.5)),
    ((8.0, 2.5), (14.0, 8.0)),
    ((3.5, 7.0), (3.5, 13.5)),
    ((3.5, 13.5), (12.5, 13.5)),
    ((12.5, 13.5), (12.5, 7.0)),
    ((6.5, 13.5), (6.5, 9.5)),
    ((6.5, 9.5), (9.5, 9.5)),
    ((9.5, 9.5), (9.5, 13.5)),
];

/// Upload: an arrow up out of a tray.
pub const UPLOAD: &[Seg] = &[
    ((8.0, 10.5), (8.0, 2.0)),
    ((8.0, 2.0), (4.5, 5.5)),
    ((8.0, 2.0), (11.5, 5.5)),
    ((2.5, 10.0), (2.5, 14.0)),
    ((2.5, 14.0), (13.5, 14.0)),
    ((13.5, 14.0), (13.5, 10.0)),
];

/// Download: an arrow down into a tray.
pub const DOWNLOAD: &[Seg] = &[
    ((8.0, 2.0), (8.0, 10.5)),
    ((8.0, 10.5), (4.5, 7.0)),
    ((8.0, 10.5), (11.5, 7.0)),
    ((2.5, 10.0), (2.5, 14.0)),
    ((2.5, 14.0), (13.5, 14.0)),
    ((13.5, 14.0), (13.5, 10.0)),
];

/// New folder: a folder with a plus.
pub const NEW_FOLDER: &[Seg] = &[
    ((1.5, 3.5), (6.0, 3.5)),
    ((6.0, 3.5), (7.5, 5.0)),
    ((7.5, 5.0), (14.5, 5.0)),
    ((14.5, 5.0), (14.5, 13.5)),
    ((14.5, 13.5), (1.5, 13.5)),
    ((1.5, 13.5), (1.5, 3.5)),
    ((8.0, 7.0), (8.0, 11.5)),
    ((5.75, 9.25), (10.25, 9.25)),
];

/// The terminal bell (the activity mark of a tab whose program rang it): a dome, its rim, the
/// clapper under it and the loop on top.
pub const BELL: &[Seg] = &[
    ((4.0, 11.0), (4.0, 7.5)),
    ((4.0, 7.5), (5.2, 4.6)),
    ((5.2, 4.6), (8.0, 3.2)),
    ((8.0, 3.2), (10.8, 4.6)),
    ((10.8, 4.6), (12.0, 7.5)),
    ((12.0, 7.5), (12.0, 11.0)),
    ((2.5, 11.5), (13.5, 11.5)),
    ((6.8, 13.8), (9.2, 13.8)),
    ((8.0, 3.2), (8.0, 1.6)),
];

/// More commands: three dots.
pub const MORE: &[Seg] = &[
    ((3.0, 8.0), (4.4, 8.0)),
    ((7.3, 8.0), (8.7, 8.0)),
    ((11.6, 8.0), (13.0, 8.0)),
];

/// New window: a window outline with a title bar and a plus inside.
pub const NEW_WINDOW: &[Seg] = &[
    ((1.5, 2.5), (14.5, 2.5)),
    ((14.5, 2.5), (14.5, 13.5)),
    ((14.5, 13.5), (1.5, 13.5)),
    ((1.5, 13.5), (1.5, 2.5)),
    ((1.5, 5.5), (14.5, 5.5)),
    ((8.0, 7.2), (8.0, 11.8)),
    ((5.7, 9.5), (10.3, 9.5)),
];

/// Zoom / expand pane: outward corners.
pub const PANE_ZOOM: &[Seg] = &[
    ((2.5, 6.0), (2.5, 2.5)),
    ((2.5, 2.5), (6.0, 2.5)),
    ((10.0, 2.5), (13.5, 2.5)),
    ((13.5, 2.5), (13.5, 6.0)),
    ((2.5, 10.0), (2.5, 13.5)),
    ((2.5, 13.5), (6.0, 13.5)),
    ((10.0, 13.5), (13.5, 13.5)),
    ((13.5, 13.5), (13.5, 10.0)),
];

/// Close pane: small X.
pub const PANE_CLOSE: &[Seg] = &[((3.5, 3.5), (12.5, 12.5)), ((12.5, 3.5), (3.5, 12.5))];
/// An icon of `segs` in `color`, 16 x 16 pixels.
pub fn icon(segs: &'static [Seg], color: Hsla) -> Canvas<()> {
    icon_sized(segs, color, SIZE)
}

/// An icon of `segs` in `color`, scaled to `size` x `size` pixels.
pub fn icon_sized(segs: &'static [Seg], color: Hsla, size: f32) -> Canvas<()> {
    let scale = size / SIZE;
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let o = bounds.origin;
            for ((x0, y0), (x1, y1)) in segs {
                let mut b = PathBuilder::stroke(px(1.3));
                b.move_to(point(o.x + px(*x0 * scale), o.y + px(*y0 * scale)));
                b.line_to(point(o.x + px(*x1 * scale), o.y + px(*y1 * scale)));
                if let Ok(path) = b.build() {
                    window.paint_path(path, color);
                }
            }
        },
    )
    .w(px(size))
    .h(px(size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_segment_is_inside_the_box_and_not_a_point() {
        for (name, segs) in [
            ("keyboard", KEYBOARD),
            ("palette", PALETTE),
            ("up", UP),
            ("refresh", REFRESH),
            ("home", HOME),
            ("upload", UPLOAD),
            ("download", DOWNLOAD),
            ("new folder", NEW_FOLDER),
            ("more", MORE),
            ("new window", NEW_WINDOW),
            ("pane zoom", PANE_ZOOM),
            ("pane close", PANE_CLOSE),
            ("gear", GEAR),
            ("bell", BELL),
        ] {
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
