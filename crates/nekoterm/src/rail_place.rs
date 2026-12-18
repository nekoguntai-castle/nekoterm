//! Where the toolbar is (step 4 of the movable toolbar and panel views), as plain data.
//!
//! The toolbar is the strip of view icons (Bookmarks, Files for This computer, Server and
//! History, Recent, Quick commands; called the rail in the code). It is attached to an edge of
//! the terminal window ([`Place::Attached`], the left one by default, which is the look it always had) or floats in a
//! small window of its own ([`Place::Floating`]). It runs along its edge: vertical on the left and
//! right, horizontal on the top and bottom, horizontal when floating ([`Place::orientation`]).
//!
//! There is one toolbar for the app: the place is one app-wide setting (`ui.rail_place`), and every
//! terminal window draws an attached toolbar on that edge (each acts on the app-wide views, which
//! already follow the terminal window used last). A floating toolbar is one window for the app.
//!
//! Its buttons are icons only unless `ui.rail_labels` is on: then each icon has its name under it
//! (vertical) or beside it (horizontal), and the toolbar's size counts them ([`thickness`],
//! [`length`]).
//!
//! Its grip, dragged and let go: near an edge of a terminal window it attaches there ([`snap`]);
//! anywhere else it floats. Everything here is decided from facts the caller gathers.

use crate::view_window::Rect;

/// Settings keys (in the store's `extra`).
pub mod keys {
    /// Where the toolbar is: "left", "right", "top", "bottom" or "floating" (anything else, or
    /// no value: the left edge).
    pub const PLACE: &str = "ui.rail_place";
    /// Show each button's name with its icon (a plain bool, off by default).
    pub const LABELS: &str = "ui.rail_labels";
    /// Where the floating toolbar's window was last ("x,y"). Written on its own when the window
    /// moves or closes; only read when it opens.
    pub const WINDOW_BOUNDS: &str = "ui.rail_window_bounds";
}

/// An edge of a terminal window the toolbar can be attached to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash)]
pub enum Edge {
    #[default]
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    pub fn orientation(self) -> Orientation {
        match self {
            Edge::Left | Edge::Right => Orientation::Vertical,
            Edge::Top | Edge::Bottom => Orientation::Horizontal,
        }
    }

    /// The word in the settings and in the menu ("Attach left").
    pub fn key(self) -> &'static str {
        match self {
            Edge::Left => "left",
            Edge::Right => "right",
            Edge::Top => "top",
            Edge::Bottom => "bottom",
        }
    }
}

/// Which way the toolbar runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Orientation {
    /// Icons top to bottom (attached left or right).
    Vertical,
    /// Icons left to right (attached top or bottom, or floating).
    Horizontal,
}

/// Where the toolbar is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Place {
    Attached(Edge),
    /// In a small window of its own.
    Floating,
}

impl Default for Place {
    fn default() -> Self {
        Place::Attached(Edge::Left)
    }
}

impl Place {
    /// Every place, in the order the menu offers them.
    pub const ALL: [Place; 5] = [
        Place::Attached(Edge::Left),
        Place::Attached(Edge::Right),
        Place::Attached(Edge::Top),
        Place::Attached(Edge::Bottom),
        Place::Floating,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Place::Attached(e) => e.key(),
            Place::Floating => "floating",
        }
    }

    /// A stored word. Anything unknown (a settings file from another version, an edit) is the
    /// left edge, the toolbar's first place.
    pub fn parse(s: &str) -> Place {
        let s = s.trim();
        Place::ALL
            .into_iter()
            .find(|p| p.as_str().eq_ignore_ascii_case(s))
            .unwrap_or_default()
    }

    pub fn edge(self) -> Option<Edge> {
        match self {
            Place::Attached(e) => Some(e),
            Place::Floating => None,
        }
    }

    pub fn orientation(self) -> Orientation {
        match self {
            Place::Attached(e) => e.orientation(),
            Place::Floating => Orientation::Horizontal,
        }
    }

    /// The menu entry that puts the toolbar here.
    pub fn menu_label(self) -> &'static str {
        match self {
            Place::Attached(Edge::Left) => "Attach left",
            Place::Attached(Edge::Right) => "Attach right",
            Place::Attached(Edge::Top) => "Attach top",
            Place::Attached(Edge::Bottom) => "Attach bottom",
            Place::Floating => "Float in its own window",
        }
    }

    /// A change a terminal window made from `before` to `after`, applied to the app-wide place
    /// `self` (a window's copy may lag behind: only a real change counts).
    pub fn rebase(self, before: Place, after: Place) -> Place {
        if before == after { self } else { after }
    }
}

