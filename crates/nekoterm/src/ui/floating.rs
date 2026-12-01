//! Floating pane geometry, clamping, interactive resize math, and in-window snap zones.
//!
//! Coordinates are normalised `0.0..=1.0` relative to the tab's content area (`tile_box`), so
//! resizing the window keeps floating panes proportional and clamped strictly inside the tab.
//! Minimum pixel dimensions (`MIN_PANE_W`, `MIN_PANE_H`) are respected when converting or
//! clamping against a concrete pixel area so a floating pane can never be dragged off-screen or
//! collapsed below readability.

use super::panes::PaneId;
use super::tiles::{Dir, MIN_PANE_H, MIN_PANE_W, Rect};

/// Height of a floating pane's title header bar in logical pixels.
pub const FLOATING_HEADER_HEIGHT: f32 = 24.0;

/// Fallback normalised minimum dimensions when no pixel area is available.
const FALLBACK_MIN_NORM_W: f32 = 0.15;
const FALLBACK_MIN_NORM_H: f32 = 0.15;

/// Default width and height of a newly floated pane (60% x 60% of the tab area).
pub const DEFAULT_FLOAT_W: f32 = 0.60;
pub const DEFAULT_FLOAT_H: f32 = 0.60;

/// Edge and corner snap hover bands in logical pixels.
const SNAP_EDGE_PX: f32 = 24.0;
const SNAP_CORNER_PX: f32 = 48.0;

/// Normalised rectangle (`0.0..=1.0`) relative to the tab content area.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FloatRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl FloatRect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(self) -> f32 {
        self.y + self.h
    }

    /// True when every component is finite, sizes are strictly positive, and the rectangle lies
    /// within `0.0..=1.0`.
    pub fn is_valid(self) -> bool {
        let eps = 1e-4;
        self.x.is_finite()
            && self.y.is_finite()
            && self.w.is_finite()
            && self.h.is_finite()
            && self.w > 0.0
            && self.h > 0.0
            && self.x >= -eps
            && self.y >= -eps
            && self.x + self.w <= 1.0 + eps
            && self.y + self.h <= 1.0 + eps
    }

    /// Clamp strictly inside `0.0..=1.0` with at least `(min_w, min_h)` size.
    pub fn clamp(self, min_w: f32, min_h: f32) -> Self {
        let fallback = Self::new(0.2, 0.2, DEFAULT_FLOAT_W, DEFAULT_FLOAT_H);
        if !self.x.is_finite() || !self.y.is_finite() || !self.w.is_finite() || !self.h.is_finite()
        {
            return fallback;
        }
        let min_w = if min_w.is_finite() {
            min_w.clamp(0.01, 1.0)
        } else {
            FALLBACK_MIN_NORM_W
        };
        let min_h = if min_h.is_finite() {
            min_h.clamp(0.01, 1.0)
        } else {
            FALLBACK_MIN_NORM_H
        };
        let w = self.w.clamp(min_w, 1.0);
        let h = self.h.clamp(min_h, 1.0);
        let x = self.x.clamp(0.0, (1.0 - w).max(0.0));
        let y = self.y.clamp(0.0, (1.0 - h).max(0.0));
        Self { x, y, w, h }
    }

    /// Clamp inside `0.0..=1.0` respecting `MIN_PANE_W` and `MIN_PANE_H` in `area`.
    pub fn clamp_in(self, area: Rect) -> Self {
        let (min_w, min_h) = min_float_size(area);
        self.clamp(min_w, min_h)
    }

    /// Convert to pixel coordinates inside `area`.
    pub fn to_pixels(self, area: Rect) -> Rect {
        let c = self.clamp_in(area);
        Rect::new(
            area.x + c.x * area.w,
            area.y + c.y * area.h,
            (c.w * area.w).max(1.0),
            (c.h * area.h).max(1.0),
        )
    }

    /// Convert a pixel rectangle inside `area` back to a clamped normalised rectangle.
    pub fn from_pixels(r: Rect, area: Rect) -> Self {
        if area.w <= 0.0 || area.h <= 0.0 {
            return Self::new(0.2, 0.2, DEFAULT_FLOAT_W, DEFAULT_FLOAT_H);
        }
        let raw = Self::new(
            (r.x - area.x) / area.w,
            (r.y - area.y) / area.h,
            r.w / area.w,
            r.h / area.h,
        );
        raw.clamp_in(area)
    }

    /// Default rectangle when detaching a pane into the floating layer, offset by
    /// `existing_floating` so stacked floats stay visibly distinct.
    pub fn default_for(existing_floating: usize, area: Rect) -> Self {
        let base_x = 0.20;
        let base_y = 0.20;
        let step = 0.03 * (existing_floating % 5) as f32;
        Self::new(
            base_x + step - 0.03,
            base_y + step - 0.03,
            DEFAULT_FLOAT_W,
            DEFAULT_FLOAT_H,
        )
        .clamp_in(area)
    }
}

/// Minimum normalised `(width, height)` for a floating pane in `area`.
pub fn min_float_size(area: Rect) -> (f32, f32) {
    if !area.w.is_finite() || !area.h.is_finite() || area.w <= 0.0 || area.h <= 0.0 {
        return (FALLBACK_MIN_NORM_W, FALLBACK_MIN_NORM_H);
    }
    let min_w = (MIN_PANE_W / area.w).clamp(0.05, 1.0);
    let min_h = ((MIN_PANE_H + FLOATING_HEADER_HEIGHT) / area.h).clamp(0.05, 1.0);
    (min_w, min_h)
}

