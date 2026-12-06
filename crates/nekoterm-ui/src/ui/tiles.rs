//! Geometry of a tab's tiled tree: where each pane and divider sits in an area, which pane is
//! next to which, and how a divider moves. Pure functions over [`Layout`], unit tested without a
//! window. The renderer, the keyboard actions and the divider drag all read the same numbers, so
//! what is drawn is what the actions reason about.
//!
//! Units are logical pixels. A split with `n` children spends `(n - 1) * DIVIDER` on dividers and
//! shares the rest by ratio. A pane never gets less than [`MIN_PANE_W`] x [`MIN_PANE_H`] from a
//! split, a resize or a drag (a subtree's minimum is the sum of its children's along its own axis
//! and the largest of them across it). The ratios are what the user chose; when the area shrinks
//! (the window, a divider further out) a pane that would fall below its minimum is held at it and
//! the others give up the difference. When the minima do not fit at all the ratios stand as they
//! are, and the terminal inside keeps its own smallest grid.

use super::panes::{Axis, Layout, PaneId};

/// Thickness of the divider between two panes (the same as the sidebar's grip).
pub const DIVIDER: f32 = super::split::GRIP_WIDTH;
/// Smallest pane width and height a split, resize or drag leaves (20 columns, 5 rows plus padding).
pub const MIN_PANE_W: f32 = 200.0;
pub const MIN_PANE_H: f32 = 100.0;

const EPS: f32 = 0.5;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect { x, y, w, h }
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    fn start(&self, axis: Axis) -> f32 {
        match axis {
            Axis::Horizontal => self.x,
            Axis::Vertical => self.y,
        }
    }
    fn extent(&self, axis: Axis) -> f32 {
        match axis {
            Axis::Horizontal => self.w,
            Axis::Vertical => self.h,
        }
    }
    fn slice(&self, axis: Axis, from: f32, len: f32) -> Rect {
        match axis {
            Axis::Horizontal => Rect::new(from, self.y, len, self.h),
            Axis::Vertical => Rect::new(self.x, from, self.w, len),
        }
    }
}

/// A direction on the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Dir {
    Left,
    Right,
    Up,
    Down,
}

impl Dir {
    /// The axis along which this direction moves.
    pub fn axis(self) -> Axis {
        match self {
            Dir::Left | Dir::Right => Axis::Horizontal,
            Dir::Up | Dir::Down => Axis::Vertical,
        }
    }
    fn forward(self) -> bool {
        matches!(self, Dir::Right | Dir::Down)
    }
}

/// Where keyboard focus goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FocusTarget {
    Toward(Dir),
    /// The next pane in layout order (left to right, top to bottom), wrapping.
    Next,
    Previous,
}

/// Which way a split goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SplitDirection {
    /// The new pane sits to the right (children side by side).
    Right,
    /// The new pane sits below.
    Down,
    /// Along the longer edge of the pane being split: right when it is at least as wide as tall.
    Auto,
}

impl SplitDirection {
    pub fn axis(self, pane: Rect) -> Axis {
        match self {
            SplitDirection::Right => Axis::Horizontal,
            SplitDirection::Down => Axis::Vertical,
            SplitDirection::Auto => {
                if pane.w >= pane.h {
                    Axis::Horizontal
                } else {
                    Axis::Vertical
                }
            }
        }
    }
}

fn min_for(axis: Axis) -> f32 {
    match axis {
        Axis::Horizontal => MIN_PANE_W,
        Axis::Vertical => MIN_PANE_H,
    }
}

/// Is there room to cut a pane of this size in two along `axis` (both halves at least the minimum)?
pub fn can_split(pane: Rect, axis: Axis) -> bool {
    (pane.extent(axis) - DIVIDER) / 2.0 >= min_for(axis) - EPS
}

/// The least extent a subtree can have along `axis`.
pub fn min_extent(l: &Layout, axis: Axis) -> f32 {
    match l {
        Layout::Leaf(_) => min_for(axis),
        Layout::Split { axis: a, children } => {
            let mins = children.iter().map(|(c, _)| min_extent(c, axis));
            if *a == axis {
                mins.sum::<f32>() + DIVIDER * children.len().saturating_sub(1) as f32
            } else {
                mins.fold(min_for(axis), f32::max)
            }
        }
    }
}