/// The entries of the toolbar's own menu (its grip and its empty part): every place but the one
/// it is in.
pub fn menu_choices(now: Place) -> Vec<Place> {
    Place::ALL.into_iter().filter(|p| *p != now).collect()
}

/// Sizes of the toolbar, in logical pixels. The drawing code uses these same numbers.
pub mod metrics {
    /// An icon's square cell, and the toolbar's thickness with icons only (the 38 px rail).
    pub const CELL: f32 = 38.0;
    /// The icon.
    pub const ICON: f32 = 18.0;
    /// Space before the first cell and after the handle, along the toolbar.
    pub const PAD: f32 = 4.0;
    /// Between two cells (and before the handle).
    pub const GAP: f32 = 2.0;
    /// The drag handle's length along the toolbar: the More button, last on the toolbar (one
    /// button that opens the menu and moves the toolbar; no separate dotted grip).
    pub const HANDLE: f32 = CELL;
    /// Vertical with labels: the toolbar's width (the name under the icon, one line, cut with
    /// "…" when longer: the tooltip has it whole) ...
    pub const LABELED_W: f32 = 84.0;
    /// ... and each cell's height (icon, name, padding).
    pub const LABELED_CELL_H: f32 = 52.0;
    /// The name's text size under an icon; beside an icon it is [`SIDE_TEXT`].
    pub const UNDER_TEXT: f32 = 10.0;
    pub const SIDE_TEXT: f32 = 12.0;
    /// Horizontal with labels: a cell is this much more than its name (left pad, icon, gap,
    /// right pad).
    pub const SIDE_CELL_EXTRA: f32 = 8.0 + ICON + 6.0 + 10.0;
    /// The width taken as one character of a name beside an icon (12 px text): generous, so the
    /// floating window is never too narrow for its names.
    pub const SIDE_CHAR_W: f32 = 7.0;
}

/// How thick the toolbar is across its run: the width of a vertical one, the height of a
/// horizontal one. Names beside the icons (horizontal) keep it one cell high.
pub fn thickness(o: Orientation, labels: bool) -> f32 {
    match (o, labels) {
        (Orientation::Vertical, true) => metrics::LABELED_W,
        _ => metrics::CELL,
    }
}

/// The length of one button along the toolbar.
pub fn cell_len(o: Orientation, labels: bool, name: &str) -> f32 {
    match (o, labels) {
        (_, false) => metrics::CELL,
        (Orientation::Vertical, true) => metrics::LABELED_CELL_H,
        (Orientation::Horizontal, true) => {
            metrics::SIDE_CELL_EXTRA + (name.chars().count() as f32 * metrics::SIDE_CHAR_W).ceil()
        }
    }
}

/// The length the toolbar needs for its buttons and its grip (an attached one is drawn as long
/// as its edge; this is what a floating one is sized by).
pub fn length(o: Orientation, labels: bool, names: &[&str]) -> f32 {
    let cells: f32 = names.iter().map(|n| cell_len(o, labels, n)).sum();
    let gaps = metrics::GAP * names.len() as f32;
    metrics::PAD + cells + gaps + metrics::HANDLE + metrics::PAD
}

