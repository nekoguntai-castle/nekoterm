//! Docking a tab into another tab as a split: the tree surgery and the drop-zone geometry.
//!
//! A tab dragged onto the content of the shown tab lands on one of the four sides of the pane
//! under the pointer ([`zone_at`]); releasing there moves the dragged tab's whole pane tree into
//! this tab as a split beside that pane ([`Workspace::dock_tab`], which uses
//! [`Layout::insert_beside`]). Only the trees move: every pane keeps its id and its entry in the
//! workspace's map, so no session is touched, closed or reconnected.
//!
//! Rules (tested below, without a window):
//! * The moved tree goes beside the target pane along the side's axis. When the target's parent
//!   splits along that axis the moved tree joins it and shares the target's space equally; a moved
//!   split of the same axis merges into its new parent ([`Layout::normalize`]). Other panes keep
//!   their sizes.
//! * The dragged tab disappears, the tab that was shown stays shown (by id), and the moved tree's
//!   own active pane becomes the active pane of the tab, so the keyboard follows what was dropped.
//!   The target tab's zoom ends. The tab strip numbers itself from the order, so they follow.
//!   A zoomed dragged tab loses its zoom (it belongs to the tab that goes), without notice.
//! * Nothing happens (and nothing changes, the zoom included) when the tab is dropped on itself,
//!   when the tab or the pane is gone, or when the result would not fit the area with every pane at
//!   least its minimum size ([`fits`]).

use super::panes::{Axis, Layout, PaneId, Workspace};
use super::tiles::{self, Dir, Rect};

impl Layout {
    /// Put the whole tree `sub` beside the leaf `target`, on the `dir` side of it. When the target's
    /// parent splits along the same axis `sub` joins that split and shares the target's space
    /// equally; otherwise the target is replaced by a two-child split. False, and `self` is not
    /// changed, when `target` is not in the tree or `sub` is not a valid tree or has a pane that is
    /// already here.
    pub fn insert_beside(&mut self, target: PaneId, dir: Dir, sub: Layout) -> bool {
        if !self.contains(target)
            || sub.check().is_err()
            || sub.leaves().iter().any(|p| self.contains(*p))
        {
            return false;
        }
        let before = matches!(dir, Dir::Left | Dir::Up);
        let mut sub = Some(sub);
        let done = self.insert_inner(target, dir.axis(), before, &mut sub);
        if done {
            self.normalize();
        }
        done
    }

    fn insert_inner(
        &mut self,
        target: PaneId,
        axis: Axis,
        before: bool,
        sub: &mut Option<Layout>,
    ) -> bool {
        match self {
            Layout::Leaf(l) if *l == target => match sub.take() {
                Some(s) => {
                    *self = pair(target, s, axis, before);
                    true
                }
                None => false,
            },
            Layout::Leaf(_) => false,
            Layout::Split { axis: a, children } => {
                let direct = children
                    .iter()
                    .position(|(c, _)| matches!(c, Layout::Leaf(l) if *l == target));
                let Some(i) = direct else {
                    return children
                        .iter_mut()
                        .any(|(c, _)| c.insert_inner(target, axis, before, sub));
                };
                let Some(s) = sub.take() else { return false };
                if *a == axis {
                    let half = children[i].1 / 2.0;
                    children[i].1 = half;
                    children.insert(if before { i } else { i + 1 }, (s, half));
                } else {
                    children[i].0 = pair(target, s, axis, before);
                }
                true
            }
        }
    }
}

fn pair(target: PaneId, sub: Layout, axis: Axis, before: bool) -> Layout {
    let t = Layout::Leaf(target);
    Layout::Split {
        axis,
        children: if before {
            vec![(sub, 0.5), (t, 0.5)]
        } else {
            vec![(t, 0.5), (sub, 0.5)]
        },
    }
}

/// Which side of `pane` the pointer at (`x`, `y`) is on: the pane is cut along its two diagonals
/// into four triangles, one per side, so every point has exactly one and the side is the one the
/// pointer is nearest to. None outside the pane (or for a pane with no size).
pub fn zone_at(pane: Rect, x: f32, y: f32) -> Option<Dir> {
    let inside = x >= pane.x && x < pane.right() && y >= pane.y && y < pane.bottom();
    if !inside || pane.w <= 0.0 || pane.h <= 0.0 {
        return None;
    }
    let dx = (x - (pane.x + pane.w / 2.0)) / pane.w;
    let dy = (y - (pane.y + pane.h / 2.0)) / pane.h;
    Some(if dx.abs() >= dy.abs() {
        if dx < 0.0 { Dir::Left } else { Dir::Right }
    } else if dy < 0.0 {
        Dir::Up
    } else {
        Dir::Down
    })
}

/// The half of `pane` the dropped tab would take, as drawn by the overlay.
pub fn zone_rect(pane: Rect, dir: Dir) -> Rect {
    let (hw, hh) = (pane.w / 2.0, pane.h / 2.0);
    match dir {
        Dir::Left => Rect::new(pane.x, pane.y, hw, pane.h),
        Dir::Right => Rect::new(pane.x + hw, pane.y, hw, pane.h),
        Dir::Up => Rect::new(pane.x, pane.y, pane.w, hh),
        Dir::Down => Rect::new(pane.x, pane.y + hh, pane.w, hh),
    }
}