/// Keep `a` (one side of a divider) between its minimum and what leaves the other side its own,
/// out of `pair` pixels shared by both. When both minima cannot be met the pair is split evenly.
pub fn clamp_pair(want: f32, pair: f32, min_a: f32, min_b: f32) -> f32 {
    if !want.is_finite() || !pair.is_finite() || min_a + min_b > pair {
        return (pair / 2.0).max(0.0);
    }
    want.clamp(min_a, pair - min_b)
}

/// Pixel sizes of the children of a split of `extent` along `axis` (its own axis). Ratios give
/// the sizes; a child that would fall below its minimum is held at it and the others give up the
/// difference in proportion to what they have above theirs. When the minima do not fit at all the
/// ratios stand as they are.
fn sizes(children: &[(Layout, f32)], extent: f32, axis: Axis) -> Vec<f32> {
    let n = children.len();
    let avail = (extent - DIVIDER * n.saturating_sub(1) as f32).max(0.0);
    let sum: f32 = children.iter().map(|(_, r)| *r).sum();
    if !(sum.is_finite() && sum > 0.0) {
        return vec![avail / n.max(1) as f32; n];
    }
    let mut sz: Vec<f32> = children.iter().map(|(_, r)| avail * r / sum).collect();
    let mins: Vec<f32> = children.iter().map(|(c, _)| min_extent(c, axis)).collect();
    if mins.iter().sum::<f32>() > avail {
        return sz;
    }
    let deficit: f32 = sz.iter().zip(&mins).map(|(s, m)| (m - s).max(0.0)).sum();
    if deficit <= 0.001 {
        return sz;
    }
    let spare: f32 = sz.iter().zip(&mins).map(|(s, m)| (s - m).max(0.0)).sum();
    for (s, m) in sz.iter_mut().zip(&mins) {
        if *s < *m {
            *s = *m;
        } else if spare > 0.0 {
            *s -= deficit * (*s - *m) / spare;
        }
    }
    sz
}

/// A divider between child `index` and child `index + 1` of the split reached by `path`. Its
/// identity is the pair of panes on its two sides (`before`: the last pane of the child before it,
/// `after`: the first pane of the child after it): a path and an index name a place in the tree,
/// which changes when a pane closes, while the pair names the divider (see `find_divider`).
#[derive(Clone, Debug, PartialEq)]
pub struct Divider {
    pub before: PaneId,
    pub after: PaneId,
    pub path: Vec<usize>,
    pub index: usize,
    pub axis: Axis,
    pub rect: Rect,
}

/// One split on the way from the root to a pane.
struct Link {
    path: Vec<usize>,
    axis: Axis,
    /// Which child of this split holds the pane.
    idx: usize,
    n: usize,
    rect: Rect,
}

impl Layout {
    fn walk(&self, area: Rect, path: &mut Vec<usize>, f: &mut dyn FnMut(&Layout, Rect, &[usize])) {
        f(self, area, path);
        if let Layout::Split { axis, children } = self {
            let sz = sizes(children, area.extent(*axis), *axis);
            let mut pos = area.start(*axis);
            for (i, ((c, _), s)) in children.iter().zip(sz).enumerate() {
                path.push(i);
                c.walk(area.slice(*axis, pos, s), path, f);
                path.pop();
                pos += s + DIVIDER;
            }
        }
    }

    /// Every pane's rectangle in `area`, in layout order.
    pub fn rects(&self, area: Rect) -> Vec<(PaneId, Rect)> {
        let mut out = Vec::new();
        self.walk(area, &mut Vec::new(), &mut |n, r, _| {
            if let Layout::Leaf(id) = n {
                out.push((*id, r));
            }
        });
        out
    }

    pub fn rect_of(&self, area: Rect, id: PaneId) -> Option<Rect> {
        self.rects(area)
            .into_iter()
            .find(|(p, _)| *p == id)
            .map(|(_, r)| r)
    }