/// One pane in a tab's floating layer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FloatingPane {
    pub pane_id: PaneId,
    pub rect: FloatRect,
    pub z: u32,
}

/// Which edge or corner of a floating pane is being resized.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResizeEdge {
    Left,
    Right,
    Top,
    Bottom,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl ResizeEdge {
    pub const ALL: [ResizeEdge; 8] = [
        ResizeEdge::Left,
        ResizeEdge::Right,
        ResizeEdge::Top,
        ResizeEdge::Bottom,
        ResizeEdge::TopLeft,
        ResizeEdge::TopRight,
        ResizeEdge::BottomLeft,
        ResizeEdge::BottomRight,
    ];
}

/// Translate `start` by `(dx_norm, dy_norm)` while preserving size and clamping inside `0.0..=1.0`.
pub fn move_rect(
    start: FloatRect,
    dx_norm: f32,
    dy_norm: f32,
    min_w: f32,
    min_h: f32,
) -> FloatRect {
    let base = start.clamp(min_w, min_h);
    let dx = if dx_norm.is_finite() { dx_norm } else { 0.0 };
    let dy = if dy_norm.is_finite() { dy_norm } else { 0.0 };
    FloatRect::new(base.x + dx, base.y + dy, base.w, base.h).clamp(min_w, min_h)
}

/// Resize `start` from `edge` by `(dx_norm, dy_norm)`, keeping the opposite edge anchored and
/// respecting `(min_w, min_h)` and `0.0..=1.0` bounds.
pub fn resize_rect(
    start: FloatRect,
    edge: ResizeEdge,
    dx_norm: f32,
    dy_norm: f32,
    min_w: f32,
    min_h: f32,
) -> FloatRect {
    let base = start.clamp(min_w, min_h);
    let min_w = min_w.clamp(0.01, 1.0);
    let min_h = min_h.clamp(0.01, 1.0);
    let dx = if dx_norm.is_finite() { dx_norm } else { 0.0 };
    let dy = if dy_norm.is_finite() { dy_norm } else { 0.0 };

    let mut left = base.x;
    let mut right = base.right();
    let mut top = base.y;
    let mut bottom = base.bottom();

    match edge {
        ResizeEdge::Left | ResizeEdge::TopLeft | ResizeEdge::BottomLeft => {
            left = (base.x + dx).clamp(0.0, (right - min_w).max(0.0));
        }
        ResizeEdge::Right | ResizeEdge::TopRight | ResizeEdge::BottomRight => {
            right = (base.right() + dx).clamp((left + min_w).min(1.0), 1.0);
        }
        ResizeEdge::Top | ResizeEdge::Bottom => {}
    }

    match edge {
        ResizeEdge::Top | ResizeEdge::TopLeft | ResizeEdge::TopRight => {
            top = (base.y + dy).clamp(0.0, (bottom - min_h).max(0.0));
        }
        ResizeEdge::Bottom | ResizeEdge::BottomLeft | ResizeEdge::BottomRight => {
            bottom = (base.bottom() + dy).clamp((top + min_h).min(1.0), 1.0);
        }
        ResizeEdge::Left | ResizeEdge::Right => {}
    }

    FloatRect::new(left, top, right - left, bottom - top).clamp(min_w, min_h)
}

/// Keyboard `Action::ResizePane` step for a floating pane, matching tiled grow/shrink semantics:
/// - `Right` / `Down` grow width / height (expanding right/bottom edge, or shifting left/top edge
///   when already at the right/bottom boundary `1.0`).
/// - `Left` / `Up` shrink width / height (retracting right/bottom edge, clamped to `min_w`/`min_h`).
pub fn resize_floating_step(rect: FloatRect, dir: Dir, delta: f32, area: Rect) -> FloatRect {
    let (min_w, min_h) = min_float_size(area);
    let base = rect.clamp(min_w, min_h);
    let d = if delta.is_finite() {
        delta.max(0.0)
    } else {
        0.0
    };
    const EDGE_EPS: f32 = 1e-4;
    match dir {
        Dir::Right => {
            if base.right() >= 1.0 - EDGE_EPS {
                resize_rect(base, ResizeEdge::Left, -d, 0.0, min_w, min_h)
            } else {
                resize_rect(base, ResizeEdge::Right, d, 0.0, min_w, min_h)
            }
        }
        Dir::Left => resize_rect(base, ResizeEdge::Right, -d, 0.0, min_w, min_h),
        Dir::Down => {
            if base.bottom() >= 1.0 - EDGE_EPS {
                resize_rect(base, ResizeEdge::Top, 0.0, -d, min_w, min_h)
            } else {
                resize_rect(base, ResizeEdge::Bottom, 0.0, d, min_w, min_h)
            }
        }
        Dir::Up => resize_rect(base, ResizeEdge::Bottom, 0.0, -d, min_w, min_h),
    }
}

/// In-window snap targets for floating panes (halves, quarters, thirds, full).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SnapZone {
    LeftHalf,
    RightHalf,
    TopHalf,
    BottomHalf,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    LeftThird,
    CenterThird,
    RightThird,
    Full,
}