/// The five drop zones for dragging a pane header over another pane: four sides (split) plus
/// centre (swap positions).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneDropZone {
    Side(Dir),
    Center,
}

/// Which of the five zones of `pane` the pointer at (`x`, `y`) hits: the middle 40% x 40% box
/// is [`PaneDropZone::Center`] (swap), and the outer border triangles map to the four sides.
pub fn pane_drop_zone_at(pane: Rect, x: f32, y: f32) -> Option<PaneDropZone> {
    let inside = x >= pane.x && x < pane.right() && y >= pane.y && y < pane.bottom();
    if !inside || pane.w <= 0.0 || pane.h <= 0.0 {
        return None;
    }
    let dx = (x - (pane.x + pane.w / 2.0)) / pane.w;
    let dy = (y - (pane.y + pane.h / 2.0)) / pane.h;
    if dx.abs() <= 0.20 && dy.abs() <= 0.20 {
        return Some(PaneDropZone::Center);
    }
    Some(PaneDropZone::Side(if dx.abs() >= dy.abs() {
        if dx < 0.0 { Dir::Left } else { Dir::Right }
    } else if dy < 0.0 {
        Dir::Up
    } else {
        Dir::Down
    }))
}

/// The preview rectangle for `zone` inside `pane`.
pub fn pane_drop_zone_rect(pane: Rect, zone: PaneDropZone) -> Rect {
    match zone {
        PaneDropZone::Side(dir) => zone_rect(pane, dir),
        PaneDropZone::Center => pane,
    }
}

/// The pane under (`x`, `y`) and its 5-zone target. None over a divider or outside every pane.
pub fn pane_target_at(panes: &[(PaneId, Rect)], x: f32, y: f32) -> Option<(PaneId, PaneDropZone)> {
    panes
        .iter()
        .find_map(|(id, r)| pane_drop_zone_at(*r, x, y).map(|z| (*id, z)))
}

/// The pane under (`x`, `y`) and its side. None over a divider or outside every pane.
pub fn pane_zone_at(panes: &[(PaneId, Rect)], x: f32, y: f32) -> Option<(PaneId, Dir)> {
    panes
        .iter()
        .find_map(|(id, r)| zone_at(*r, x, y).map(|d| (*id, d)))
}

const EPS: f32 = 0.5;

/// The least extent of a subtree along `axis` with every pane at least its minimum size and, along
/// a column, the strip `header(pane)` a marked pane in a split gets above it (`mark_bar`). The
/// same as `tiles::min_extent` when every header is 0.
pub fn min_extent_headed(l: &Layout, axis: Axis, header: &dyn Fn(PaneId) -> f32) -> f32 {
    match l {
        Layout::Leaf(id) => match axis {
            Axis::Horizontal => tiles::MIN_PANE_W,
            Axis::Vertical => tiles::MIN_PANE_H + header(*id).max(0.0),
        },
        Layout::Split { axis: a, children } => {
            let mins = children
                .iter()
                .map(|(c, _)| min_extent_headed(c, axis, header));
            if *a == axis {
                mins.sum::<f32>() + tiles::DIVIDER * children.len().saturating_sub(1) as f32
            } else {
                mins.fold(0.0, f32::max)
            }
        }
    }
}

/// Can `layout` be laid out in `area` with every pane at least its minimum size, a pane that has a
/// header strip (`header`) having the minimum below it?
pub fn fits(layout: &Layout, area: Rect, header: &dyn Fn(PaneId) -> f32) -> bool {
    min_extent_headed(layout, Axis::Horizontal, header) <= area.w + EPS
        && min_extent_headed(layout, Axis::Vertical, header) <= area.h + EPS
}

/// What [`Workspace::dock_tab`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Docked {
    /// The tab's panes are now in the tab at index `tab` (its index after the move), `moved` of
    /// them, with `active` as the tab's active pane.
    Done {
        tab: usize,
        active: PaneId,
        moved: usize,
    },
    /// The tab was dropped on itself.
    SameTab,
    /// The tab or the pane is not there (any more).
    Gone,
    /// The panes would not all have their minimum size.
    NoRoom,
}

/// Resolve the effective tiled layout of `tab` when docking or capturing a layout/session:
/// flattens any floating panes into `tab.layout`, or arranges a floating-only tab as a grid.
pub fn effective_source_layout(tab: &super::panes::Tab) -> Option<Layout> {
    if let Some(l) = &tab.layout {
        let mut l = l.clone();
        for fp in tab.floating_ordered() {
            let last = l.last_leaf();
            l.split_leaf(last, Axis::Horizontal, fp.pane_id);
        }
        Some(l)
    } else {
        let all = tab.all_panes();
        crate::ui::arrange::build_tiled_layout(&all, crate::ui::arrange::ArrangeMode::Grid)
    }
}