    /// Every divider in `area`.
    pub fn dividers(&self, area: Rect) -> Vec<Divider> {
        let mut out = Vec::new();
        self.walk(area, &mut Vec::new(), &mut |n, r, path| {
            if let Layout::Split { axis, children } = n {
                let sz = sizes(children, r.extent(*axis), *axis);
                let mut pos = r.start(*axis);
                for (i, s) in sz.iter().enumerate().take(children.len() - 1) {
                    pos += s;
                    out.push(Divider {
                        before: children[i].0.last_leaf(),
                        after: children[i + 1].0.first_leaf(),
                        path: path.to_vec(),
                        index: i,
                        axis: *axis,
                        rect: r.slice(*axis, pos, DIVIDER),
                    });
                    pos += DIVIDER;
                }
            }
        });
        out
    }

    /// The divider between these two panes as the tree is now, or None when there is none (one of
    /// them closed, or they are no longer neighbours across a divider).
    pub fn find_divider(&self, area: Rect, before: PaneId, after: PaneId) -> Option<Divider> {
        self.dividers(area)
            .into_iter()
            .find(|d| d.before == before && d.after == after)
    }

    fn node_rect(&self, area: Rect, path: &[usize]) -> Option<Rect> {
        let mut found = None;
        self.walk(area, &mut Vec::new(), &mut |_, r, p| {
            if p == path {
                found = Some(r);
            }
        });
        found
    }

    fn node_at_mut(&mut self, path: &[usize]) -> Option<&mut Layout> {
        match path.split_first() {
            None => Some(self),
            Some((i, rest)) => match self {
                Layout::Split { children, .. } => children.get_mut(*i)?.0.node_at_mut(rest),
                Layout::Leaf(_) => None,
            },
        }
    }

    fn chain_to(&self, area: Rect, id: PaneId) -> Vec<Link> {
        let mut links = Vec::new();
        self.walk(area, &mut Vec::new(), &mut |n, r, path| {
            if let Layout::Split { axis, children } = n
                && let Some(idx) = children.iter().position(|(c, _)| c.contains(id))
            {
                links.push(Link {
                    path: path.to_vec(),
                    axis: *axis,
                    idx,
                    n: children.len(),
                    rect: r,
                });
            }
        });
        // `walk` visits parents before children: root first.
        links
    }

    /// Give child `i` of the split at `path` `want` pixels, taking from or giving to child `i + 1`,
    /// within both minima. True when the ratios changed.
    fn set_boundary(&mut self, area: Rect, path: &[usize], i: usize, want: f32) -> bool {
        let Some(rect) = self.node_rect(area, path) else {
            return false;
        };
        let Some(Layout::Split { axis, children }) = self.node_at_mut(path) else {
            return false;
        };
        if i + 1 >= children.len() {
            return false;
        }
        let axis = *axis;
        let mut sz = sizes(children, rect.extent(axis), axis);
        let avail: f32 = sz.iter().sum();
        if avail <= 0.0 {
            return false;
        }
        let pair = sz[i] + sz[i + 1];
        let a = clamp_pair(
            want,
            pair,
            min_extent(&children[i].0, axis),
            min_extent(&children[i + 1].0, axis),
        );
        if (a - sz[i]).abs() < 0.01 {
            return false;
        }
        sz[i] = a;
        sz[i + 1] = pair - a;
        for ((_, r), s) in children.iter_mut().zip(&sz) {
            *r = s / avail;
        }
        true
    }

    /// Move the divider `index` of the split at `path` to the pointer position `pos` (absolute,
    /// along the split's axis). True when something changed.
    pub fn drag_divider(&mut self, area: Rect, path: &[usize], index: usize, pos: f32) -> bool {
        let Some(rect) = self.node_rect(area, path) else {
            return false;
        };
        let Some(Layout::Split { axis, children }) = self.node_at_mut(path) else {
            return false;
        };
        let axis = *axis;
        let sz = sizes(children, rect.extent(axis), axis);
        let before: f32 =
            sz.iter().take(index).sum::<f32>() + DIVIDER * index as f32 + rect.start(axis);
        self.set_boundary(area, path, index, pos - before - DIVIDER / 2.0)
    }