/// What an attached toolbar takes from each side of a terminal window's body (below the tab bar,
/// above the status bar). A floating one takes nothing.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Insets {
    pub left: f32,
    pub right: f32,
    pub top: f32,
    pub bottom: f32,
}

pub fn insets(place: Place, labels: bool) -> Insets {
    let t = thickness(place.orientation(), labels);
    let mut i = Insets::default();
    match place {
        Place::Attached(Edge::Left) => i.left = t,
        Place::Attached(Edge::Right) => i.right = t,
        Place::Attached(Edge::Top) => i.top = t,
        Place::Attached(Edge::Bottom) => i.bottom = t,
        Place::Floating => {}
    }
    i
}

/// The tiled terminal area of a terminal window, in window coordinates. Across, from the left: the
/// toolbar when attached left, the left side and its grip, the terminal, the right side and its
/// grip, the AI or widgets drawer, the toolbar when attached right (it is always at the window's
/// edge: the right side sits inside it). Down: the tab bar and the global toolbar (`chrome_top`),
/// the toolbar when attached top, the terminal, the toolbar when attached bottom, the status bar
/// (`chrome_bottom`). `left` and `right` are the sides' drawn widths (0: not drawn); `grip` the
/// width of a side's grip. Never less than 1 px each way.
#[allow(clippy::too_many_arguments)]
pub fn tile_rect(
    win: (f32, f32),
    chrome_top: f32,
    chrome_bottom: f32,
    ins: Insets,
    left: f32,
    right: f32,
    drawer: f32,
    grip: f32,
) -> Rect {
    let with_grip = |w: f32| if w > 0.0 { w + grip } else { 0.0 };
    let x = ins.left + with_grip(left);
    let y = chrome_top + ins.top;
    let w = win.0 - ins.left - ins.right - with_grip(left) - with_grip(right) - drawer;
    let h = win.1 - chrome_top - chrome_bottom - ins.top - ins.bottom;
    Rect {
        x,
        y,
        w: w.max(1.0),
        h: h.max(1.0),
    }
}

/// Within this distance of an edge of a terminal window's body, a grip let go attaches the
/// toolbar to that edge.
pub const SNAP: f32 = 48.0;

/// Where a grip let go at `p` (window coordinates) puts the toolbar. `win` is the window's size
/// and `body` its area below the tab bar and above the status bar. Outside the window: floating.
/// Inside, the nearest edge of the body within [`SNAP`] (above the body, in the tab bar, counts
/// as on its top edge; below it, on the status bar, as on its bottom edge); a tie goes to left,
/// right, top, bottom in that order. Nowhere near an edge: floating.
pub fn snap(p: (f32, f32), win: (f32, f32), body: Rect) -> Place {
    let (x, y) = p;
    if !(x.is_finite() && y.is_finite()) || x < 0.0 || y < 0.0 || x >= win.0 || y >= win.1 {
        return Place::Floating;
    }
    let near = [
        (Edge::Left, x - body.x),
        (Edge::Right, body.x + body.w - x),
        (Edge::Top, y - body.y),
        (Edge::Bottom, body.y + body.h - y),
    ];
    let mut best: Option<(Edge, f32)> = None;
    for (e, d) in near {
        let d = d.max(0.0);
        if d <= SNAP && best.is_none_or(|(_, b)| d < b) {
            best = Some((e, d));
        }
    }
    best.map_or(Place::Floating, |(e, _)| Place::Attached(e))
}

/// The edge band to show while the toolbar's grip is dragged over a terminal window whose copy of
/// the place is `now`, with the pointer at `p` (that window's coordinates): the edge it would
/// attach to there, or None. A floating toolbar's grip is dragged in its own window, so the
/// terminal window's pointer is stale (where it last was): no band then.
pub fn preview_edge(now: Place, p: (f32, f32), win: (f32, f32), body: Rect) -> Option<Edge> {
    now.edge()?;
    snap(p, win, body).edge()
}