impl SnapZone {
    pub const ALL: [SnapZone; 12] = [
        SnapZone::LeftHalf,
        SnapZone::RightHalf,
        SnapZone::TopHalf,
        SnapZone::BottomHalf,
        SnapZone::TopLeft,
        SnapZone::TopRight,
        SnapZone::BottomLeft,
        SnapZone::BottomRight,
        SnapZone::LeftThird,
        SnapZone::CenterThird,
        SnapZone::RightThird,
        SnapZone::Full,
    ];

    pub fn rect(self) -> FloatRect {
        let third = 1.0 / 3.0;
        match self {
            SnapZone::LeftHalf => FloatRect::new(0.0, 0.0, 0.5, 1.0),
            SnapZone::RightHalf => FloatRect::new(0.5, 0.0, 0.5, 1.0),
            SnapZone::TopHalf => FloatRect::new(0.0, 0.0, 1.0, 0.5),
            SnapZone::BottomHalf => FloatRect::new(0.0, 0.5, 1.0, 0.5),
            SnapZone::TopLeft => FloatRect::new(0.0, 0.0, 0.5, 0.5),
            SnapZone::TopRight => FloatRect::new(0.5, 0.0, 0.5, 0.5),
            SnapZone::BottomLeft => FloatRect::new(0.0, 0.5, 0.5, 0.5),
            SnapZone::BottomRight => FloatRect::new(0.5, 0.5, 0.5, 0.5),
            SnapZone::LeftThird => FloatRect::new(0.0, 0.0, third, 1.0),
            SnapZone::CenterThird => FloatRect::new(third, 0.0, third, 1.0),
            SnapZone::RightThird => FloatRect::new(2.0 * third, 0.0, third, 1.0),
            SnapZone::Full => FloatRect::new(0.0, 0.0, 1.0, 1.0),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SnapZone::LeftHalf => "Left half",
            SnapZone::RightHalf => "Right half",
            SnapZone::TopHalf => "Top half",
            SnapZone::BottomHalf => "Bottom half",
            SnapZone::TopLeft => "Top-left quarter",
            SnapZone::TopRight => "Top-right quarter",
            SnapZone::BottomLeft => "Bottom-left quarter",
            SnapZone::BottomRight => "Bottom-right quarter",
            SnapZone::LeftThird => "Left third",
            SnapZone::CenterThird => "Center third",
            SnapZone::RightThird => "Right third",
            SnapZone::Full => "Full tab",
        }
    }

    /// Map a directional shortcut (`Ctrl+Alt+Left/Right/Up/Down`) to its half snap zone.
    pub fn from_dir(dir: Dir) -> Self {
        match dir {
            Dir::Left => SnapZone::LeftHalf,
            Dir::Right => SnapZone::RightHalf,
            Dir::Up => SnapZone::TopHalf,
            Dir::Down => SnapZone::BottomHalf,
        }
    }
}