impl<S> Workspace<S> {
    /// Move every pane of the tab `from_id` into the tab that holds `target`, as a split on the
    /// `dir` side of `target`, in `area` (the tiles' area). See the module docs for the rules.
    pub fn dock_tab(
        &mut self,
        from_id: u64,
        target: PaneId,
        dir: Dir,
        area: Rect,
        header: &dyn Fn(PaneId) -> f32,
    ) -> Docked {
        let (from, to, layout) = match self.plan_dock(from_id, target, dir, area, header) {
            Ok(plan) => plan,
            Err(refused) => return refused,
        };
        let shown = self.tabs.get(self.active).map(|t| t.id);
        let target_id = self.tabs[to].id;
        let gone = self.tabs.remove(from);
        let moved = gone.pane_count();
        // The name the user gave the tab that goes is kept with its origin pane, for when that
        // pane is split out into a tab of its own (`detach_pane_to_new_tab`).
        let mut names = std::mem::take(&mut self.came_from_tab_name);
        names.retain(|pane, _| self.pane(*pane).is_some());
        if let Some(name) = gone.name.clone() {
            names.insert(gone.origin, name);
        }
        self.came_from_tab_name = names;
        let Some(t) = self.tabs.iter_mut().find(|t| t.id == target_id) else {
            return Docked::Gone;
        };
        t.layout = Some(layout);
        t.active = gone.active;
        t.zoomed = None;
        // The shown tab stays shown; when it was the one that went, the one it went into is shown.
        let keep = shown.filter(|s| *s != from_id).unwrap_or(target_id);
        self.active = self.tab_index_by_id(keep).unwrap_or(0);
        self.prune_empty_tab_groups();
        if let Err(e) = self.check() {
            debug_assert!(false, "workspace invariant broken: {e}");
        }
        Docked::Done {
            tab: self.tab_index_by_id(target_id).unwrap_or(0),
            active: gone.active,
            moved,
        }
    }

    /// Would [`Workspace::dock_tab`] with these arguments move the tab? None when it would, else
    /// why not. Changes nothing (the overlay asks this to show a side as not allowed).
    pub fn dock_refusal(
        &self,
        from_id: u64,
        target: PaneId,
        dir: Dir,
        area: Rect,
        header: &dyn Fn(PaneId) -> f32,
    ) -> Option<Docked> {
        self.plan_dock(from_id, target, dir, area, header).err()
    }