/// How far a window's drawing area (gpui `Window::bounds`, where its pointer points count from)
/// is from the origin `open_window` takes (`Window::window_bounds`; on Windows gpui counts half
/// the frame there, not the title bar): `drawn` minus `windowed`. None when the two are too far
/// apart to be a frame (a window not placed yet, or minimized) or not numbers.
pub fn frame_of(drawn: (f32, f32), windowed: (f32, f32)) -> Option<(f32, f32)> {
    let f = (drawn.0 - windowed.0, drawn.1 - windowed.1);
    (f.0.is_finite() && f.1.is_finite() && f.0.abs() <= 64.0 && f.1.abs() <= 64.0).then_some(f)
}

/// The origin to open a window with so that it draws at `drawn` (screen coordinates), given its
/// frame ([`frame_of`]); not known: `drawn` as it is.
pub fn windowed_origin(drawn: (f32, f32), frame: Option<(f32, f32)>) -> (f32, f32) {
    let (fx, fy) = frame.unwrap_or((0.0, 0.0));
    (drawn.0 - fx, drawn.1 - fy)
}

/// A window meant to draw at `aim` draws at `drawn`: more than 2 px off on either axis.
pub fn off_target(aim: (f32, f32), drawn: (f32, f32)) -> bool {
    (aim.0 - drawn.0).abs() > 2.0 || (aim.1 - drawn.1).abs() > 2.0
}

/// The floating toolbar's window, screen coordinates. `stored` is where it was last (its top left
/// corner); used when it is still on one of `displays` (no display known: taken as it is). Else
/// inside `owner` (the terminal window used last), near its top left below the tab bar; else at a
/// fixed place near the screen's corner (the system may move it). Wayland places it where the
/// compositor wants whatever this says.
pub fn floating_rect(
    stored: Option<(f32, f32)>,
    size: (f32, f32),
    owner: Option<Rect>,
    displays: &[Rect],
) -> Rect {
    let (w, h) = size;
    if let Some((x, y)) = stored.filter(|(x, y)| x.is_finite() && y.is_finite()) {
        let r = Rect { x, y, w, h };
        if displays.is_empty() || displays.iter().any(|d| r.meets(*d)) {
            return r;
        }
    }
    match owner.filter(|o| o.x.is_finite() && o.y.is_finite()) {
        Some(o) => Rect {
            x: o.x + 48.0,
            y: o.y + 80.0,
            w,
            h,
        },
        None => Rect {
            x: 80.0,
            y: 80.0,
            w,
            h,
        },
    }
}

/// Where a floating toolbar opens when its grip is let go at the screen point `at`: the grip
/// stays under the pointer (the grip is at the toolbar's right end, `len` long overall, `thick`
/// high).
pub fn floating_at(at: (f32, f32), len: f32, thick: f32) -> (f32, f32) {
    (
        at.0 - len + metrics::PAD + metrics::HANDLE / 2.0,
        at.1 - thick / 2.0,
    )
}

/// The stored place of the floating window ("x,y"); None when it is not two numbers.
pub fn parse_origin(s: &str) -> Option<(f32, f32)> {
    let (a, b) = s.split_once(',')?;
    let (x, y) = (a.trim().parse::<f32>().ok()?, b.trim().parse::<f32>().ok()?);
    (x.is_finite() && y.is_finite()).then_some((x, y))
}