/// Detect which snap zone (if any) the pointer `(x, y)` in `area` coordinates activates when
/// dragging a floating pane near an edge or corner. When `thirds` is true (e.g. Shift held) and
/// the pointer is near the top or bottom edge (outside corners), thirds are offered.
pub fn snap_zone_at_pointer(area: Rect, x: f32, y: f32, thirds: bool) -> Option<SnapZone> {
    if !area.w.is_finite()
        || !area.h.is_finite()
        || area.w <= 0.0
        || area.h <= 0.0
        || x < area.x
        || x >= area.right()
        || y < area.y
        || y >= area.bottom()
    {
        return None;
    }
    let edge_x = SNAP_EDGE_PX.min(area.w * 0.15);
    let edge_y = SNAP_EDGE_PX.min(area.h * 0.15);
    let corner_x = SNAP_CORNER_PX.min(area.w * 0.25);
    let corner_y = SNAP_CORNER_PX.min(area.h * 0.25);

    let dl = x - area.x;
    let dr = area.right() - x;
    let dt = y - area.y;
    let db = area.bottom() - y;

    let near_left = dl <= edge_x;
    let near_right = dr <= edge_x;
    let near_top = dt <= edge_y;
    let near_bottom = db <= edge_y;

    // Corners take precedence over edges.
    if (dl <= corner_x && near_top) || (near_left && dt <= corner_y) {
        return Some(SnapZone::TopLeft);
    }
    if (dr <= corner_x && near_top) || (near_right && dt <= corner_y) {
        return Some(SnapZone::TopRight);
    }
    if (dl <= corner_x && near_bottom) || (near_left && db <= corner_y) {
        return Some(SnapZone::BottomLeft);
    }
    if (dr <= corner_x && near_bottom) || (near_right && db <= corner_y) {
        return Some(SnapZone::BottomRight);
    }

    if thirds && (near_top || near_bottom) {
        let rx = (x - area.x) / area.w;
        return Some(if rx < 1.0 / 3.0 {
            SnapZone::LeftThird
        } else if rx < 2.0 / 3.0 {
            SnapZone::CenterThird
        } else {
            SnapZone::RightThird
        });
    }

    if near_left {
        Some(SnapZone::LeftHalf)
    } else if near_right {
        Some(SnapZone::RightHalf)
    } else if near_top {
        Some(SnapZone::TopHalf)
    } else if near_bottom {
        Some(SnapZone::BottomHalf)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area() -> Rect {
        Rect::new(0.0, 0.0, 1000.0, 600.0)
    }

    #[test]
    fn float_rect_clamps_strictly_inside_unit_bounds_and_min_size() {
        let a = area();
        let (min_w, min_h) = min_float_size(a);
        assert!((min_w - 0.2).abs() < 1e-5);
        assert!((min_h - (124.0 / 600.0)).abs() < 1e-5);

        // Dragged off negative and past bottom-right.
        let r = FloatRect::new(-0.5, -0.5, 0.4, 0.4).clamp_in(a);
        assert!(r.is_valid());
        assert_eq!((r.x, r.y, r.w, r.h), (0.0, 0.0, 0.4, 0.4));

        let r2 = FloatRect::new(0.95, 0.95, 0.4, 0.4).clamp_in(a);
        assert!(r2.is_valid());
        assert!((r2.x - 0.6).abs() < 1e-5 && (r2.y - 0.6).abs() < 1e-5);

        // Too small or NaN.
        let tiny = FloatRect::new(0.5, 0.5, 0.01, 0.01).clamp_in(a);
        assert!(tiny.is_valid());
        assert!(tiny.w >= min_w - 1e-5 && tiny.h >= min_h - 1e-5);

        let nan = FloatRect::new(f32::NAN, 0.1, 0.5, 0.5).clamp_in(a);
        assert!(nan.is_valid());
    }

    #[test]
    fn resize_from_each_edge_keeps_opposite_edge_anchored_and_respects_bounds() {
        let start = FloatRect::new(0.2, 0.2, 0.5, 0.5);
        // Drag left edge left by 0.1 -> x=0.1, w=0.6, right stays 0.7.
        let r = resize_rect(start, ResizeEdge::Left, -0.1, 0.0, 0.2, 0.2);
        assert!((r.x - 0.1).abs() < 1e-5);
        assert!((r.right() - 0.7).abs() < 1e-5);
        // Drag left edge past right - min_w -> stops at min_w.
        let r = resize_rect(start, ResizeEdge::Left, 0.9, 0.0, 0.2, 0.2);
        assert!((r.w - 0.2).abs() < 1e-5);
        assert!((r.right() - 0.7).abs() < 1e-5);
        // Drag top-left corner off top-left -> clamps at (0, 0).
        let r = resize_rect(start, ResizeEdge::TopLeft, -0.5, -0.5, 0.2, 0.2);
        assert_eq!(r.x, 0.0);
        assert_eq!(r.y, 0.0);
        assert!((r.right() - 0.7).abs() < 1e-5);
        assert!((r.bottom() - 0.7).abs() < 1e-5);
        // Drag bottom-right corner past (1, 1) -> clamps at (1, 1).
        let r = resize_rect(start, ResizeEdge::BottomRight, 0.8, 0.8, 0.2, 0.2);
        assert!((r.x - 0.2).abs() < 1e-5);
        assert!((r.y - 0.2).abs() < 1e-5);
        assert!((r.right() - 1.0).abs() < 1e-5);
        assert!((r.bottom() - 1.0).abs() < 1e-5);
    }

    #[test]
    fn move_rect_preserves_size_and_clamps_inside_tab() {
        let start = FloatRect::new(0.2, 0.2, 0.5, 0.5);
        let moved = move_rect(start, 0.6, 0.6, 0.15, 0.15);
        assert!((moved.w - 0.5).abs() < 1e-5 && (moved.h - 0.5).abs() < 1e-5);
        assert!((moved.x - 0.5).abs() < 1e-5 && (moved.y - 0.5).abs() < 1e-5);
        let moved_neg = move_rect(start, -0.5, -0.5, 0.15, 0.15);
        assert_eq!((moved_neg.x, moved_neg.y), (0.0, 0.0));
    }

    #[test]
    fn all_snap_zones_produce_valid_unit_rects() {
        for z in SnapZone::ALL {
            let r = z.rect();
            assert!(r.is_valid(), "{z:?}: {r:?}");
            assert!(!z.label().is_empty());
        }
        assert_eq!(
            SnapZone::LeftHalf.rect(),
            FloatRect::new(0.0, 0.0, 0.5, 1.0)
        );
        assert_eq!(
            SnapZone::RightHalf.rect(),
            FloatRect::new(0.5, 0.0, 0.5, 1.0)
        );
        assert_eq!(SnapZone::TopHalf.rect(), FloatRect::new(0.0, 0.0, 1.0, 0.5));
        assert_eq!(
            SnapZone::BottomHalf.rect(),
            FloatRect::new(0.0, 0.5, 1.0, 0.5)
        );
        assert_eq!(SnapZone::TopLeft.rect(), FloatRect::new(0.0, 0.0, 0.5, 0.5));
        assert_eq!(
            SnapZone::TopRight.rect(),
            FloatRect::new(0.5, 0.0, 0.5, 0.5)
        );
        assert_eq!(
            SnapZone::BottomLeft.rect(),
            FloatRect::new(0.0, 0.5, 0.5, 0.5)
        );
        assert_eq!(
            SnapZone::BottomRight.rect(),
            FloatRect::new(0.5, 0.5, 0.5, 0.5)
        );
        assert_eq!(SnapZone::Full.rect(), FloatRect::new(0.0, 0.0, 1.0, 1.0));
        // Thirds sum to 1.0.
        let sum = SnapZone::LeftThird.rect().w
            + SnapZone::CenterThird.rect().w
            + SnapZone::RightThird.rect().w;
        assert!((sum - 1.0).abs() < 1e-5);
    }

    #[test]
    fn snap_zone_edge_and_corner_detection() {
        let a = area();
        // Middle of tab -> None.
        assert_eq!(snap_zone_at_pointer(a, 500.0, 300.0, false), None);
        // Outside area -> None.
        assert_eq!(snap_zone_at_pointer(a, -1.0, 300.0, false), None);
        assert_eq!(snap_zone_at_pointer(a, 1000.0, 300.0, false), None);
        // Edges -> Halves.
        assert_eq!(
            snap_zone_at_pointer(a, 5.0, 300.0, false),
            Some(SnapZone::LeftHalf)
        );
        assert_eq!(
            snap_zone_at_pointer(a, 995.0, 300.0, false),
            Some(SnapZone::RightHalf)
        );
        assert_eq!(
            snap_zone_at_pointer(a, 500.0, 5.0, false),
            Some(SnapZone::TopHalf)
        );
        assert_eq!(
            snap_zone_at_pointer(a, 500.0, 595.0, false),
            Some(SnapZone::BottomHalf)
        );
        // Corners -> Quarters.
        assert_eq!(
            snap_zone_at_pointer(a, 10.0, 10.0, false),
            Some(SnapZone::TopLeft)
        );
        assert_eq!(
            snap_zone_at_pointer(a, 990.0, 10.0, false),
            Some(SnapZone::TopRight)
        );
        assert_eq!(
            snap_zone_at_pointer(a, 10.0, 590.0, false),
            Some(SnapZone::BottomLeft)
        );
        assert_eq!(
            snap_zone_at_pointer(a, 990.0, 590.0, false),
            Some(SnapZone::BottomRight)
        );
        // Thirds mode along top/bottom edge (outside corners).
        assert_eq!(
            snap_zone_at_pointer(a, 150.0, 5.0, true),
            Some(SnapZone::LeftThird)
        );
        assert_eq!(
            snap_zone_at_pointer(a, 500.0, 5.0, true),
            Some(SnapZone::CenterThird)
        );
        assert_eq!(
            snap_zone_at_pointer(a, 850.0, 5.0, true),
            Some(SnapZone::RightThird)
        );
    }

    #[test]
    fn pixel_round_trip_stays_proportional_on_window_resize() {
        let small = Rect::new(0.0, 0.0, 800.0, 500.0);
        let large = Rect::new(0.0, 0.0, 1600.0, 1000.0);
        let norm = FloatRect::new(0.25, 0.20, 0.5, 0.6);
        let ps = norm.to_pixels(small);
        let pl = norm.to_pixels(large);
        assert!((pl.w - ps.w * 2.0).abs() < 1e-3);
        assert!((pl.h - ps.h * 2.0).abs() < 1e-3);
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn floating_layer_and_unfocused_dim_overlay_preserve_clicks_and_bounds(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::ui::panes::{PaneId, Workspace};
        use crate::ui::tiles::{unfocused_dim_alpha, unfocused_dim_percent};
        use gpui::{
            Context, InteractiveElement, IntoElement, ParentElement, Render, Styled,
            VisualTestContext, Window, div, px, size,
        };
        use nekoterm_store::settings::AppSettings;

        struct FloatHarness {
            ws: Workspace<()>,
            tiled_id: PaneId,
            float_id: PaneId,
            tiled_clicks: usize,
            float_clicks: usize,
            rendered_floating: usize,
            rendered_dim: usize,
            settings: AppSettings,
        }

        impl Render for FloatHarness {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let vp = window.viewport_size();
                let area = Rect::new(0.0, 0.0, f32::from(vp.width), f32::from(vp.height));
                let tab = &self.ws.tabs[0];
                let total = tab.pane_count();
                let zoomed = tab.zoomed.is_some();
                let active = tab.active;
                let dim_pct = unfocused_dim_percent(&self.settings);
                self.rendered_floating = 0;
                self.rendered_dim = 0;

                let mut root = div().id("float-harness").relative().size_full();
                if let Some(l) = tab.layout.as_ref() {
                    let rects = match tab.zoomed {
                        Some(z) => vec![(z, area)],
                        None => l.rects(area),
                    };
                    for (id, r) in rects {
                        let alpha = unfocused_dim_alpha(dim_pct, total, zoomed, id == active);
                        let mut cell = div()
                            .id(("harness-tiled", id.raw()))
                            .absolute()
                            .left(px(r.x))
                            .top(px(r.y))
                            .w(px(r.w))
                            .h(px(r.h))
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    this.tiled_clicks += 1;
                                    this.ws.activate_pane(id);
                                    cx.notify();
                                }),
                            );
                        if alpha > 0.0 {
                            self.rendered_dim += 1;
                            // Unfocused dim overlay must NOT call `.occlude()`, so clicks reach the pane.
                            cell = cell.child(
                                div()
                                    .id("dim-overlay")
                                    .debug_selector(|| "dim-overlay".into())
                                    .absolute()
                                    .inset_0(),
                            );
                        }
                        root = root.child(cell);
                    }
                }
                if !zoomed {
                    for fp in tab.floating_ordered() {
                        self.rendered_floating += 1;
                        let r = fp.rect.to_pixels(area);
                        let id = fp.pane_id;
                        root = root.child(
                            div()
                                .id("floating-box")
                                .debug_selector(|| "floating-box".into())
                                .occlude()
                                .absolute()
                                .left(px(r.x))
                                .top(px(r.y))
                                .w(px(r.w))
                                .h(px(r.h))
                                .on_mouse_down(
                                    gpui::MouseButton::Left,
                                    cx.listener(move |this, _, _, cx| {
                                        this.float_clicks += 1;
                                        this.ws.activate_pane(id);
                                        cx.notify();
                                    }),
                                ),
                        );
                    }
                }
                root
            }
        }

        let area = Rect::new(0.0, 0.0, 1000.0, 600.0);
        let p1 = PaneId::alloc();
        let p2 = PaneId::alloc();
        let mut ws = Workspace::default();
        ws.push_tab(1, "t".into(), p1, ());
        ws.split_pane(p1, crate::ui::panes::Axis::Horizontal, p2, ())
            .expect("split");
        assert!(ws.float_pane_in(p2, area));
        ws.snap_floating(p2, SnapZone::RightHalf, area);

        let mut settings = AppSettings::default();
        settings.extra.insert(
            crate::ui::tiles::UNFOCUSED_DIM_KEY.into(),
            serde_json::json!(25),
        );

        let (view, cx): (_, &mut VisualTestContext) = cx.add_window_view(|_, _| FloatHarness {
            ws,
            tiled_id: p1,
            float_id: p2,
            tiled_clicks: 0,
            float_clicks: 0,
            rendered_floating: 0,
            rendered_dim: 0,
            settings,
        });
        cx.simulate_resize(size(px(1000.0), px(600.0)));
        cx.run_until_parked();
        cx.update(|w, _| w.refresh());
        cx.run_until_parked();

        // Floating box occupies RightHalf (x=500..1000), tiled pane p1 is unfocused so dim-overlay is drawn.
        let float_bounds = cx.debug_bounds("floating-box").expect("floating box drawn");
        assert!((f32::from(float_bounds.origin.x) - 500.0).abs() < 2.0);
        assert!((f32::from(float_bounds.size.width) - 500.0).abs() < 2.0);
        assert!(cx.debug_bounds("dim-overlay").is_some());
        view.read_with(cx, |h, _| {
            assert_eq!(h.rendered_floating, 1);
            assert_eq!(h.rendered_dim, 1);
        });

        // Clicking on the unfocused dimmed tiled pane passes through the dim overlay and activates p1.
        cx.simulate_mouse_down(
            gpui::point(px(100.0), px(100.0)),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.run_until_parked();
        view.read_with(cx, |h, _| {
            assert_eq!(h.tiled_clicks, 1);
            assert_eq!(h.ws.active_pane_id(), Some(h.tiled_id));
        });

        // Clicking the occluded floating pane hits only the floating pane and focuses p2.
        cx.simulate_mouse_down(
            gpui::point(px(750.0), px(300.0)),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.run_until_parked();
        view.read_with(cx, |h, _| {
            assert_eq!(h.float_clicks, 1);
            assert_eq!(h.tiled_clicks, 1);
            assert_eq!(h.ws.active_pane_id(), Some(h.float_id));
        });

        // Activate and zoom p1: floating overlays and unfocused dim are hidden, and clicks at (750,300) reach p1.
        view.update(cx, |h, cx| {
            h.ws.activate_pane(h.tiled_id);
            assert_eq!(h.ws.toggle_zoom(0), Some(true));
            cx.notify();
        });
        cx.run_until_parked();
        cx.update(|w, _| w.refresh());
        cx.run_until_parked();
        view.read_with(cx, |h, _| {
            assert_eq!(h.rendered_floating, 0);
            assert_eq!(h.rendered_dim, 0);
        });
        cx.simulate_mouse_down(
            gpui::point(px(750.0), px(300.0)),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.run_until_parked();
        view.read_with(cx, |h, _| {
            assert_eq!(h.tiled_clicks, 2);
            assert_eq!(h.float_clicks, 1);
        });
    }

    #[test]
    fn resize_floating_step_grows_and_shrinks_in_all_four_directions() {
        let a = area();
        let (min_w, min_h) = min_float_size(a);
        let start = FloatRect::new(0.2, 0.2, 0.5, 0.5);
        let d = 0.05;

        // Grow right and shrink left.
        let grown_w = resize_floating_step(start, Dir::Right, d, a);
        assert!((grown_w.x - 0.2).abs() < 1e-5);
        assert!((grown_w.w - 0.55).abs() < 1e-5);
        let shrunk_w = resize_floating_step(grown_w, Dir::Left, d, a);
        assert!((shrunk_w.x - 0.2).abs() < 1e-5);
        assert!((shrunk_w.w - 0.50).abs() < 1e-5);

        // Grow down and shrink up.
        let grown_h = resize_floating_step(start, Dir::Down, d, a);
        assert!((grown_h.y - 0.2).abs() < 1e-5);
        assert!((grown_h.h - 0.55).abs() < 1e-5);
        let shrunk_h = resize_floating_step(grown_h, Dir::Up, d, a);
        assert!((shrunk_h.y - 0.2).abs() < 1e-5);
        assert!((shrunk_h.h - 0.50).abs() < 1e-5);

        // When pinned to right/bottom edge (1.0), Right/Down grow by shifting left/top edge.
        let pinned = FloatRect::new(0.5, 0.5, 0.5, 0.5);
        let expanded_left = resize_floating_step(pinned, Dir::Right, d, a);
        assert!((expanded_left.x - 0.45).abs() < 1e-5);
        assert!((expanded_left.w - 0.55).abs() < 1e-5);
        let expanded_up = resize_floating_step(pinned, Dir::Down, d, a);
        assert!((expanded_up.y - 0.45).abs() < 1e-5);
        assert!((expanded_up.h - 0.55).abs() < 1e-5);

        // Shrinking below minimum clamps cleanly at min_w / min_h.
        let tiny = FloatRect::new(0.2, 0.2, min_w, min_h);
        let still_min_w = resize_floating_step(tiny, Dir::Left, d, a);
        assert!((still_min_w.w - min_w).abs() < 1e-5);
        let still_min_h = resize_floating_step(tiny, Dir::Up, d, a);
        assert!((still_min_h.h - min_h).abs() < 1e-5);
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn float_drag_uses_window_mouse_position_not_element_local_offset(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{
            AppContext, Context, DragMoveEvent, InteractiveElement, IntoElement, ParentElement,
            Render, StatefulInteractiveElement, Styled, VisualTestContext, Window, div, px, size,
        };

        #[derive(Clone, Copy)]
        struct TestMoveDrag {
            start_rect: FloatRect,
        }

        #[derive(Clone, Copy)]
        struct TestResizeDrag {
            edge: ResizeEdge,
            start_rect: FloatRect,
        }

        struct Ghost;
        impl Render for Ghost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
            }
        }

        struct DragHarness {
            rect: FloatRect,
            start_rect: FloatRect,
            start_x: f32,
            start_y: f32,
            resizing: Option<ResizeEdge>,
            last_at_offset: Option<(f32, f32)>,
        }

        impl Render for DragHarness {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let vp = window.viewport_size();
                let area = Rect::new(0.0, 0.0, f32::from(vp.width), f32::from(vp.height));
                let r = self.rect.to_pixels(area);
                let this_move = cx.entity();
                let this_res_r = cx.entity();
                let this_res_l = cx.entity();
                let this_area_m = cx.entity();
                let this_area_r = cx.entity();

                div()
                    .id("drag-area")
                    .relative()
                    .size_full()
                    .on_drag_move::<TestMoveDrag>(
                        move |ev: &DragMoveEvent<TestMoveDrag>, window, cx| {
                            let vp = window.viewport_size();
                            let aw = f32::from(vp.width).max(1.0);
                            let ah = f32::from(vp.height).max(1.0);
                            let area = Rect::new(0.0, 0.0, aw, ah);
                            let (min_w, min_h) = min_float_size(area);
                            let x = f32::from(ev.event.position.x);
                            let y = f32::from(ev.event.position.y);
                            this_area_m.update(cx, |h, cx| {
                                let dx = (x - h.start_x) / aw;
                                let dy = (y - h.start_y) / ah;
                                h.rect = move_rect(h.start_rect, dx, dy, min_w, min_h);
                                cx.notify();
                            });
                        },
                    )
                    .on_drag_move::<TestResizeDrag>(
                        move |ev: &DragMoveEvent<TestResizeDrag>, window, cx| {
                            let vp = window.viewport_size();
                            let aw = f32::from(vp.width).max(1.0);
                            let ah = f32::from(vp.height).max(1.0);
                            let area = Rect::new(0.0, 0.0, aw, ah);
                            let (min_w, min_h) = min_float_size(area);
                            let x = f32::from(ev.event.position.x);
                            let y = f32::from(ev.event.position.y);
                            this_area_r.update(cx, |h, cx| {
                                if let Some(edge) = h.resizing {
                                    let dx = (x - h.start_x) / aw;
                                    let dy = (y - h.start_y) / ah;
                                    h.rect = resize_rect(h.start_rect, edge, dx, dy, min_w, min_h);
                                    cx.notify();
                                }
                            });
                        },
                    )
                    .child(
                        div()
                            .id("float-pane")
                            .absolute()
                            .left(px(r.x))
                            .top(px(r.y))
                            .w(px(r.w))
                            .h(px(r.h))
                            .child(
                                div()
                                    .id("float-header")
                                    .absolute()
                                    .top_0()
                                    .left_0()
                                    .right_0()
                                    .h(px(24.0))
                                    .on_drag(
                                        TestMoveDrag {
                                            start_rect: self.rect,
                                        },
                                        move |d, at, window, cx| {
                                            let pos = window.mouse_position();
                                            this_move.update(cx, |h, _| {
                                                h.resizing = None;
                                                h.start_rect = d.start_rect;
                                                h.start_x = f32::from(pos.x);
                                                h.start_y = f32::from(pos.y);
                                                h.last_at_offset =
                                                    Some((f32::from(at.x), f32::from(at.y)));
                                            });
                                            cx.new(|_| Ghost)
                                        },
                                    ),
                            )
                            .child(
                                div()
                                    .id("resize-right")
                                    .absolute()
                                    .right_0()
                                    .top(px(24.0))
                                    .bottom_0()
                                    .w(px(8.0))
                                    .on_drag(
                                        TestResizeDrag {
                                            edge: ResizeEdge::Right,
                                            start_rect: self.rect,
                                        },
                                        move |d, _at, window, cx| {
                                            let pos = window.mouse_position();
                                            this_res_r.update(cx, |h, _| {
                                                h.resizing = Some(d.edge);
                                                h.start_rect = d.start_rect;
                                                h.start_x = f32::from(pos.x);
                                                h.start_y = f32::from(pos.y);
                                            });
                                            cx.new(|_| Ghost)
                                        },
                                    ),
                            )
                            .child(
                                div()
                                    .id("resize-left")
                                    .absolute()
                                    .left_0()
                                    .top(px(24.0))
                                    .bottom_0()
                                    .w(px(8.0))
                                    .on_drag(
                                        TestResizeDrag {
                                            edge: ResizeEdge::Left,
                                            start_rect: self.rect,
                                        },
                                        move |d, _at, window, cx| {
                                            let pos = window.mouse_position();
                                            this_res_l.update(cx, |h, _| {
                                                h.resizing = Some(d.edge);
                                                h.start_rect = d.start_rect;
                                                h.start_x = f32::from(pos.x);
                                                h.start_y = f32::from(pos.y);
                                            });
                                            cx.new(|_| Ghost)
                                        },
                                    ),
                            ),
                    )
            }
        }

        let start = FloatRect::new(0.4, 0.5, 0.3, 0.3);
        let (view, cx): (_, &mut VisualTestContext) = cx.add_window_view(|_, _| DragHarness {
            rect: start,
            start_rect: start,
            start_x: 0.0,
            start_y: 0.0,
            resizing: None,
            last_at_offset: None,
        });
        cx.simulate_resize(size(px(1000.0), px(600.0)));
        cx.run_until_parked();
        cx.update(|w, _| w.refresh());
        cx.run_until_parked();

        // Pane is at (400, 300) size (300, 180). Press inside header at (420, 310),
        // cross drag threshold cleanly to trigger `on_drag`, then move +20x, +10y.
        cx.simulate_mouse_down(
            gpui::point(px(400.0), px(300.0)),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.simulate_mouse_move(
            gpui::point(px(400.0), px(300.0)),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.run_until_parked();
        // Move past GPUI's drag threshold (~2-4px) to start the drag at a known start point.
        cx.simulate_mouse_move(
            gpui::point(px(404.0), px(300.0)),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.run_until_parked();
        let (sx, sy) = view.read_with(cx, |h, _| (h.start_x, h.start_y));
        assert!(
            (sx - 404.0).abs() < 1.0 && (sy - 300.0).abs() < 1.0,
            "start_x/y must use window.mouse_position() (~404, 300), not element-local `at`: got ({sx}, {sy})"
        );
        cx.simulate_mouse_move(
            gpui::point(px(sx + 20.0), px(sy + 10.0)),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.simulate_mouse_up(
            gpui::point(px(sx + 20.0), px(sy + 10.0)),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.run_until_parked();
        view.read_with(cx, |h, _| {
            assert!(
                (h.rect.x - (0.4 + 20.0 / 1000.0)).abs() < 1e-4,
                "expected x = 0.42, got {}",
                h.rect.x
            );
            assert!(
                (h.rect.y - (0.5 + 10.0 / 600.0)).abs() < 1e-4,
                "expected y = {}, got {}",
                0.5 + 10.0 / 600.0,
                h.rect.y
            );
            assert!((h.rect.w - 0.3).abs() < 1e-4);
            assert!((h.rect.h - 0.3).abs() < 1e-4);
        });

        // Reset to (400, 300) size (300, 180) and resize right edge by +20px.
        view.update(cx, |h, cx| {
            h.rect = start;
            cx.notify();
        });
        cx.run_until_parked();
        cx.update(|w, _| w.refresh());
        cx.run_until_parked();
        cx.simulate_mouse_down(
            gpui::point(px(697.0), px(380.0)),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.simulate_mouse_move(
            gpui::point(px(701.0), px(380.0)),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.run_until_parked();
        let rsx = view.read_with(cx, |h, _| h.start_x);
        cx.simulate_mouse_move(
            gpui::point(px(rsx + 20.0), px(380.0)),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.simulate_mouse_up(
            gpui::point(px(rsx + 20.0), px(380.0)),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.run_until_parked();
        view.read_with(cx, |h, _| {
            assert!(
                (h.rect.w - 0.32).abs() < 1e-4,
                "right resize +20px should grow width to 0.32, got {}",
                h.rect.w
            );
        });

        // Resize left edge by +20px (shrinks width by 20px without collapsing).
        view.update(cx, |h, cx| {
            h.rect = start;
            cx.notify();
        });
        cx.run_until_parked();
        cx.update(|w, _| w.refresh());
        cx.run_until_parked();
        cx.simulate_mouse_down(
            gpui::point(px(403.0), px(380.0)),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.simulate_mouse_move(
            gpui::point(px(407.0), px(380.0)),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.run_until_parked();
        let lsx = view.read_with(cx, |h, _| h.start_x);
        cx.simulate_mouse_move(
            gpui::point(px(lsx + 20.0), px(380.0)),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.simulate_mouse_up(
            gpui::point(px(lsx + 20.0), px(380.0)),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.run_until_parked();
        view.read_with(cx, |h, _| {
            assert!(
                (h.rect.x - 0.42).abs() < 1e-4 && (h.rect.w - 0.28).abs() < 1e-4,
                "left resize +20px should yield x=0.42, w=0.28, got ({}, {})",
                h.rect.x,
                h.rect.w
            );
        });
    }
}