    /// The tab indexes and the new layout of the target tab, or the refusal.
    fn plan_dock(
        &self,
        from_id: u64,
        target: PaneId,
        dir: Dir,
        area: Rect,
        header: &dyn Fn(PaneId) -> f32,
    ) -> Result<(usize, usize, Layout), Docked> {
        let (Some(from), Some(to)) = (self.tab_index_by_id(from_id), self.tab_index_of(target))
        else {
            return Err(Docked::Gone);
        };
        if from == to {
            return Err(Docked::SameTab);
        }
        let Some(mut layout) = self.tabs[to].layout.clone() else {
            return Err(Docked::Gone);
        };
        let Some(sub) = effective_source_layout(&self.tabs[from]) else {
            return Err(Docked::Gone);
        };
        if !layout.insert_beside(target, dir, sub) {
            return Err(Docked::Gone);
        }
        if !fits(&layout, area, header) {
            return Err(Docked::NoRoom);
        }
        Ok((from, to, layout))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(n: usize) -> Vec<PaneId> {
        (0..n).map(|_| PaneId::alloc()).collect()
    }
    fn leaf(p: PaneId) -> Layout {
        Layout::Leaf(p)
    }
    fn split(axis: Axis, kids: Vec<(Layout, f32)>) -> Layout {
        Layout::Split {
            axis,
            children: kids,
        }
    }
    fn flat(l: &Layout) -> Vec<(PaneId, f32)> {
        match l {
            Layout::Split { children, .. } => children
                .iter()
                .map(|(c, r)| match c {
                    Layout::Leaf(p) => (*p, *r),
                    _ => panic!("not flat: {l:?}"),
                })
                .collect(),
            Layout::Leaf(p) => vec![(*p, 1.0)],
        }
    }
    fn axis_of(l: &Layout) -> Option<Axis> {
        match l {
            Layout::Split { axis, .. } => Some(*axis),
            _ => None,
        }
    }

    #[test]
    fn a_tree_goes_to_the_named_side_of_a_lone_pane() {
        for (dir, axis, first_is_new) in [
            (Dir::Left, Axis::Horizontal, true),
            (Dir::Right, Axis::Horizontal, false),
            (Dir::Up, Axis::Vertical, true),
            (Dir::Down, Axis::Vertical, false),
        ] {
            let p = ids(2);
            let mut l = leaf(p[0]);
            assert!(l.insert_beside(p[0], dir, leaf(p[1])), "{dir:?}");
            assert_eq!(axis_of(&l), Some(axis), "{dir:?}");
            let want = if first_is_new {
                vec![p[1], p[0]]
            } else {
                vec![p[0], p[1]]
            };
            assert_eq!(l.leaves(), want, "{dir:?}");
            assert_eq!(l.check(), Ok(()));
            assert!(flat(&l).iter().all(|(_, r)| (*r - 0.5).abs() < 1e-6));
        }
    }

    #[test]
    fn beside_a_pane_of_a_split_along_the_same_axis_it_joins_and_shares_that_panes_space() {
        let p = ids(4);
        let mut l = split(
            Axis::Horizontal,
            vec![(leaf(p[0]), 0.25), (leaf(p[1]), 0.75)],
        );
        assert!(l.insert_beside(p[1], Dir::Left, leaf(p[2])));
        assert_eq!(l.leaves(), vec![p[0], p[2], p[1]]);
        let r = flat(&l);
        assert!(
            (r[0].1 - 0.25).abs() < 1e-6,
            "the other pane keeps its size"
        );
        assert!((r[1].1 - 0.375).abs() < 1e-6 && (r[2].1 - 0.375).abs() < 1e-6);
        assert!(l.insert_beside(p[0], Dir::Right, leaf(p[3])));
        assert_eq!(l.leaves(), vec![p[0], p[3], p[2], p[1]]);
        assert_eq!(l.check(), Ok(()));
    }

    #[test]
    fn across_the_parents_axis_the_target_is_replaced_by_a_split_of_itself_and_the_tree() {
        let p = ids(3);
        let mut l = split(Axis::Horizontal, vec![(leaf(p[0]), 0.5), (leaf(p[1]), 0.5)]);
        assert!(l.insert_beside(p[1], Dir::Up, leaf(p[2])));
        let Layout::Split { children, .. } = &l else {
            panic!("{l:?}")
        };
        assert_eq!(children[0].0, leaf(p[0]));
        assert!((children[0].1 - 0.5).abs() < 1e-6);
        assert_eq!(
            children[1].0,
            split(Axis::Vertical, vec![(leaf(p[2]), 0.5), (leaf(p[1]), 0.5)])
        );
        assert_eq!(l.check(), Ok(()));
    }

    #[test]
    fn a_moved_split_of_the_parents_axis_merges_into_it_inside_the_targets_share() {
        let p = ids(4);
        let mut l = split(Axis::Horizontal, vec![(leaf(p[0]), 0.5), (leaf(p[1]), 0.5)]);
        let sub = split(
            Axis::Horizontal,
            vec![(leaf(p[2]), 0.25), (leaf(p[3]), 0.75)],
        );
        assert!(l.insert_beside(p[1], Dir::Right, sub));
        assert_eq!(l.leaves(), vec![p[0], p[1], p[2], p[3]]);
        let r = flat(&l);
        let want = [0.5, 0.25, 0.0625, 0.1875];
        for (got, want) in r.iter().zip(want) {
            assert!((got.1 - want).abs() < 1e-6, "{r:?}");
        }
        assert_eq!(l.check(), Ok(()));
    }

    #[test]
    fn a_moved_split_across_the_axis_stays_one_nested_split() {
        let p = ids(4);
        let mut l = split(Axis::Horizontal, vec![(leaf(p[0]), 0.5), (leaf(p[1]), 0.5)]);
        let sub = split(Axis::Vertical, vec![(leaf(p[2]), 0.6), (leaf(p[3]), 0.4)]);
        assert!(l.insert_beside(p[0], Dir::Right, sub.clone()));
        assert_eq!(l.leaves(), vec![p[0], p[2], p[3], p[1]]);
        let Layout::Split { children, .. } = &l else {
            panic!()
        };
        assert_eq!(children[1].0, sub, "the moved tree is intact");
        assert_eq!(l.check(), Ok(()));
    }

    #[test]
    fn a_deep_target_is_found_and_a_bad_request_changes_nothing() {
        let p = ids(5);
        let deep = split(
            Axis::Horizontal,
            vec![
                (leaf(p[0]), 0.5),
                (
                    split(Axis::Vertical, vec![(leaf(p[1]), 0.5), (leaf(p[2]), 0.5)]),
                    0.5,
                ),
            ],
        );
        let mut l = deep.clone();
        assert!(l.insert_beside(p[2], Dir::Down, leaf(p[3])));
        assert_eq!(l.leaves(), vec![p[0], p[1], p[2], p[3]]);
        assert_eq!(l.check(), Ok(()));
        // Not in the tree, a pane that is already here, a broken tree.
        let mut l = deep.clone();
        assert!(!l.insert_beside(p[4], Dir::Left, leaf(p[3])));
        assert!(!l.insert_beside(p[0], Dir::Left, leaf(p[1])));
        assert!(!l.insert_beside(
            p[0],
            Dir::Left,
            split(Axis::Vertical, vec![(leaf(p[3]), 0.5)])
        ));
        assert_eq!(l, deep);
    }

    #[test]
    fn the_pointer_is_on_the_side_it_is_nearest_to() {
        let r = Rect::new(100.0, 50.0, 400.0, 200.0);
        assert_eq!(zone_at(r, 110.0, 150.0), Some(Dir::Left));
        assert_eq!(zone_at(r, 490.0, 150.0), Some(Dir::Right));
        assert_eq!(zone_at(r, 300.0, 55.0), Some(Dir::Up));
        assert_eq!(zone_at(r, 300.0, 245.0), Some(Dir::Down));
        // Near a corner it is the nearer edge by the share of the pane: 10 px in from the left
        // and 40 px down is still the left; 100 px in and 10 px down is the top.
        assert_eq!(zone_at(r, 110.0, 90.0), Some(Dir::Left));
        assert_eq!(zone_at(r, 200.0, 60.0), Some(Dir::Up));
        // The dead centre has a side too, and the pane's own near edges are inside it, the far
        // ones not.
        assert_eq!(zone_at(r, 300.0, 150.0), Some(Dir::Right));
        assert_eq!(zone_at(r, 100.0, 150.0), Some(Dir::Left));
        assert_eq!(zone_at(r, 500.0, 150.0), None);
        assert_eq!(zone_at(r, 300.0, 250.0), None);
        assert_eq!(zone_at(r, 99.0, 150.0), None);
        assert_eq!(zone_at(Rect::new(0.0, 0.0, 0.0, 10.0), 0.0, 0.0), None);
    }

    #[test]
    fn every_point_of_a_pane_has_one_side_and_lies_in_that_sides_half() {
        let r = Rect::new(10.0, 20.0, 300.0, 120.0);
        for ix in 0..60 {
            for iy in 0..24 {
                let (x, y) = (10.0 + ix as f32 * 5.0 + 0.5, 20.0 + iy as f32 * 5.0 + 0.5);
                let d = zone_at(r, x, y).expect("inside");
                let h = zone_rect(r, d);
                assert!(
                    x >= h.x && x <= h.right() && y >= h.y && y <= h.bottom(),
                    "{d:?} at {x},{y}"
                );
            }
        }
        let h = zone_rect(r, Dir::Left);
        assert_eq!((h.x, h.w, h.h), (10.0, 150.0, 120.0));
        let h = zone_rect(r, Dir::Down);
        assert_eq!((h.y, h.w, h.h), (80.0, 300.0, 60.0));
    }

    #[test]
    fn the_pane_under_the_pointer_is_found_and_a_divider_is_none() {
        let p = ids(2);
        let panes = vec![
            (p[0], Rect::new(0.0, 0.0, 400.0, 300.0)),
            (p[1], Rect::new(406.0, 0.0, 394.0, 300.0)),
        ];
        assert_eq!(pane_zone_at(&panes, 5.0, 150.0), Some((p[0], Dir::Left)));
        assert_eq!(pane_zone_at(&panes, 700.0, 150.0), Some((p[1], Dir::Right)));
        assert_eq!(pane_zone_at(&panes, 403.0, 150.0), None);
        assert_eq!(pane_zone_at(&[], 5.0, 5.0), None);
    }

    #[test]
    fn room_means_every_pane_keeps_its_minimum() {
        let p = ids(3);
        let two = split(Axis::Horizontal, vec![(leaf(p[0]), 0.5), (leaf(p[1]), 0.5)]);
        let need = 2.0 * tiles::MIN_PANE_W + tiles::DIVIDER;
        let area = |w: f32, h: f32| Rect::new(0.0, 0.0, w, h);
        assert!(fits(&two, area(need, 500.0), &none));
        assert!(!fits(&two, area(need - 2.0, 500.0), &none));
        assert!(!fits(&two, area(need, tiles::MIN_PANE_H - 1.0), &none));
        let mut three = two.clone();
        assert!(three.insert_beside(p[1], Dir::Down, leaf(p[2])));
        assert!(fits(
            &three,
            area(need, 2.0 * tiles::MIN_PANE_H + tiles::DIVIDER),
            &none
        ));
        assert!(!fits(&three, area(need, 2.0 * tiles::MIN_PANE_H), &none));
        assert!(fits(
            &leaf(p[0]),
            area(tiles::MIN_PANE_W, tiles::MIN_PANE_H),
            &none
        ));
    }

    fn none(_: PaneId) -> f32 {
        0.0
    }

    // ---------------------------------------------------------------- the workspace

    const AREA: Rect = Rect {
        x: 0.0,
        y: 0.0,
        w: 1200.0,
        h: 800.0,
    };

    /// Tab `id` with one pane; returns the pane.
    fn tab(ws: &mut Workspace<u8>, id: u64) -> PaneId {
        let p = PaneId::alloc();
        ws.push_tab(id, format!("tab {id}"), p, id as u8);
        p
    }
    fn order(ws: &Workspace<u8>) -> Vec<u64> {
        ws.tabs.iter().map(|t| t.id).collect()
    }

    #[test]
    fn docking_keeps_the_target_tabs_origin_and_name() {
        let mut ws = Workspace::<u8>::default();
        let a = tab(&mut ws, 1);
        let c = tab(&mut ws, 3);
        ws.tabs[0].name = Some("db".into());
        ws.tabs[1].name = Some("dropped".into());
        let r = ws.dock_tab(3, a, Dir::Left, AREA, &none);
        assert!(matches!(r, Docked::Done { moved: 1, .. }));
        // The docked pane comes first in the layout, yet the label is still the target tab's.
        assert_eq!(ws.tabs[0].tiled_leaves(), vec![c, a]);
        assert_eq!(ws.tabs[0].origin, a, "the target tab's origin stays");
        assert_eq!(ws.tabs[0].label_pane(), a);
        assert_eq!(ws.tabs[0].name.as_deref(), Some("db"), "and its name");
    }

    #[test]
    fn docked_tab_name_comes_back_when_split_out() {
        // Audit 4 D3: a tab the user named lost its name in a dock; splitting it out again gave
        // it the automatic title.
        let mut ws = Workspace::<u8>::default();
        let a = tab(&mut ws, 1);
        let c = tab(&mut ws, 3);
        let d = tab(&mut ws, 4);
        ws.tabs[1].name = Some("logs".into());
        assert!(matches!(
            ws.dock_tab(3, a, Dir::Right, AREA, &none),
            Docked::Done { .. }
        ));
        assert_eq!(ws.tabs[0].name, None, "the target tab keeps its own name");
        // A pane that did not come from a named tab comes out unnamed.
        assert!(ws.move_pane_to_tab(d, 1));
        assert!(ws.detach_pane_to_new_tab(d, 9, "d".into()).is_some());
        assert_eq!(ws.tabs.last().unwrap().name, None);
        // The named tab's pane comes out with its name, once.
        let n = ws.tabs.len();
        assert!(ws.detach_pane_to_new_tab(c, 10, "c".into()).is_some());
        assert_eq!(ws.tabs[n].name.as_deref(), Some("logs"));
        assert_eq!(ws.tabs[n].id, 10);
        // The name is used up: docked as a pane (not as a tab) and split out again, it is unnamed.
        assert!(ws.move_pane_to_tab(c, 1));
        assert!(ws.detach_pane_to_new_tab(c, 11, "c".into()).is_some());
        assert_eq!(
            ws.tabs.last().unwrap().name,
            None,
            "the name came back once"
        );
    }

    #[test]
    fn docking_moves_the_whole_tree_and_the_tab_goes() {
        let mut ws = Workspace::<u8>::default();
        let a = tab(&mut ws, 1);
        let b = tab(&mut ws, 2);
        let c = tab(&mut ws, 3);
        let c2 = PaneId::alloc();
        ws.split_pane(c, Axis::Vertical, c2, 9).unwrap();
        // c2 is the active pane of tab 3, which is zoomed.
        assert_eq!(ws.toggle_zoom(2), Some(true));
        ws.active = 0;
        let r = ws.dock_tab(3, a, Dir::Right, AREA, &none);
        assert_eq!(
            r,
            Docked::Done {
                tab: 0,
                active: c2,
                moved: 2
            }
        );
        assert_eq!(order(&ws), vec![1, 2]);
        assert_eq!(ws.tabs[0].tiled_leaves(), vec![a, c, c2]);
        assert_eq!(
            ws.tabs[0].active, c2,
            "the keyboard follows what was dropped"
        );
        assert_eq!(ws.tabs[0].zoomed, None);
        // The sessions stayed where they were: same ids, same state.
        assert_eq!(ws.pane(c), Some(&3));
        assert_eq!(ws.pane(c2), Some(&9));
        assert_eq!(ws.pane(b), Some(&2));
        assert_eq!(ws.check(), Ok(()));
    }

    #[test]
    fn the_shown_tab_stays_the_shown_tab_whichever_side_the_dragged_tab_was() {
        for (shown, from) in [(0usize, 2u64), (2, 1), (1, 3), (3, 1), (0, 4), (3, 2)] {
            let mut ws = Workspace::<u8>::default();
            let panes: Vec<PaneId> = (1..=4).map(|i| tab(&mut ws, i)).collect();
            ws.active = shown;
            let shown_id = ws.tabs[shown].id;
            let target = panes[shown];
            let r = ws.dock_tab(from, target, Dir::Left, AREA, &none);
            assert!(matches!(r, Docked::Done { .. }), "{r:?}");
            assert_eq!(ws.tabs[ws.active].id, shown_id, "shown {shown} from {from}");
            assert_eq!(ws.tabs.len(), 3);
            assert!(ws.tab_index_by_id(from).is_none());
            assert_eq!(ws.check(), Ok(()));
        }
    }

    #[test]
    fn tab_numbers_follow_the_order_after_the_move() {
        let mut ws = Workspace::<u8>::default();
        let p: Vec<PaneId> = (1..=4).map(|i| tab(&mut ws, i)).collect();
        ws.active = 3;
        assert!(matches!(
            ws.dock_tab(2, p[3], Dir::Down, AREA, &none),
            Docked::Done { tab: 2, .. }
        ));
        // The strip numbers tabs by position: 1, 2, 3 for what were 1, 3, 4.
        assert_eq!(order(&ws), vec![1, 3, 4]);
        assert_eq!(ws.tab_index_by_id(4), Some(2));
        assert_eq!(ws.active, 2);
    }

    #[test]
    fn dropping_a_tab_on_itself_does_nothing() {
        let mut ws = Workspace::<u8>::default();
        let a = tab(&mut ws, 1);
        let a2 = PaneId::alloc();
        ws.split_pane(a, Axis::Horizontal, a2, 5).unwrap();
        ws.toggle_zoom(0);
        let before = ws.tabs[0].layout.clone();
        assert_eq!(ws.dock_tab(1, a, Dir::Left, AREA, &none), Docked::SameTab);
        assert_eq!(ws.tabs[0].layout, before);
        assert!(ws.tabs[0].zoomed.is_some(), "the zoom is left alone");
    }

    #[test]
    fn a_tab_or_pane_that_is_gone_is_refused() {
        let mut ws = Workspace::<u8>::default();
        let a = tab(&mut ws, 1);
        tab(&mut ws, 2);
        assert_eq!(ws.dock_tab(9, a, Dir::Left, AREA, &none), Docked::Gone);
        assert_eq!(
            ws.dock_tab(2, PaneId::alloc(), Dir::Left, AREA, &none),
            Docked::Gone
        );
        assert_eq!(order(&ws), vec![1, 2]);
    }

    #[test]
    fn dropping_on_a_zoomed_pane_ends_the_zoom_but_a_refusal_keeps_it() {
        let mut ws = Workspace::<u8>::default();
        let a = tab(&mut ws, 1);
        let a2 = PaneId::alloc();
        ws.split_pane(a, Axis::Horizontal, a2, 5).unwrap();
        let b = tab(&mut ws, 2);
        ws.active = 0;
        assert_eq!(ws.toggle_zoom(0), Some(true));
        // Too narrow for three panes side by side: refused, zoom stays, nothing moved.
        let tight = Rect::new(0.0, 0.0, 3.0 * tiles::MIN_PANE_W, 600.0);
        assert_eq!(ws.dock_tab(2, a2, Dir::Right, tight, &none), Docked::NoRoom);
        assert_eq!(ws.tabs[0].zoomed, Some(a2));
        assert_eq!(order(&ws), vec![1, 2]);
        assert_eq!(ws.tabs[0].tiled_leaves(), vec![a, a2]);
        assert_eq!(ws.tabs[1].tiled_leaves(), vec![b]);
        // With room it docks and the zoom ends.
        assert!(matches!(
            ws.dock_tab(2, a2, Dir::Right, AREA, &none),
            Docked::Done { .. }
        ));
        assert_eq!(ws.tabs[0].zoomed, None);
        assert_eq!(ws.tabs[0].tiled_leaves(), vec![a, a2, b]);
        assert_eq!(ws.check(), Ok(()));
    }

    #[test]
    fn every_side_of_every_pane_keeps_the_workspace_valid() {
        for dir in [Dir::Left, Dir::Right, Dir::Up, Dir::Down] {
            for pick in 0..3 {
                let mut ws = Workspace::<u8>::default();
                let a = tab(&mut ws, 1);
                let a2 = PaneId::alloc();
                let a3 = PaneId::alloc();
                ws.split_pane(a, Axis::Horizontal, a2, 5).unwrap();
                ws.split_pane(a2, Axis::Vertical, a3, 6).unwrap();
                let b = tab(&mut ws, 2);
                let b2 = PaneId::alloc();
                ws.split_pane(b, Axis::Vertical, b2, 7).unwrap();
                ws.active = 0;
                let target = [a, a2, a3][pick];
                let r = ws.dock_tab(2, target, dir, AREA, &none);
                assert!(matches!(r, Docked::Done { moved: 2, .. }), "{dir:?} {pick}");
                assert_eq!(ws.check(), Ok(()), "{dir:?} {pick}");
                let mut got = ws.tabs[0].tiled_leaves();
                got.sort();
                let mut want = vec![a, a2, a3, b, b2];
                want.sort();
                assert_eq!(got, want);
                assert_eq!(ws.tabs.len(), 1);
            }
        }
    }
    #[test]
    fn a_header_strip_counts_against_the_room_below_the_pane() {
        let p = ids(2);
        let col = split(Axis::Vertical, vec![(leaf(p[0]), 0.5), (leaf(p[1]), 0.5)]);
        let area = Rect::new(0.0, 0.0, 800.0, 2.0 * tiles::MIN_PANE_H + tiles::DIVIDER);
        let marked = |id: PaneId| if id == p[1] { 24.0 } else { 0.0 };
        assert!(fits(&col, area, &none));
        assert!(!fits(&col, area, &marked), "the strip takes 24 px");
        let roomy = Rect::new(0.0, 0.0, 800.0, area.h + 24.0);
        assert!(fits(&col, roomy, &marked));
        // Side by side, a strip costs no width and the tallest column decides the height.
        let row = split(Axis::Horizontal, vec![(leaf(p[0]), 0.5), (leaf(p[1]), 0.5)]);
        let one = Rect::new(
            0.0,
            0.0,
            2.0 * tiles::MIN_PANE_W + tiles::DIVIDER,
            tiles::MIN_PANE_H + 24.0,
        );
        assert!(fits(&row, one, &marked));
        assert!(!fits(
            &row,
            Rect::new(0.0, 0.0, one.w, tiles::MIN_PANE_H + 23.0),
            &marked
        ));
    }

    #[test]
    fn the_refusal_query_agrees_with_the_move_and_changes_nothing() {
        let mut ws = Workspace::<u8>::default();
        let a = tab(&mut ws, 1);
        tab(&mut ws, 2);
        ws.active = 0;
        let tight = Rect::new(0.0, 0.0, tiles::MIN_PANE_W, 600.0);
        let marked = |_: PaneId| 30.0;
        let short = Rect::new(0.0, 0.0, 800.0, tiles::MIN_PANE_H + 10.0);
        assert_eq!(ws.dock_refusal(2, a, Dir::Right, AREA, &none), None);
        assert_eq!(
            ws.dock_refusal(2, a, Dir::Right, tight, &none),
            Some(Docked::NoRoom)
        );
        assert_eq!(
            ws.dock_refusal(2, a, Dir::Down, short, &marked),
            Some(Docked::NoRoom)
        );
        assert_eq!(
            ws.dock_refusal(1, a, Dir::Right, AREA, &none),
            Some(Docked::SameTab)
        );
        assert_eq!(
            ws.dock_refusal(7, a, Dir::Right, AREA, &none),
            Some(Docked::Gone)
        );
        assert_eq!(order(&ws), vec![1, 2], "asking moved nothing");
        assert_eq!(ws.dock_tab(2, a, Dir::Down, short, &marked), Docked::NoRoom);
        assert_eq!(order(&ws), vec![1, 2]);
    }

    #[test]
    fn a_zoomed_tab_that_is_docked_keeps_its_panes_and_loses_only_its_zoom() {
        let mut ws = Workspace::<u8>::default();
        let a = tab(&mut ws, 1);
        let b = tab(&mut ws, 2);
        let b2 = PaneId::alloc();
        ws.split_pane(b, Axis::Horizontal, b2, 4).unwrap();
        assert_eq!(ws.toggle_zoom(1), Some(true));
        ws.active = 0;
        assert!(matches!(
            ws.dock_tab(2, a, Dir::Left, AREA, &none),
            Docked::Done { .. }
        ));
        assert_eq!(ws.tabs.len(), 1);
        assert_eq!(
            ws.tabs[0].zoomed, None,
            "the zoom was the dragged tab's, and goes with it"
        );
        assert_eq!(ws.tabs[0].tiled_leaves(), vec![b, b2, a]);
        assert_eq!(ws.check(), Ok(()));
    }

    #[test]
    fn five_drop_zones_distinguish_center_swap_from_four_edges() {
        let r = Rect::new(100.0, 100.0, 400.0, 200.0);
        // Center 40% x 40%: x in [220, 380], y in [160, 240].
        assert_eq!(
            pane_drop_zone_at(r, 300.0, 200.0),
            Some(PaneDropZone::Center)
        );
        assert_eq!(
            pane_drop_zone_at(r, 230.0, 170.0),
            Some(PaneDropZone::Center)
        );
        assert_eq!(
            pane_drop_zone_at(r, 110.0, 200.0),
            Some(PaneDropZone::Side(Dir::Left))
        );
        assert_eq!(
            pane_drop_zone_at(r, 490.0, 200.0),
            Some(PaneDropZone::Side(Dir::Right))
        );
        assert_eq!(
            pane_drop_zone_at(r, 300.0, 110.0),
            Some(PaneDropZone::Side(Dir::Up))
        );
        assert_eq!(
            pane_drop_zone_at(r, 300.0, 290.0),
            Some(PaneDropZone::Side(Dir::Down))
        );
        assert_eq!(pane_drop_zone_at(r, 99.0, 200.0), None);

        assert_eq!(pane_drop_zone_rect(r, PaneDropZone::Center), r);
        assert_eq!(
            pane_drop_zone_rect(r, PaneDropZone::Side(Dir::Left)),
            zone_rect(r, Dir::Left)
        );

        let p = ids(2);
        let panes = vec![
            (p[0], Rect::new(0.0, 0.0, 400.0, 300.0)),
            (p[1], Rect::new(406.0, 0.0, 394.0, 300.0)),
        ];
        assert_eq!(
            pane_target_at(&panes, 200.0, 150.0),
            Some((p[0], PaneDropZone::Center))
        );
        assert_eq!(
            pane_target_at(&panes, 780.0, 150.0),
            Some((p[1], PaneDropZone::Side(Dir::Right)))
        );
        assert_eq!(pane_target_at(&panes, 403.0, 150.0), None);
    }

    #[test]
    fn effective_source_layout_includes_floating_only_and_mixed_tabs() {
        let mut ws = Workspace::<u8>::default();
        let p_tiled = PaneId::alloc();
        let p_float = PaneId::alloc();
        let t1 = ws.push_tab(1, "mixed".into(), p_tiled, 1);
        ws.split_pane(p_tiled, Axis::Horizontal, p_float, 2)
            .unwrap();
        assert!(ws.toggle_float_pane_in(p_float, AREA).is_some());

        let mixed_layout = effective_source_layout(&ws.tabs[t1]).expect("mixed layout");
        let leaves = mixed_layout.leaves();
        assert_eq!(leaves, vec![p_tiled, p_float]);

        // Floating-only tab: single floating pane yields a 1-leaf layout; two yield a 2-leaf grid.
        let pf1 = PaneId::alloc();
        let pf2 = PaneId::alloc();
        let t2 = ws.push_tab(2, "float-only".into(), pf1, 3);
        ws.split_pane(pf1, Axis::Horizontal, pf2, 4).unwrap();
        assert!(ws.toggle_float_pane_in(pf1, AREA).is_some());
        assert!(ws.toggle_float_pane_in(pf2, AREA).is_some());
        assert!(ws.tabs[t2].layout.is_none());

        let float_only_layout = effective_source_layout(&ws.tabs[t2]).expect("float-only layout");
        let float_leaves = float_only_layout.leaves();
        assert_eq!(float_leaves.len(), 2);
        assert!(float_leaves.contains(&pf1));
        assert!(float_leaves.contains(&pf2));
    }
}