    /// Resize `pane` toward `dir` by `step_pct` percent of the split it sits in. The pane's edge on
    /// that side moves out (the pane grows); a pane with no neighbour that way moves its opposite
    /// edge in that direction instead (it shrinks). True when something changed.
    pub fn resize(&mut self, area: Rect, pane: PaneId, dir: Dir, step_pct: f32) -> bool {
        let axis = dir.axis();
        let chain: Vec<Link> = self
            .chain_to(area, pane)
            .into_iter()
            .filter(|l| l.axis == axis)
            .collect();
        let fwd = dir.forward();
        // Growing first (the nearest split with a neighbour that way), shrinking as the fallback.
        let grow = chain
            .iter()
            .rev()
            .find(|l| if fwd { l.idx + 1 < l.n } else { l.idx > 0 })
            .map(|l| (l, if fwd { l.idx } else { l.idx - 1 }));
        let shrink = || {
            chain
                .iter()
                .rev()
                .find(|l| if fwd { l.idx > 0 } else { l.idx + 1 < l.n })
                .map(|l| (l, if fwd { l.idx - 1 } else { l.idx }))
        };
        let Some((link, i)) = grow.or_else(shrink) else {
            return false;
        };
        let delta = link.rect.extent(axis) * step_pct / 100.0 * if fwd { 1.0 } else { -1.0 };
        let (path, rect) = (link.path.clone(), link.rect);
        let Some(Layout::Split { children, .. }) = self.node_at_mut(&path) else {
            return false;
        };
        let cur = sizes(children, rect.extent(axis), axis)[i];
        self.set_boundary(area, &path, i, cur + delta)
    }

    /// The pane focus goes to from `from`, or None when there is none that way.
    pub fn pick_focus(&self, area: Rect, from: PaneId, to: FocusTarget) -> Option<PaneId> {
        match to {
            FocusTarget::Toward(dir) => neighbour(&self.rects(area), from, dir),
            FocusTarget::Next | FocusTarget::Previous => {
                let leaves = self.leaves();
                if leaves.len() < 2 {
                    return None;
                }
                let i = leaves.iter().position(|l| *l == from)?;
                let n = leaves.len();
                let j = if to == FocusTarget::Next {
                    (i + 1) % n
                } else {
                    (i + n - 1) % n
                };
                leaves.get(j).copied()
            }
        }
    }
}

/// The pane next to `from` in direction `dir`: the nearest one that overlaps `from`'s edge on that
/// side, the one with the larger overlap when two are equally near, the earlier in layout order
/// when still tied. None when `from` is at the edge.
pub fn neighbour(rects: &[(PaneId, Rect)], from: PaneId, dir: Dir) -> Option<PaneId> {
    let f = rects.iter().find(|(p, _)| *p == from)?.1;
    let mut best: Option<(f32, f32, PaneId)> = None;
    for (id, r) in rects.iter().filter(|(p, _)| *p != from) {
        let (gap, overlap) = match dir {
            Dir::Right => (r.x - f.right(), span(f.y, f.bottom(), r.y, r.bottom())),
            Dir::Left => (f.x - r.right(), span(f.y, f.bottom(), r.y, r.bottom())),
            Dir::Down => (r.y - f.bottom(), span(f.x, f.right(), r.x, r.right())),
            Dir::Up => (f.y - r.bottom(), span(f.x, f.right(), r.x, r.right())),
        };
        if gap < -EPS || overlap <= EPS {
            continue;
        }
        let better = match best {
            None => true,
            Some((g, o, _)) => gap < g - EPS || ((gap - g).abs() <= EPS && overlap > o + EPS),
        };
        if better {
            best = Some((gap, overlap, *id));
        }
    }
    best.map(|(_, _, id)| id)
}

fn span(a0: f32, a1: f32, b0: f32, b1: f32) -> f32 {
    a1.min(b1) - a0.max(b0)
}

/// Settings key and readability cap for unfocused pane dimming (`0..=50` percent).
pub const UNFOCUSED_DIM_KEY: &str = "ui.unfocused_pane_dim";
pub const MAX_UNFOCUSED_DIM_PCT: u8 = 50;