pub fn origin_text(x: f32, y: f32) -> String {
    format!("{x},{y}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect { x, y, w, h }
    }

    const NAMES: [&str; 6] = [
        "Bookmarks",
        "Server",
        "This computer",
        "Recent",
        "Transfers",
        "Quick commands",
    ];

    #[test]
    fn the_place_reads_back_and_anything_unknown_is_the_left_edge() {
        for p in Place::ALL {
            assert_eq!(Place::parse(p.as_str()), p);
        }
        assert_eq!(Place::parse(" Top "), Place::Attached(Edge::Top));
        assert_eq!(Place::parse("FLOATING"), Place::Floating);
        for bad in ["", "middle", "left,right", "1", "nan"] {
            assert_eq!(Place::parse(bad), Place::Attached(Edge::Left), "{bad:?}");
        }
        assert_eq!(Place::default(), Place::Attached(Edge::Left));
    }

    #[test]
    fn it_runs_along_its_edge_and_is_horizontal_when_floating() {
        use Orientation::*;
        assert_eq!(Place::Attached(Edge::Left).orientation(), Vertical);
        assert_eq!(Place::Attached(Edge::Right).orientation(), Vertical);
        assert_eq!(Place::Attached(Edge::Top).orientation(), Horizontal);
        assert_eq!(Place::Attached(Edge::Bottom).orientation(), Horizontal);
        assert_eq!(Place::Floating.orientation(), Horizontal);
    }

    #[test]
    fn the_default_toolbar_is_the_38_px_rail_on_the_left_as_before() {
        // The end-to-end scripts click the rail's icons by position: the default must not move.
        assert_eq!(metrics::CELL, crate::left_panel::metrics::RAIL_W);
        let i = insets(Place::default(), false);
        assert_eq!(
            i,
            Insets {
                left: 38.0,
                ..Insets::default()
            }
        );
        assert_eq!(
            cell_len(Orientation::Vertical, false, "Quick commands"),
            38.0
        );
    }

    #[test]
    fn sizes_with_and_without_labels() {
        use Orientation::*;
        // Icons only: square cells, one cell thick either way.
        assert_eq!(thickness(Vertical, false), 38.0);
        assert_eq!(thickness(Horizontal, false), 38.0);
        let icons = length(Horizontal, false, &NAMES);
        assert_eq!(icons, 4.0 + 6.0 * 38.0 + 6.0 * 2.0 + 38.0 + 4.0);
        assert_eq!(length(Vertical, false, &NAMES), icons);
        // Names under the icons: a wider vertical toolbar with taller cells.
        assert_eq!(thickness(Vertical, true), metrics::LABELED_W);
        assert!(length(Vertical, true, &NAMES) > length(Vertical, false, &NAMES));
        // Names beside the icons: still one cell high, longer, and each cell fits its name.
        assert_eq!(thickness(Horizontal, true), 38.0);
        let long = cell_len(Horizontal, true, "Quick commands");
        let short = cell_len(Horizontal, true, "Recent");
        assert!(long > short && short > 38.0);
        assert!(long >= metrics::SIDE_CELL_EXTRA + 14.0 * 6.5);
        assert!(length(Horizontal, true, &NAMES) > icons + 6.0 * 40.0);
        // The insets follow: a labelled vertical toolbar takes its wider width from the body.
        assert_eq!(
            insets(Place::Attached(Edge::Right), true).right,
            metrics::LABELED_W
        );
        assert_eq!(insets(Place::Attached(Edge::Top), true).top, 38.0);
        assert_eq!(insets(Place::Floating, true), Insets::default());
    }

    #[test]
    fn the_terminal_area_leaves_room_for_the_toolbar_on_any_edge() {
        let win = (1000.0, 640.0);
        let (top, bottom) = (40.0, 0.0);
        let at = |p: Place, l: f32, rgt: f32| {
            tile_rect(win, top, bottom, insets(p, false), l, rgt, 0.0, 5.0)
        };
        // Left (the default): as the code always computed it, 38 + side + grip.
        assert_eq!(
            at(Place::Attached(Edge::Left), 260.0, 0.0),
            r(38.0 + 265.0, 40.0, 1000.0 - 38.0 - 265.0, 600.0)
        );
        // Right: the left side starts at the window's edge, the toolbar is right of the right
        // side.
        assert_eq!(
            at(Place::Attached(Edge::Right), 260.0, 200.0),
            r(265.0, 40.0, 1000.0 - 38.0 - 265.0 - 205.0, 600.0)
        );
        // Top and bottom take height, not width.
        assert_eq!(
            at(Place::Attached(Edge::Top), 0.0, 0.0),
            r(0.0, 78.0, 1000.0, 562.0)
        );
        assert_eq!(
            at(Place::Attached(Edge::Bottom), 0.0, 0.0),
            r(0.0, 40.0, 1000.0, 562.0)
        );
        // Floating: the whole body.
        assert_eq!(at(Place::Floating, 0.0, 0.0), r(0.0, 40.0, 1000.0, 600.0));
        // A status bar and a drawer come off too; never below 1 px.
        let t = tile_rect(
            win,
            40.0,
            22.0,
            insets(Place::Attached(Edge::Bottom), true),
            0.0,
            0.0,
            300.0,
            5.0,
        );
        assert_eq!(t, r(0.0, 40.0, 700.0, 640.0 - 40.0 - 22.0 - 38.0));
        let tiny = tile_rect(
            (10.0, 10.0),
            40.0,
            0.0,
            insets(Place::default(), true),
            0.0,
            0.0,
            0.0,
            5.0,
        );
        assert_eq!((tiny.w, tiny.h), (1.0, 1.0));
    }

    #[test]
    fn a_grip_let_go_near_an_edge_attaches_there_and_anywhere_else_floats() {
        let win = (1000.0, 640.0);
        let body = r(0.0, 40.0, 1000.0, 600.0);
        let at = |x: f32, y: f32| snap((x, y), win, body);
        assert_eq!(at(10.0, 300.0), Place::Attached(Edge::Left));
        assert_eq!(at(990.0, 300.0), Place::Attached(Edge::Right));
        assert_eq!(at(500.0, 60.0), Place::Attached(Edge::Top));
        // Over the tab bar counts as on the top edge.
        assert_eq!(at(500.0, 5.0), Place::Attached(Edge::Top));
        assert_eq!(at(500.0, 630.0), Place::Attached(Edge::Bottom));
        // Exactly SNAP away still attaches; one more pixel floats.
        assert_eq!(at(SNAP, 300.0), Place::Attached(Edge::Left));
        assert_eq!(at(SNAP + 1.0, 300.0), Place::Floating);
        // The middle of the window, and anywhere outside it: floating.
        assert_eq!(at(500.0, 300.0), Place::Floating);
        assert_eq!(at(-1.0, 300.0), Place::Floating);
        assert_eq!(at(500.0, 640.0), Place::Floating);
        assert_eq!(at(f32::NAN, 300.0), Place::Floating);
        // A corner: the nearer edge wins; a tie goes to left/right before top/bottom.
        assert_eq!(at(30.0, 45.0), Place::Attached(Edge::Top));
        assert_eq!(at(5.0, 50.0), Place::Attached(Edge::Left));
        assert_eq!(at(10.0, 50.0), Place::Attached(Edge::Left));
        // With a status bar under the body, it counts as the bottom edge.
        let short = r(0.0, 40.0, 1000.0, 578.0);
        assert_eq!(
            snap((500.0, 630.0), win, short),
            Place::Attached(Edge::Bottom)
        );
    }

    #[test]
    fn the_menu_offers_every_other_place() {
        let m = menu_choices(Place::default());
        assert_eq!(m.len(), 4);
        assert!(!m.contains(&Place::Attached(Edge::Left)));
        assert!(m.contains(&Place::Floating));
        assert!(!menu_choices(Place::Floating).contains(&Place::Floating));
    }

    #[test]
    fn a_change_from_a_window_that_lags_behind_is_applied_as_a_change() {
        let top = Place::Attached(Edge::Top);
        // Nothing changed in that window: the app-wide place stays.
        assert_eq!(top.rebase(Place::default(), Place::default()), top);
        // A real change wins.
        assert_eq!(
            top.rebase(Place::default(), Place::Floating),
            Place::Floating
        );
    }

    #[test]
    fn the_floating_window_opens_where_it_was_if_that_is_on_a_screen() {
        let screen = [r(0.0, 0.0, 1920.0, 1080.0)];
        let owner = Some(r(100.0, 100.0, 1000.0, 640.0));
        let size = (250.0, 38.0);
        assert_eq!(
            floating_rect(Some((500.0, 20.0)), size, owner, &screen),
            r(500.0, 20.0, 250.0, 38.0)
        );
        // Off every screen: inside the owner, below its tab bar.
        assert_eq!(
            floating_rect(Some((3000.0, 20.0)), size, owner, &screen),
            r(148.0, 180.0, 250.0, 38.0)
        );
        // No display known: as stored.
        assert_eq!(
            floating_rect(Some((3000.0, 20.0)), size, owner, &[]),
            r(3000.0, 20.0, 250.0, 38.0)
        );
        // Nothing stored, no owner.
        assert_eq!(
            floating_rect(None, size, None, &screen),
            r(80.0, 80.0, 250.0, 38.0)
        );
        // The stored text reads back; nonsense is none.
        assert_eq!(parse_origin(&origin_text(-12.5, 40.0)), Some((-12.5, 40.0)));
        for bad in ["", "1", "a,b", "NaN,1", "1,inf", "1,2,3"] {
            assert_eq!(parse_origin(bad), None, "{bad:?}");
        }
        // Let go at a screen point: the More button (the right end, the drag handle) stays under the pointer.
        let (x, y) = floating_at((600.0, 300.0), 250.0, 38.0);
        assert_eq!((x, y), (600.0 - 250.0 + 4.0 + 19.0, 281.0));
    }

    #[test]
    fn the_edge_band_shows_only_for_a_grip_dragged_in_the_same_window() {
        let (win, body) = ((1000.0, 640.0), r(0.0, 36.0, 1000.0, 580.0));
        // Attached here: the grip is in this window, its pointer is live.
        let left = Place::Attached(Edge::Left);
        assert_eq!(
            preview_edge(left, (10.0, 300.0), win, body),
            Some(Edge::Left)
        );
        assert_eq!(
            preview_edge(left, (500.0, 610.0), win, body),
            Some(Edge::Bottom)
        );
        assert_eq!(preview_edge(left, (500.0, 300.0), win, body), None);
        // Floating: the grip is in the toolbar's own window, so this window's pointer is where it
        // last was (stale), not where the grip is: no band, wherever that stale point is.
        for p in [(10.0, 300.0), (500.0, 40.0), (500.0, 300.0)] {
            assert_eq!(preview_edge(Place::Floating, p, win, body), None, "{p:?}");
        }
    }

    #[test]
    fn a_pointer_place_becomes_the_origin_the_window_is_opened_with() {
        // Windows: the drawing area starts 8 px right and 12 px down of the origin `open_window`
        // takes. A window meant to draw at (300, 200) is opened at (292, 188).
        let frame = frame_of((308.0, 212.0), (300.0, 200.0)).expect("a plausible frame");
        assert_eq!(frame, (8.0, 12.0));
        assert_eq!(windowed_origin((300.0, 200.0), Some(frame)), (292.0, 188.0));
        // Elsewhere the two are the same.
        assert_eq!(frame_of((40.0, 50.0), (40.0, 50.0)), Some((0.0, 0.0)));
        // Not known yet: taken as it is (corrected once the window is measured).
        assert_eq!(windowed_origin((300.0, 200.0), None), (300.0, 200.0));
        // A measure that is no frame (a window not placed yet, or minimized): ignored.
        assert_eq!(frame_of((0.0, 0.0), (-32000.0, -32000.0)), None);
        assert_eq!(frame_of((f32::NAN, 0.0), (0.0, 0.0)), None);
        // Drawn where it was meant to (within 2 px): kept; else opened again.
        assert!(!off_target((300.0, 200.0), (301.5, 198.5)));
        assert!(off_target((300.0, 200.0), (300.0, 212.0)));
    }
}