/// Configured unfocused-pane dim percentage clamped to `0..=50`. Absent means `0` (off).
pub fn unfocused_dim_percent(s: &nekoterm_store::settings::AppSettings) -> u8 {
    s.extra
        .get(UNFOCUSED_DIM_KEY)
        .and_then(|v| v.as_u64())
        .map_or(0, |v| v.min(u64::from(MAX_UNFOCUSED_DIM_PCT)) as u8)
}

/// Overlay alpha (`0.0..=0.50`) for dimming an unfocused pane. Returns `0.0` when dimming is off,
/// when the tab has fewer than 2 panes, when the tab is zoomed, or for the active pane.
pub fn unfocused_dim_alpha(dim_pct: u8, pane_count: usize, zoomed: bool, is_active: bool) -> f32 {
    if pane_count < 2 || zoomed || is_active || dim_pct == 0 {
        return 0.0;
    }
    f32::from(dim_pct.min(MAX_UNFOCUSED_DIM_PCT)) / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(n: usize) -> Vec<PaneId> {
        (0..n).map(|_| PaneId::alloc()).collect()
    }
    fn area() -> Rect {
        Rect::new(10.0, 20.0, 1000.0, 700.0)
    }
    fn two(axis: Axis) -> (Layout, Vec<PaneId>) {
        let p = ids(2);
        let mut l = Layout::Leaf(p[0]);
        assert!(l.split_leaf(p[0], axis, p[1]));
        (l, p)
    }
    fn width(l: &Layout, id: PaneId) -> f32 {
        l.rect_of(area(), id).map_or(0.0, |r| r.w)
    }

    #[test]
    fn two_panes_share_the_area_around_one_divider() {
        let (l, p) = two(Axis::Horizontal);
        let r = l.rects(area());
        assert_eq!(r.len(), 2);
        assert!((r[0].1.w - 497.5).abs() < 0.01 && (r[1].1.w - 497.5).abs() < 0.01);
        assert!((r[1].1.x - (r[0].1.right() + DIVIDER)).abs() < 0.01);
        assert_eq!(r[0].1.h, 700.0);
        let d = l.dividers(area());
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].rect, Rect::new(507.5, 20.0, DIVIDER, 700.0));
        assert_eq!(r[0].0, p[0]);
    }

    #[test]
    fn rectangles_and_dividers_tile_the_area_exactly() {
        // a | (b over c over d), with d split again from c: no gap and no overlap.
        let p = ids(4);
        let mut l = Layout::Leaf(p[0]);
        l.split_leaf(p[0], Axis::Horizontal, p[1]);
        l.split_leaf(p[1], Axis::Vertical, p[2]);
        l.split_leaf(p[2], Axis::Horizontal, p[3]);
        let a = area();
        let covered: f32 = l.rects(a).iter().map(|(_, r)| r.w * r.h).sum::<f32>()
            + l.dividers(a)
                .iter()
                .map(|d| d.rect.w * d.rect.h)
                .sum::<f32>();
        assert!((covered - a.w * a.h).abs() < 1.0, "{covered}");
    }

    #[test]
    fn splitting_needs_room_for_two_minimum_panes() {
        let wide = Rect::new(0.0, 0.0, 2.0 * MIN_PANE_W + DIVIDER, 500.0);
        assert!(can_split(wide, Axis::Horizontal));
        let narrow = Rect::new(0.0, 0.0, 2.0 * MIN_PANE_W + DIVIDER - 2.0, 500.0);
        assert!(!can_split(narrow, Axis::Horizontal));
        assert!(can_split(narrow, Axis::Vertical));
        let short = Rect::new(0.0, 0.0, 900.0, MIN_PANE_H * 2.0);
        assert!(!can_split(short, Axis::Vertical));
    }

    #[test]
    fn auto_follows_the_longer_edge() {
        let wide = Rect::new(0.0, 0.0, 800.0, 400.0);
        let tall = Rect::new(0.0, 0.0, 400.0, 800.0);
        let square = Rect::new(0.0, 0.0, 400.0, 400.0);
        assert_eq!(SplitDirection::Auto.axis(wide), Axis::Horizontal);
        assert_eq!(SplitDirection::Auto.axis(tall), Axis::Vertical);
        assert_eq!(SplitDirection::Auto.axis(square), Axis::Horizontal);
        assert_eq!(SplitDirection::Right.axis(tall), Axis::Horizontal);
        assert_eq!(SplitDirection::Down.axis(wide), Axis::Vertical);
    }

    #[test]
    fn a_ratio_is_clamped_so_both_sides_keep_the_minimum() {
        assert_eq!(clamp_pair(300.0, 800.0, 200.0, 200.0), 300.0);
        assert_eq!(clamp_pair(50.0, 800.0, 200.0, 200.0), 200.0);
        assert_eq!(clamp_pair(790.0, 800.0, 200.0, 200.0), 600.0);
        // Both minima cannot be met: share evenly. Garbage: share evenly.
        assert_eq!(clamp_pair(10.0, 300.0, 200.0, 200.0), 150.0);
        assert_eq!(clamp_pair(f32::NAN, 800.0, 200.0, 200.0), 400.0);
    }

    #[test]
    fn dragging_a_divider_follows_the_pointer_and_stops_at_the_minimum() {
        let (mut l, p) = two(Axis::Horizontal);
        let a = area();
        // Pointer at x = 410: the divider's centre is there.
        assert!(l.drag_divider(a, &[], 0, 410.0));
        let w0 = width(&l, p[0]);
        assert!((w0 - (410.0 - a.x - DIVIDER / 2.0)).abs() < 0.01, "{w0}");
        assert!((w0 + width(&l, p[1]) + DIVIDER - a.w).abs() < 0.01);
        // Far left: the left pane keeps its minimum.
        l.drag_divider(a, &[], 0, -500.0);
        assert!((width(&l, p[0]) - MIN_PANE_W).abs() < 0.01);
        // Far right: the right pane keeps its minimum.
        l.drag_divider(a, &[], 0, 5000.0);
        assert!((width(&l, p[1]) - MIN_PANE_W).abs() < 0.01);
        // A path or index that no longer exists is ignored.
        assert!(!l.drag_divider(a, &[3], 0, 400.0));
        assert!(!l.drag_divider(a, &[], 5, 400.0));
        l.check().expect("still valid");
    }

    #[test]
    fn a_nested_subtree_keeps_its_own_minimum_when_its_neighbour_is_dragged() {
        // [a | b | d] with c stacked under b: every divider, every position.
        let p = ids(4);
        let mut l = Layout::Leaf(p[0]);
        l.split_leaf(p[0], Axis::Horizontal, p[1]);
        l.split_leaf(p[1], Axis::Vertical, p[2]);
        l.split_leaf(p[1], Axis::Horizontal, p[3]);
        l.check().expect("valid");
        let a = area();
        for pos in [-100.0, 100.0, 300.0, 600.0, 900.0, 5000.0] {
            for d in l.dividers(a) {
                l.drag_divider(a, &d.path, d.index, pos);
                for (_, r) in l.rects(a) {
                    assert!(r.w >= MIN_PANE_W - 0.01, "{pos} {d:?}: {r:?}");
                    assert!(r.h >= MIN_PANE_H - 0.01, "{pos} {d:?}: {r:?}");
                }
            }
        }
        l.check().expect("valid");
    }

    #[test]
    fn a_divider_is_found_by_the_panes_beside_it_not_by_its_place_in_the_tree() {
        let p = ids(3);
        let mut l = Layout::Leaf(p[0]);
        l.split_leaf(p[0], Axis::Horizontal, p[1]);
        l.split_leaf(p[1], Axis::Horizontal, p[2]);
        let a = area();
        let d = l.find_divider(a, p[1], p[2]).expect("between b and c");
        assert_eq!((d.path.clone(), d.index), (vec![], 1));
        // The first pane closes: the same divider is now the first one of the split.
        l.remove(p[0]);
        let d2 = l.find_divider(a, p[1], p[2]).expect("still there");
        assert_eq!((d2.path.clone(), d2.index), (vec![], 0));
        // A stale identity finds nothing, so a drag that still carries it moves nothing.
        assert!(l.find_divider(a, p[0], p[1]).is_none());
        let before = l.clone();
        if let Some(d) = l.find_divider(a, p[0], p[1]) {
            l.drag_divider(a, &d.path, d.index, 300.0);
        }
        assert_eq!(l, before);
        // Panes that are not directly across one divider are not a divider.
        let mut three = Layout::Leaf(p[0]);
        three.split_leaf(p[0], Axis::Horizontal, p[1]);
        three.split_leaf(p[1], Axis::Horizontal, p[2]);
        assert!(three.find_divider(a, p[0], p[2]).is_none());
    }

    #[test]
    fn a_shrinking_area_holds_every_pane_at_its_minimum_while_that_fits() {
        let p = ids(3);
        let mut l = Layout::Leaf(p[0]);
        l.split_leaf(p[0], Axis::Horizontal, p[1]);
        l.split_leaf(p[1], Axis::Horizontal, p[2]);
        // Ratios 0.5 / 0.25 / 0.25 in a 640 px wide area: raw sizes 315 / 157 / 157.
        let narrow = Rect::new(0.0, 0.0, 640.0, 500.0);
        let r = l.rects(narrow);
        for (_, rect) in &r {
            assert!(rect.w >= MIN_PANE_W - 0.01, "{rect:?}");
        }
        let total: f32 = r.iter().map(|(_, x)| x.w).sum::<f32>() + 2.0 * DIVIDER;
        assert!((total - 640.0).abs() < 0.01, "{total}");
        // Too narrow for three minimum panes: the ratios stand and nothing panics.
        let tiny = Rect::new(0.0, 0.0, 300.0, 500.0);
        let r = l.rects(tiny);
        assert_eq!(r.len(), 3);
        assert!(r.iter().all(|(_, x)| x.w.is_finite() && x.w >= 0.0));
    }

    #[test]
    fn keyboard_resize_grows_toward_a_neighbour_and_shrinks_at_the_edge() {
        let (mut l, p) = two(Axis::Horizontal);
        let a = area();
        let before = width(&l, p[0]);
        // p[0] has a neighbour on its right: "resize right" grows it by 5% of the split.
        assert!(l.resize(a, p[0], Dir::Right, 5.0));
        let grown = width(&l, p[0]);
        assert!((grown - before - 50.0).abs() < 0.5, "{before} {grown}");
        // "Resize left" on p[0] (nothing on its left) moves the right divider left: it shrinks.
        assert!(l.resize(a, p[0], Dir::Left, 5.0));
        assert!((width(&l, p[0]) - before).abs() < 0.5);
        // On p[1], "resize left" grows it (its left edge moves left).
        let w1 = width(&l, p[1]);
        assert!(l.resize(a, p[1], Dir::Left, 5.0));
        assert!(width(&l, p[1]) > w1);
        // A direction across the split's axis has nothing to move.
        assert!(!l.resize(a, p[0], Dir::Down, 5.0));
        // A single pane cannot be resized.
        let mut one = Layout::Leaf(p[0]);
        assert!(!one.resize(a, p[0], Dir::Right, 5.0));
        // Repeated growth stops at the other pane's minimum and then reports no change.
        let mut guard = 0;
        while l.resize(a, p[0], Dir::Right, 5.0) {
            guard += 1;
            assert!(guard < 100, "must converge");
        }
        assert!((width(&l, p[1]) - MIN_PANE_W).abs() < 0.5);
        l.check().expect("valid");
    }

    #[test]
    fn resize_uses_the_nearest_split_that_has_a_neighbour_that_way() {
        // [a | [b / c]]: resizing c to the left moves the outer divider (c has no left sibling
        // in its own vertical split), growing c's column.
        let p = ids(3);
        let mut l = Layout::Leaf(p[0]);
        l.split_leaf(p[0], Axis::Horizontal, p[1]);
        l.split_leaf(p[1], Axis::Vertical, p[2]);
        let a = area();
        let (wa, wc) = (width(&l, p[0]), width(&l, p[2]));
        assert!(l.resize(a, p[2], Dir::Left, 5.0));
        assert!(width(&l, p[0]) < wa && width(&l, p[2]) > wc);
        assert_eq!(width(&l, p[1]), width(&l, p[2]), "the column moves as one");
        // Resizing c down: nothing is below it; its top edge moves down and it shrinks.
        let hc = l.rect_of(a, p[2]).map_or(0.0, |r| r.h);
        assert!(l.resize(a, p[2], Dir::Down, 5.0));
        assert!(l.rect_of(a, p[2]).map_or(0.0, |r| r.h) < hc);
    }

    #[test]
    fn neighbours_by_direction() {
        // a | (b over c)
        let p = ids(3);
        let mut l = Layout::Leaf(p[0]);
        l.split_leaf(p[0], Axis::Horizontal, p[1]);
        l.split_leaf(p[1], Axis::Vertical, p[2]);
        let r = l.rects(area());
        assert_eq!(
            neighbour(&r, p[0], Dir::Right),
            Some(p[1]),
            "the first (top) one wins a tie"
        );
        assert_eq!(neighbour(&r, p[1], Dir::Left), Some(p[0]));
        assert_eq!(neighbour(&r, p[2], Dir::Left), Some(p[0]));
        assert_eq!(neighbour(&r, p[1], Dir::Down), Some(p[2]));
        assert_eq!(neighbour(&r, p[2], Dir::Up), Some(p[1]));
        assert_eq!(neighbour(&r, p[0], Dir::Left), None);
        assert_eq!(neighbour(&r, p[0], Dir::Up), None);
        assert_eq!(neighbour(&r, p[2], Dir::Down), None);
        assert_eq!(neighbour(&r, PaneId::alloc(), Dir::Left), None);
    }

    #[test]
    fn the_larger_overlap_wins_when_neighbours_are_equally_near() {
        // Right column [a over b] with a shorter than b; left pane c spans both.
        let p = ids(3);
        let mut l = Layout::Leaf(p[2]);
        l.split_leaf(p[2], Axis::Horizontal, p[0]);
        l.split_leaf(p[0], Axis::Vertical, p[1]);
        let a = area();
        assert!(l.drag_divider(a, &[1], 0, 20.0 + 200.0));
        let r = l.rects(a);
        assert_eq!(
            neighbour(&r, p[2], Dir::Right),
            Some(p[1]),
            "b overlaps more"
        );
    }

    #[test]
    fn next_and_previous_follow_layout_order_and_wrap() {
        let p = ids(3);
        let mut l = Layout::Leaf(p[0]);
        l.split_leaf(p[0], Axis::Horizontal, p[1]);
        l.split_leaf(p[1], Axis::Vertical, p[2]);
        let a = area();
        assert_eq!(l.pick_focus(a, p[0], FocusTarget::Next), Some(p[1]));
        assert_eq!(l.pick_focus(a, p[2], FocusTarget::Next), Some(p[0]));
        assert_eq!(l.pick_focus(a, p[0], FocusTarget::Previous), Some(p[2]));
        assert_eq!(l.pick_focus(a, p[1], FocusTarget::Previous), Some(p[0]));
        assert_eq!(
            l.pick_focus(a, p[0], FocusTarget::Toward(Dir::Right)),
            Some(p[1])
        );
        let one = Layout::Leaf(p[0]);
        assert_eq!(one.pick_focus(a, p[0], FocusTarget::Next), None);
    }

    #[test]
    fn unfocused_pane_dim_respects_floor_single_pane_and_zoom() {
        let mut s = nekoterm_store::settings::AppSettings::default();
        assert_eq!(unfocused_dim_percent(&s), 0);
        s.extra
            .insert(UNFOCUSED_DIM_KEY.into(), serde_json::json!(25));
        assert_eq!(unfocused_dim_percent(&s), 25);
        // Capped at 50% readability floor even if hand-edited higher.
        s.extra
            .insert(UNFOCUSED_DIM_KEY.into(), serde_json::json!(95));
        assert_eq!(unfocused_dim_percent(&s), 50);

        assert_eq!(unfocused_dim_alpha(0, 2, false, false), 0.0);
        assert_eq!(unfocused_dim_alpha(30, 1, false, false), 0.0);
        assert_eq!(unfocused_dim_alpha(30, 2, true, false), 0.0);
        assert_eq!(unfocused_dim_alpha(30, 2, false, true), 0.0);
        assert!((unfocused_dim_alpha(30, 2, false, false) - 0.30).abs() < 1e-6);
        assert!((unfocused_dim_alpha(80, 3, false, false) - 0.50).abs() < 1e-6);
    }
}
