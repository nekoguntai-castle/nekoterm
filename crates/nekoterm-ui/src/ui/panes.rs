//! Panes: the data model behind a tab.
//!
//! A *tab* is a workspace on the strip. It owns a [`Layout`] (a tree whose leaves are
//! [`PaneId`]s) and names one of its panes as the active one. A *pane* is one session and its
//! view; its state lives in the [`Workspace`]'s one map `PaneId -> S`, not in the tab.
//!
//! Rules this module enforces (and tests):
//! * A pane id is allocated by [`PaneId::alloc`] only, grows monotonically and is never reused
//!   within the process, so a late callback for a closed pane can never reach a newer pane.
//! * Everything a session emits is routed by pane id and looked up when it is delivered
//!   ([`Workspace::deliver`]); a pane that is gone makes the delivery a no-op.
//! * "The session the user means" is [`Workspace::active_pane`]: the active pane of the active
//!   tab. Nothing finds a session through a tab index or tab id.
//! * Closing the last pane of a tab closes the tab ([`Workspace::close_pane`]).
//!
//! State is stored on the workspace (the root) rather than on each tab so that an event, which
//! carries only a pane id, finds its pane in one hash lookup without knowing the tab, and so that
//! a pane can later move between tabs (drag to another tab) without its state moving.
//!
//! Tree rules ([`Layout::check`], enforced after every change by [`Layout::normalize`]): a split
//! has at least two children; a split never has a child split of its own axis (they merge); ratios
//! are positive and sum to one; every pane id appears once. The workspace adds: every leaf has a
//! state in the map and every state is a leaf of exactly one tab; a tab's active pane is one of its
//! leaves; a zoomed pane is the tab's active pane and the tab has at least two panes
//! ([`Workspace::check`]).
//!
//! Zoom (`Tab::zoomed`) shows one pane at the tab's full size without touching the tree. It ends
//! when the zoomed pane is no longer the active one (any other pane is activated), when the zoomed
//! pane closes, when the tab is left with one pane, and when a split, a resize or a focus move is
//! asked for (the root ends it first). A pane that is not shown dying (its session ended) leaves
//! the zoom alone. Geometry (rectangles, neighbours, resizing) is in `ui/tiles.rs`.

use super::dock::fits;
use super::floating::{FloatRect, FloatingPane, SnapZone};
use super::tiles::{Dir, Rect, SplitDirection};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

/// Identity of one pane (one session view) for the life of the process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PaneId(u64);

impl PaneId {
    /// The one allocator. Ids start at 1, only grow, and are never handed out twice.
    pub fn alloc() -> PaneId {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        PaneId(NEXT.fetch_add(1, Ordering::Relaxed))
    }

    /// The number, for element ids (never for identity: compare `PaneId`s).
    pub fn raw(self) -> u64 {
        self.0
    }
}

/// Allocate a process-wide unique tab id for strip and cross-window operations.
pub fn alloc_tab_id() -> u64 {
    static NEXT_TAB_ID: AtomicU64 = AtomicU64::new(1);
    NEXT_TAB_ID.fetch_add(1, Ordering::Relaxed)
}

/// Allocate a process-wide unique tab group id.
pub fn alloc_tab_group_id() -> u64 {
    static NEXT_GROUP_ID: AtomicU64 = AtomicU64::new(1);
    NEXT_GROUP_ID.fetch_add(1, Ordering::Relaxed)
}

/// Number of built-in accent colours available for tab groups.
pub const TAB_GROUP_COLOR_COUNT: usize = 8;

/// Built-in accent colour for tab group `color_index` (wraps modulo [`TAB_GROUP_COLOR_COUNT`]).
pub fn tab_group_color(color_index: usize) -> nekoterm_store::Color {
    use nekoterm_store::Color;
    const PALETTE: [Color; TAB_GROUP_COLOR_COUNT] = [
        Color::new(78, 154, 241),  // blue
        Color::new(72, 184, 128),  // green
        Color::new(235, 179, 64),  // amber
        Color::new(230, 102, 102), // coral
        Color::new(166, 120, 232), // purple
        Color::new(64, 188, 196),  // teal
        Color::new(224, 114, 178), // pink
        Color::new(148, 163, 184), // slate
    ];
    PALETTE[color_index % TAB_GROUP_COLOR_COUNT]
}

/// Lightweight named & coloured group of tabs in a workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabGroup {
    pub id: u64,
    pub name: String,
    pub color_index: usize,
    pub collapsed: bool,
}

/// Direction a split lays its children out in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    /// Children side by side.
    Horizontal,
    /// Children stacked.
    Vertical,
}

/// The tiled tree of a tab (`docs/ui-design.md` section 2): n-ary, with a ratio per child.
#[derive(Clone, Debug, PartialEq)]
pub enum Layout {
    Leaf(PaneId),
    Split {
        axis: Axis,
        children: Vec<(Layout, f32)>,
    },
}

/// What [`Layout::remove`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Removed {
    /// The pane is not in this layout.
    NotFound,
    /// The pane was removed; the layout still has leaves.
    Done,
    /// The pane was the only leaf: the layout is empty and its tab must go.
    Empty,
}

impl Layout {
    pub fn contains(&self, id: PaneId) -> bool {
        match self {
            Layout::Leaf(l) => *l == id,
            Layout::Split { children, .. } => children.iter().any(|(c, _)| c.contains(id)),
        }
    }

    /// The leaves in layout order (left to right, top to bottom, depth first).
    pub fn leaves(&self) -> Vec<PaneId> {
        let mut out = Vec::new();
        self.collect(&mut out);
        out
    }

    fn collect(&self, out: &mut Vec<PaneId>) {
        match self {
            Layout::Leaf(l) => out.push(*l),
            Layout::Split { children, .. } => children.iter().for_each(|(c, _)| c.collect(out)),
        }
    }

    /// Number of leaves in this layout without allocating.
    pub fn leaf_count(&self) -> usize {
        match self {
            Layout::Leaf(_) => 1,
            Layout::Split { children, .. } => children.iter().map(|(c, _)| c.leaf_count()).sum(),
        }
    }

    pub fn try_first_leaf(&self) -> Option<PaneId> {
        match self {
            Layout::Leaf(l) => Some(*l),
            Layout::Split { children, .. } => {
                children.first().and_then(|(c, _)| c.try_first_leaf())
            }
        }
    }

    pub fn first_leaf(&self) -> PaneId {
        // A split with no children is never built; keep the function total.
        self.try_first_leaf().unwrap_or(PaneId(0))
    }

    pub fn any_leaf(&self, mut f: impl FnMut(PaneId) -> bool) -> bool {
        self.any_leaf_ref(&mut f)
    }

    fn any_leaf_ref(&self, f: &mut dyn FnMut(PaneId) -> bool) -> bool {
        match self {
            Layout::Leaf(l) => f(*l),
            Layout::Split { children, .. } => children.iter().any(|(c, _)| c.any_leaf_ref(f)),
        }
    }

    pub fn for_each_leaf(&self, mut f: impl FnMut(PaneId)) {
        self.for_each_leaf_ref(&mut f);
    }

    fn for_each_leaf_ref(&self, f: &mut dyn FnMut(PaneId)) {
        match self {
            Layout::Leaf(l) => f(*l),
            Layout::Split { children, .. } => {
                children.iter().for_each(|(c, _)| c.for_each_leaf_ref(f))
            }
        }
    }

    pub fn find_leaf<T>(&self, mut f: impl FnMut(PaneId) -> Option<T>) -> Option<T> {
        self.find_leaf_ref(&mut f)
    }

    fn find_leaf_ref<T>(&self, f: &mut dyn FnMut(PaneId) -> Option<T>) -> Option<T> {
        match self {
            Layout::Leaf(l) => f(*l),
            Layout::Split { children, .. } => children.iter().find_map(|(c, _)| c.find_leaf_ref(f)),
        }
    }

    /// The last leaf in layout order.
    pub fn last_leaf(&self) -> PaneId {
        match self {
            Layout::Leaf(l) => *l,
            Layout::Split { children, .. } => match children.last() {
                Some((c, _)) => c.last_leaf(),
                None => PaneId(0),
            },
        }
    }

    /// The pane that should become active when `id` goes away: the next leaf in layout order,
    /// else the previous one. None when `id` is the only leaf (or not here).
    pub fn neighbour_of(&self, id: PaneId) -> Option<PaneId> {
        let leaves = self.leaves();
        let i = leaves.iter().position(|l| *l == id)?;
        leaves
            .get(i + 1)
            .or_else(|| i.checked_sub(1).and_then(|p| leaves.get(p)))
            .copied()
    }

    /// Remove the leaf `id`. A split left with one child is replaced by that child; the
    /// remaining ratios of a split are rescaled to the sum they had before.
    pub fn remove(&mut self, id: PaneId) -> Removed {
        let r = self.remove_inner(id);
        if r == Removed::Done {
            self.normalize();
        }
        r
    }

    /// Replace leaf `old` with `new` in place, keeping all split axes and ratios intact.
    pub fn replace_leaf(&mut self, old: PaneId, new: PaneId) -> bool {
        match self {
            Layout::Leaf(l) if *l == old => {
                *l = new;
                true
            }
            Layout::Leaf(_) => false,
            Layout::Split { children, .. } => {
                children.iter_mut().any(|(c, _)| c.replace_leaf(old, new))
            }
        }
    }

    fn remove_inner(&mut self, id: PaneId) -> Removed {
        match self {
            Layout::Leaf(l) => {
                if *l == id {
                    Removed::Empty
                } else {
                    Removed::NotFound
                }
            }
            Layout::Split { children, .. } => {
                let Some(i) = children.iter().position(|(c, _)| c.contains(id)) else {
                    return Removed::NotFound;
                };
                let before: f32 = children.iter().map(|(_, r)| *r).sum();
                if children[i].0.remove_inner(id) == Removed::Empty {
                    children.remove(i);
                    let after: f32 = children.iter().map(|(_, r)| *r).sum();
                    if after > 0.0 && before > 0.0 {
                        let k = before / after;
                        children.iter_mut().for_each(|(_, r)| *r *= k);
                    }
                }
                if children.len() == 1 {
                    let (only, _) = children.remove(0);
                    *self = only;
                }
                Removed::Done
            }
        }
    }
}

impl Layout {
    /// Put `new` next to the leaf `target`, after it, along `axis`. When the target's parent splits
    /// along the same axis the new pane joins that split and shares the target's space equally;
    /// otherwise the target is replaced by a two-pane split. Other panes keep their sizes. False
    /// when `target` is not in the tree.
    pub fn split_leaf(&mut self, target: PaneId, axis: Axis, new: PaneId) -> bool {
        let done = match self {
            Layout::Leaf(l) if *l == target => {
                *self = Layout::Split {
                    axis,
                    children: vec![(Layout::Leaf(target), 0.5), (Layout::Leaf(new), 0.5)],
                };
                true
            }
            Layout::Leaf(_) => false,
            Layout::Split {
                axis: a, children, ..
            } => {
                let direct = children
                    .iter()
                    .position(|(c, _)| matches!(c, Layout::Leaf(l) if *l == target));
                match direct {
                    Some(i) if *a == axis => {
                        let half = children[i].1 / 2.0;
                        children[i].1 = half;
                        children.insert(i + 1, (Layout::Leaf(new), half));
                        true
                    }
                    Some(i) => {
                        children[i].0 = Layout::Split {
                            axis,
                            children: vec![(Layout::Leaf(target), 0.5), (Layout::Leaf(new), 0.5)],
                        };
                        true
                    }
                    None => children
                        .iter_mut()
                        .any(|(c, _)| c.split_leaf(target, axis, new)),
                }
            }
        };
        if done {
            self.normalize();
        }
        done
    }

    /// Restore the tree rules after a change: children first, then merge child splits of the
    /// parent's axis into it (their ratios scaled into the child's share), replace a split with one
    /// child by that child, and make the ratios positive and sum to one.
    pub fn normalize(&mut self) {
        let Layout::Split { axis, children } = self else {
            return;
        };
        for (c, _) in children.iter_mut() {
            c.normalize();
        }
        let axis = *axis;
        let mut flat: Vec<(Layout, f32)> = Vec::with_capacity(children.len());
        for (c, r) in std::mem::take(children) {
            match c {
                Layout::Split {
                    axis: ca,
                    children: inner,
                } if ca == axis => {
                    let total: f32 = inner.iter().map(|(_, ir)| *ir).sum();
                    for (ic, ir) in inner {
                        flat.push((ic, if total > 0.0 { r * ir / total } else { r }));
                    }
                }
                other => flat.push((other, r)),
            }
        }
        // Ratios must be usable numbers.
        for (_, r) in flat.iter_mut() {
            if !(r.is_finite() && *r > 0.0) {
                *r = 0.01;
            }
        }
        let sum: f32 = flat.iter().map(|(_, r)| *r).sum();
        for (_, r) in flat.iter_mut() {
            *r /= sum;
        }
        if flat.len() == 1 {
            if let Some((only, _)) = flat.pop() {
                *self = only;
            }
        } else {
            *children = flat;
        }
    }

    /// Swap the positions of leaves `a` and `b` in one pass, keeping ratios intact.
    /// False when `a == b` or either is missing.
    pub fn swap_leaves(&mut self, a: PaneId, b: PaneId) -> bool {
        if a == b || !self.contains(a) || !self.contains(b) {
            return false;
        }
        self.swap_inner(a, b);
        true
    }

    fn swap_inner(&mut self, a: PaneId, b: PaneId) {
        match self {
            Layout::Leaf(l) => {
                if *l == a {
                    *l = b;
                } else if *l == b {
                    *l = a;
                }
            }
            Layout::Split { children, .. } => {
                for (c, _) in children.iter_mut() {
                    c.swap_inner(a, b);
                }
            }
        }
    }

    /// Flip the axis (`Horizontal <-> Vertical`) of the immediate parent split containing
    /// `Leaf(pane)`, then normalize so any newly matching nested splits merge cleanly.
    /// Returns `false` if `self` is a single leaf or `pane` is not in the tree.
    pub fn rotate_split_of(&mut self, pane: PaneId) -> bool {
        let changed = self.rotate_split_inner(pane);
        if changed {
            self.normalize();
        }
        changed
    }

    fn rotate_split_inner(&mut self, pane: PaneId) -> bool {
        let Layout::Split { axis, children } = self else {
            return false;
        };
        if children
            .iter()
            .any(|(c, _)| matches!(c, Layout::Leaf(id) if *id == pane))
        {
            *axis = match *axis {
                Axis::Horizontal => Axis::Vertical,
                Axis::Vertical => Axis::Horizontal,
            };
            return true;
        }
        children.iter_mut().any(|(c, _)| c.rotate_split_inner(pane))
    }

    /// Recursively reset every split node's child ratios to equal shares (`1 / len`), then
    /// normalize. Returns `true` if any ratio changed.
    pub fn equalize(&mut self) -> bool {
        let changed = self.equalize_inner();
        if changed {
            self.normalize();
        }
        changed
    }

    fn equalize_inner(&mut self) -> bool {
        let Layout::Split { children, .. } = self else {
            return false;
        };
        let mut changed = false;
        for (c, _) in children.iter_mut() {
            if c.equalize_inner() {
                changed = true;
            }
        }
        if !children.is_empty() {
            let target = 1.0 / children.len() as f32;
            for (_, r) in children.iter_mut() {
                if (*r - target).abs() > 1e-5 {
                    *r = target;
                    changed = true;
                }
            }
        }
        changed
    }

    /// The tree rules, as a result: Err says which one is broken.
    pub fn check(&self) -> Result<(), String> {
        let mut seen = std::collections::HashSet::new();
        self.check_into(None, &mut seen)
    }

    fn check_into(
        &self,
        parent: Option<Axis>,
        seen: &mut std::collections::HashSet<PaneId>,
    ) -> Result<(), String> {
        match self {
            Layout::Leaf(id) => {
                if seen.insert(*id) {
                    Ok(())
                } else {
                    Err(format!("pane {id:?} appears twice"))
                }
            }
            Layout::Split { axis, children } => {
                if children.len() < 2 {
                    return Err("a split has fewer than two children".into());
                }
                if parent == Some(*axis) {
                    return Err("a split is nested in a split of the same axis".into());
                }
                let sum: f32 = children.iter().map(|(_, r)| *r).sum();
                if children.iter().any(|(_, r)| !(r.is_finite() && *r > 0.0))
                    || (sum - 1.0).abs() > 1e-3
                {
                    return Err(format!("ratios are not positive and one in total ({sum})"));
                }
                children
                    .iter()
                    .try_for_each(|(c, _)| c.check_into(Some(*axis), seen))
            }
        }
    }
}

/// One entry of the tab strip.
#[derive(Clone, Debug)]
pub struct Tab {
    /// Identity for strip operations only (select, reorder, close button); never a session identity.
    pub id: u64,
    /// Shown on the strip: the user's name, else the origin (first) pane's label
    /// (`Workspace::refresh_titles`).
    pub title: String,
    /// The pane the tab was created with: its label is the tab's automatic label for as long as it
    /// exists (then the first pane of the layout takes over and becomes the origin). A tab built from
    /// another one (`feat/drop-tab-to-split`: dock a tab as a split) keeps the target tab's origin
    /// and name.
    pub origin: PaneId,
    /// The name the user gave the tab ("Rename tab"), kept for the tab's life. `None`: automatic.
    pub name: Option<String>,
    /// Tiled tree of the tab. `None` only when every pane of the tab is in `floating`.
    pub layout: Option<Layout>,
    /// Panes floating above the tiled area, with normalised `0.0..=1.0` bounds and z-order.
    pub floating: Vec<FloatingPane>,
    /// The pane that has the tab's keyboard and answers "the session of this tab".
    pub active: PaneId,
    /// A pane shown alone at the tab's full size. Always the active pane, and only while the tab
    /// has two or more panes (see the module docs for when it ends).
    pub zoomed: Option<PaneId>,
    /// Pinned tabs stay at the start of the strip (`0..pinned_count`) and have close protection.
    pub pinned: bool,
    /// Optional lightweight tab group this tab belongs to (`Workspace::tab_groups`).
    pub group_id: Option<u64>,
}

/// What the screen says about a zoomed tab, computed from the tab's own zoom state and layout at
/// draw time (nothing is stored).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZoomIndicator {
    /// 1-based place of the zoomed pane in the layout order.
    pub index: usize,
    /// Panes in the tab, the hidden ones included.
    pub count: usize,
}

impl ZoomIndicator {
    /// The chip's text. The app's own words; nothing from a terminal or a server.
    pub fn chip_text(&self) -> String {
        format!("Zoomed, 1 of {}", self.count)
    }
}

impl Tab {
    /// Whether `id` belongs to this tab (either tiled or floating).
    pub fn contains(&self, id: PaneId) -> bool {
        self.layout.as_ref().is_some_and(|l| l.contains(id))
            || self.floating.iter().any(|f| f.pane_id == id)
    }

    pub fn is_floating(&self, id: PaneId) -> bool {
        self.floating.iter().any(|f| f.pane_id == id)
    }

    pub fn floating_pane(&self, id: PaneId) -> Option<&FloatingPane> {
        self.floating.iter().find(|f| f.pane_id == id)
    }

    /// Floating panes sorted bottom-to-top by `z`.
    pub fn floating_ordered(&self) -> Vec<&FloatingPane> {
        let mut out: Vec<&FloatingPane> = self.floating.iter().collect();
        out.sort_by_key(|f| (f.z, f.pane_id));
        out
    }

    /// Highest-z floating pane, if any.
    pub fn top_floating(&self) -> Option<PaneId> {
        self.floating
            .iter()
            .max_by_key(|f| (f.z, f.pane_id))
            .map(|f| f.pane_id)
    }

    /// Number of tiled panes in this tab.
    pub fn tiled_count(&self) -> usize {
        self.layout.as_ref().map_or(0, Layout::leaf_count)
    }

    /// Total number of panes in this tab (tiled + floating).
    pub fn pane_count(&self) -> usize {
        self.tiled_count() + self.floating.len()
    }

    /// All tiled pane ids in layout order.
    pub fn tiled_leaves(&self) -> Vec<PaneId> {
        self.layout.as_ref().map(Layout::leaves).unwrap_or_default()
    }

    /// Every pane id in the tab: tiled leaves in layout order, then floating panes in z-order.
    pub fn all_panes(&self) -> Vec<PaneId> {
        let mut out = self.tiled_leaves();
        for f in self.floating_ordered() {
            out.push(f.pane_id);
        }
        out
    }

    pub fn any_pane(&self, mut f: impl FnMut(PaneId) -> bool) -> bool {
        self.layout.as_ref().is_some_and(|l| l.any_leaf(&mut f))
            || self.floating.iter().any(|fp| f(fp.pane_id))
    }

    pub fn for_each_pane(&self, mut f: impl FnMut(PaneId)) {
        if let Some(l) = &self.layout {
            l.for_each_leaf(&mut f);
        }
        for fp in self.floating_ordered() {
            f(fp.pane_id);
        }
    }

    pub fn find_pane<T>(&self, mut f: impl FnMut(PaneId) -> Option<T>) -> Option<T> {
        if let Some(hit) = self.layout.as_ref().and_then(|l| l.find_leaf(&mut f)) {
            return Some(hit);
        }
        self.floating_ordered()
            .into_iter()
            .find_map(|fp| f(fp.pane_id))
    }

    /// Re-number floating `z` values to `1..=n`, optionally placing `top` last.
    fn normalize_z(&mut self, top: Option<PaneId>) {
        self.floating.sort_by_key(|f| {
            let is_top = top == Some(f.pane_id);
            (is_top, f.z, f.pane_id)
        });
        for (i, f) in self.floating.iter_mut().enumerate() {
            f.z = (i + 1) as u32;
        }
    }

    fn first_available(&self) -> Option<PaneId> {
        self.layout
            .as_ref()
            .and_then(Layout::try_first_leaf)
            .or_else(|| self.top_floating())
    }

    /// The pane whose label the tab shows: its origin while that pane is in the tab, else the first
    /// pane of the layout (or top floating pane).
    pub fn label_pane(&self) -> PaneId {
        if self.contains(self.origin) {
            self.origin
        } else {
            self.first_available().unwrap_or(self.active)
        }
    }

    /// Every pane's rectangle in `area` for this tab only. A zoomed pane has the whole area;
    /// hidden panes keep their tiled or floating rectangles.
    pub fn pane_rects(&self, area: Rect) -> Vec<(PaneId, Rect)> {
        let mut out = Vec::new();
        if let Some(l) = &self.layout {
            for (id, r) in l.rects(area) {
                out.push((id, if self.zoomed == Some(id) { area } else { r }));
            }
        }
        for f in self.floating_ordered() {
            let r = if self.zoomed == Some(f.pane_id) {
                area
            } else {
                f.rect.to_pixels(area)
            };
            out.push((f.pane_id, r));
        }
        out
    }

    /// None unless the tab is zoomed on a pane that is in this tab among two or more panes.
    pub fn zoom_indicator(&self) -> Option<ZoomIndicator> {
        let z = self.zoomed?;
        let mut pos = None;
        let mut count = 0usize;
        self.for_each_pane(|id| {
            if id == z && pos.is_none() {
                pos = Some(count);
            }
            count += 1;
        });
        let pos = pos?;
        (count >= 2).then_some(ZoomIndicator {
            index: pos + 1,
            count,
        })
    }
}

/// Result of [`Workspace::move_pane_to_split_checked`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneMoveResult {
    Done,
    SamePane,
    Gone,
    NoRoom,
}

/// What a pane's state must offer the workspace.
pub trait PaneEntry {
    /// The pane's own (already sanitised) title.
    fn pane_title(&self) -> &str;
    fn set_pane_title(&mut self, title: String);
}

/// What closing a pane did to its tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabFate {
    /// The tab stays (it has other panes); `active` is its active pane afterwards.
    Kept { tab: usize, active: PaneId },
    /// That was the last pane: the tab at this index was removed.
    Removed { tab: usize, tab_id: u64 },
}

/// A tab removed whole from one workspace to be inserted into another window's workspace,
/// keeping its entire layout tree, ratios, zoom, origin, name, active pane, and all pane states.
pub struct DetachedTab<S> {
    pub tab: Tab,
    pub panes: Vec<(PaneId, S)>,
    /// The tab names these panes remember from tabs docked into them (`Workspace::
    /// came_from_tab_name`): they belong to the panes, so they travel with them.
    pub came_from_tab_name: Vec<(PaneId, String)>,
}

impl<S> DetachedTab<S> {
    /// Every pane id owned by this detached tab, in layout order.
    pub fn pane_ids(&self) -> Vec<PaneId> {
        self.panes.iter().map(|(id, _)| *id).collect()
    }
}

/// What detaching a pane into a new tab did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DetachedPane {
    pub source_tab: usize,
    pub source_active: PaneId,
    pub new_tab: usize,
}

/// The tabs, the active tab, and the map of every pane's state.
pub struct Workspace<S> {
    pub tabs: Vec<Tab>,
    /// Index of the active tab (a strip operation).
    pub active: usize,
    /// Named & coloured tab groups in this window.
    pub tab_groups: Vec<TabGroup>,
    panes: HashMap<PaneId, S>,
    /// The name of a tab the user named that was docked into another tab, by the pane that was
    /// its origin: splitting that pane out into a tab of its own gives the name back
    /// (`detach_pane_to_new_tab`). Used up when it is given back; entries of panes that are gone
    /// are dropped at the next dock. It belongs to the pane: it moves with the pane's tab to
    /// another window (`DetachedTab::came_from_tab_name`), is dropped when the tab that hosts
    /// the pane is renamed (`set_tab_name`), and is saved with the session
    /// (`Workspace::docked_tab_names`, `set_docked_tab_name`).
    pub(super) came_from_tab_name: HashMap<PaneId, String>,
}

impl<S> Default for Workspace<S> {
    fn default() -> Self {
        Workspace {
            tabs: Vec::new(),
            active: 0,
            tab_groups: Vec::new(),
            panes: HashMap::new(),
            came_from_tab_name: HashMap::new(),
        }
    }
}

impl<S> Workspace<S> {
    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }

    /// Add a tab with one pane and return its index.
    pub fn push_tab(&mut self, tab_id: u64, title: String, pane: PaneId, state: S) -> usize {
        self.panes.insert(pane, state);
        self.tabs.push(Tab {
            id: tab_id,
            title,
            name: None,
            origin: pane,
            layout: Some(Layout::Leaf(pane)),
            floating: Vec::new(),
            active: pane,
            zoomed: None,
            pinned: false,
            group_id: None,
        });
        self.tabs.len() - 1
    }

    /// Add a tab with a full pre-built layout tree and all of its leaf states, returning its index.
    ///
    /// Returns `None` without modifying the workspace if `tab_id` already exists, `layout` fails
    /// [`Layout::check`] (e.g., duplicate `PaneId`s or invalid ratios), `panes` does not match
    /// `layout`'s leaves 1-to-1, or any leaf `PaneId` already belongs to another tab.
    pub fn push_layout_tab(
        &mut self,
        tab_id: u64,
        title: String,
        name: Option<String>,
        mut layout: Layout,
        panes: Vec<(PaneId, S)>,
    ) -> Option<usize> {
        if self.tab_index_by_id(tab_id).is_some() {
            return None;
        }
        layout.normalize();
        layout.check().ok()?;
        let leaves = layout.leaves();
        if leaves.is_empty() || panes.len() != leaves.len() {
            return None;
        }
        let leaf_set: std::collections::HashSet<PaneId> = leaves.iter().copied().collect();
        let mut seen = std::collections::HashSet::with_capacity(panes.len());
        for (id, _) in &panes {
            if !leaf_set.contains(id) || !seen.insert(*id) || self.panes.contains_key(id) {
                return None;
            }
        }
        let first = layout.first_leaf();
        for (id, state) in panes {
            self.panes.insert(id, state);
        }
        self.tabs.push(Tab {
            id: tab_id,
            title,
            name,
            origin: first,
            layout: Some(layout),
            floating: Vec::new(),
            active: first,
            zoomed: None,
            pinned: false,
            group_id: None,
        });
        self.debug_check();
        Some(self.tabs.len() - 1)
    }

    /// Atomically replace an existing tab's tiled layout tree (e.g. from tmux `%layout-change`),
    /// inserting `added_panes` and removing any old panes no longer present in `layout`.
    /// Preserves tab id, name, active/origin pane if still present, and upholds all workspace
    /// invariants. Returns the removed pane states, or `None` if `tab_id` is missing or `layout`
    /// fails [`Layout::check`] or references panes belonging to another tab or missing from both
    /// the tab and `added_panes`.
    pub fn sync_tab_layout(
        &mut self,
        tab_id: u64,
        mut layout: Layout,
        added_panes: Vec<(PaneId, S)>,
    ) -> Option<Vec<(PaneId, S)>> {
        let tab_idx = self.tab_index_by_id(tab_id)?;
        layout.normalize();
        layout.check().ok()?;
        let new_leaves = layout.leaves();
        if new_leaves.is_empty() {
            return None;
        }
        let mut added_ids = std::collections::HashSet::with_capacity(added_panes.len());
        for (id, _) in &added_panes {
            if !added_ids.insert(*id) || self.panes.contains_key(id) {
                return None;
            }
        }
        // Every leaf in `layout` must be either already in this tab or newly provided in `added_panes`,
        // and must never belong to a different tab.
        for &leaf in &new_leaves {
            if self.tab_index_of(leaf).is_some_and(|i| i != tab_idx) {
                return None;
            }
            let in_tab = self.tabs[tab_idx].contains(leaf);
            let is_added = added_ids.contains(&leaf);
            if !in_tab && !is_added {
                return None;
            }
        }
        let new_set: std::collections::HashSet<PaneId> = new_leaves.iter().copied().collect();
        // Every provided added pane must actually appear in `layout` so no orphan state is inserted.
        if added_panes.iter().any(|(id, _)| !new_set.contains(id)) {
            return None;
        }
        let old_panes = self.tabs[tab_idx].all_panes();
        let mut removed = Vec::new();
        for old in old_panes {
            if !new_set.contains(&old)
                && let Some(st) = self.panes.remove(&old)
            {
                removed.push((old, st));
            }
        }
        for (id, st) in added_panes {
            self.panes.insert(id, st);
        }
        let first = layout.first_leaf();
        let tab = &mut self.tabs[tab_idx];
        tab.floating.clear();
        tab.layout = Some(layout);
        if !new_set.contains(&tab.origin) {
            tab.origin = first;
        }
        if !new_set.contains(&tab.active) {
            tab.active = first;
        }
        if tab
            .zoomed
            .is_some_and(|z| !new_set.contains(&z) || new_leaves.len() < 2)
        {
            tab.zoomed = None;
        }
        self.debug_check();
        Some(removed)
    }

    /// Replace `old` in its tab's layout tree or floating layer with `new` and `state` in place
    /// (preserving all split axes, ratios, floating rect, tab name and tab id). Returns the removed
    /// state and tab index.
    pub fn replace_pane_in_place(
        &mut self,
        old: PaneId,
        new: PaneId,
        state: S,
    ) -> Option<(S, usize)> {
        let i = self.tab_index_of(old)?;
        if self.panes.contains_key(&new) {
            return None;
        }
        let replaced_tiled = self.tabs[i]
            .layout
            .as_mut()
            .is_some_and(|l| l.replace_leaf(old, new));
        let replaced_float = if !replaced_tiled {
            if let Some(f) = self.tabs[i].floating.iter_mut().find(|f| f.pane_id == old) {
                f.pane_id = new;
                true
            } else {
                false
            }
        } else {
            false
        };
        if !replaced_tiled && !replaced_float {
            return None;
        }
        let prev = self.panes.remove(&old)?;
        self.panes.insert(new, state);
        let t = &mut self.tabs[i];
        if t.origin == old {
            t.origin = new;
        }
        if t.active == old {
            t.active = new;
        }
        if t.zoomed == Some(old) {
            t.zoomed = Some(new);
        }
        // The name a docked tab left with its origin pane follows the pane.
        if let Some(name) = self.came_from_tab_name.remove(&old) {
            self.came_from_tab_name.insert(new, name);
        }
        self.debug_check();
        Some((prev, i))
    }

    /// Split the pane `target`: the new pane `pane` goes next to it (after it) along `axis` and
    /// becomes its tab's active pane. Ends the tab's zoom. Returns the tab's index, or None (and
    /// adds nothing) when `target` is not in a tiled layout.
    pub fn split_pane(
        &mut self,
        target: PaneId,
        axis: Axis,
        pane: PaneId,
        state: S,
    ) -> Option<usize> {
        let i = self.tab_index_of(target)?;
        if self.panes.contains_key(&pane) {
            return None;
        }
        let layout = self.tabs[i].layout.as_mut()?;
        if !layout.split_leaf(target, axis, pane) {
            return None;
        }
        self.panes.insert(pane, state);
        let t = &mut self.tabs[i];
        t.active = pane;
        t.zoomed = None;
        self.debug_check();
        Some(i)
    }

    /// Show the tab's active pane alone, or bring the others back. None when the tab has one
    /// pane (nothing to zoom out of), else whether the tab is zoomed now.
    pub fn toggle_zoom(&mut self, tab: usize) -> Option<bool> {
        let t = self.tabs.get_mut(tab)?;
        if t.pane_count() < 2 {
            t.zoomed = None;
            return None;
        }
        t.zoomed = match t.zoomed {
            Some(_) => None,
            None => Some(t.active),
        };
        Some(t.zoomed.is_some())
    }

    /// End the zoom of a tab (a split, a resize or a focus move was asked for). True when it was zoomed.
    pub fn end_zoom(&mut self, tab: usize) -> bool {
        self.tabs
            .get_mut(tab)
            .is_some_and(|t| t.zoomed.take().is_some())
    }

    /// Detach a tiled pane into the floating layer with a sensible centred/offset default size.
    pub fn float_pane(&mut self, pane_id: PaneId) -> bool {
        self.float_pane_in(pane_id, Rect::new(0.0, 0.0, 1000.0, 600.0))
    }

    /// Detach a tiled pane into the floating layer, sized cleanly within `area`.
    pub fn float_pane_in(&mut self, pane_id: PaneId, area: Rect) -> bool {
        let Some(i) = self.tab_index_of(pane_id) else {
            return false;
        };
        if self.tabs[i].is_floating(pane_id) {
            return false;
        }
        let Some(layout) = self.tabs[i].layout.as_mut() else {
            return false;
        };
        match layout.remove(pane_id) {
            Removed::NotFound => return false,
            Removed::Empty => self.tabs[i].layout = None,
            Removed::Done => {}
        }
        let t = &mut self.tabs[i];
        let rect = FloatRect::default_for(t.floating.len(), area);
        t.floating.push(FloatingPane {
            pane_id,
            rect,
            z: 0,
        });
        t.normalize_z(Some(pane_id));
        t.active = pane_id;
        t.zoomed = None;
        self.debug_check();
        true
    }

    /// Dock a floating pane back into its tab's tiled tree.
    pub fn dock_pane(&mut self, pane_id: PaneId) -> bool {
        self.dock_pane_in(pane_id, Rect::new(0.0, 0.0, 1000.0, 600.0))
    }

    /// Dock a floating pane back into its tab's tiled tree using `area` to pick the split axis.
    pub fn dock_pane_in(&mut self, pane_id: PaneId, area: Rect) -> bool {
        let Some(i) = self.tab_index_of(pane_id) else {
            return false;
        };
        let Some(pos) = self.tabs[i]
            .floating
            .iter()
            .position(|f| f.pane_id == pane_id)
        else {
            return false;
        };
        self.tabs[i].floating.remove(pos);
        let t = &mut self.tabs[i];
        match &mut t.layout {
            None => {
                t.layout = Some(Layout::Leaf(pane_id));
            }
            Some(l) => {
                let target = if l.contains(t.active) {
                    t.active
                } else {
                    l.last_leaf()
                };
                let axis = l
                    .rect_of(area, target)
                    .map_or(Axis::Horizontal, |r| SplitDirection::Auto.axis(r));
                l.split_leaf(target, axis, pane_id);
            }
        }
        t.normalize_z(None);
        t.active = pane_id;
        t.zoomed = None;
        self.debug_check();
        true
    }

    /// Toggle `pane_id` between floating and tiled. Returns `Some(true)` if now floating,
    /// `Some(false)` if now tiled, or `None` if `pane_id` does not exist.
    pub fn toggle_float_pane(&mut self, pane_id: PaneId) -> Option<bool> {
        self.toggle_float_pane_in(pane_id, Rect::new(0.0, 0.0, 1000.0, 600.0))
    }

    pub fn toggle_float_pane_in(&mut self, pane_id: PaneId, area: Rect) -> Option<bool> {
        let i = self.tab_index_of(pane_id)?;
        if self.tabs[i].is_floating(pane_id) {
            self.dock_pane_in(pane_id, area).then_some(false)
        } else {
            self.float_pane_in(pane_id, area).then_some(true)
        }
    }

    /// Bring a floating pane to the top of its tab's z-order.
    pub fn raise_floating(&mut self, pane_id: PaneId) -> bool {
        let Some(i) = self.tab_index_of(pane_id) else {
            return false;
        };
        if !self.tabs[i].is_floating(pane_id) {
            return false;
        }
        self.tabs[i].normalize_z(Some(pane_id));
        self.debug_check();
        true
    }

    /// Move a floating pane to `rect`, strictly clamped inside `0.0..=1.0` with minimum size
    /// enforced for `area`.
    pub fn move_floating(&mut self, pane_id: PaneId, rect: FloatRect, area: Rect) -> bool {
        self.set_floating_rect(pane_id, rect, area)
    }

    /// Resize a floating pane to `rect`, strictly clamped inside `0.0..=1.0` with minimum size
    /// enforced for `area`.
    pub fn resize_floating(&mut self, pane_id: PaneId, rect: FloatRect, area: Rect) -> bool {
        self.set_floating_rect(pane_id, rect, area)
    }

    fn set_floating_rect(&mut self, pane_id: PaneId, rect: FloatRect, area: Rect) -> bool {
        let Some(i) = self.tab_index_of(pane_id) else {
            return false;
        };
        let Some(fp) = self.tabs[i]
            .floating
            .iter_mut()
            .find(|f| f.pane_id == pane_id)
        else {
            return false;
        };
        fp.rect = rect.clamp_in(area);
        self.debug_check();
        true
    }

    /// Snap `pane_id` to `zone` (floating it first if it is tiled).
    pub fn snap_floating(&mut self, pane_id: PaneId, zone: SnapZone, area: Rect) -> bool {
        let Some(i) = self.tab_index_of(pane_id) else {
            return false;
        };
        if !self.tabs[i].is_floating(pane_id) && !self.float_pane_in(pane_id, area) {
            return false;
        }
        let clamped = zone.rect().clamp_in(area);
        if let Some(fp) = self.tabs[i]
            .floating
            .iter_mut()
            .find(|f| f.pane_id == pane_id)
        {
            fp.rect = clamped;
        }
        self.tabs[i].normalize_z(Some(pane_id));
        self.tabs[i].active = pane_id;
        self.tabs[i].zoomed = None;
        self.debug_check();
        true
    }

    /// Swap the slots of `a` and `b` (tiled<->tiled, floating<->tiled, or floating<->floating,
    /// within the same tab or across tabs). Ends zoom on affected tab(s).
    pub fn swap_panes(&mut self, a: PaneId, b: PaneId) -> bool {
        if a == b {
            return false;
        }
        let (Some(ta), Some(tb)) = (self.tab_index_of(a), self.tab_index_of(b)) else {
            return false;
        };
        if ta == tb {
            let t = &mut self.tabs[ta];
            let ia = t.floating.iter().position(|f| f.pane_id == a);
            let ib = t.floating.iter().position(|f| f.pane_id == b);
            match (ia, ib) {
                (None, None) => {
                    let Some(l) = t.layout.as_mut() else {
                        return false;
                    };
                    if !l.swap_leaves(a, b) {
                        return false;
                    }
                }
                (Some(pa), Some(pb)) => {
                    let ra = t.floating[pa].rect;
                    let za = t.floating[pa].z;
                    t.floating[pa].rect = t.floating[pb].rect;
                    t.floating[pa].z = t.floating[pb].z;
                    t.floating[pb].rect = ra;
                    t.floating[pb].z = za;
                }
                (Some(pa), None) => {
                    let Some(l) = t.layout.as_mut() else {
                        return false;
                    };
                    if !l.replace_leaf(b, a) {
                        return false;
                    }
                    t.floating[pa].pane_id = b;
                }
                (None, Some(pb)) => {
                    let Some(l) = t.layout.as_mut() else {
                        return false;
                    };
                    if !l.replace_leaf(a, b) {
                        return false;
                    }
                    t.floating[pb].pane_id = a;
                }
            }
            t.zoomed = None;
            t.normalize_z(t.is_floating(t.active).then_some(t.active));
        } else {
            let replace_in = |tab: &mut Tab, old: PaneId, new: PaneId| -> bool {
                if let Some(fp) = tab.floating.iter_mut().find(|f| f.pane_id == old) {
                    fp.pane_id = new;
                } else if let Some(l) = tab.layout.as_mut() {
                    if !l.replace_leaf(old, new) {
                        return false;
                    }
                } else {
                    return false;
                }
                if tab.origin == old {
                    tab.origin = new;
                }
                if tab.active == old {
                    tab.active = new;
                }
                tab.zoomed = None;
                true
            };
            let (first, second) = if ta < tb {
                let (left, right) = self.tabs.split_at_mut(tb);
                (&mut left[ta], &mut right[0])
            } else {
                let (left, right) = self.tabs.split_at_mut(ta);
                (&mut right[0], &mut left[tb])
            };
            if !replace_in(first, a, b) || !replace_in(second, b, a) {
                return false;
            }
        }
        self.debug_check();
        true
    }

    /// Remove `pane` from tab `tab_idx` without dropping its state from `self.panes`. Returns
    /// `true` if `tab_idx` became empty and was removed.
    fn detach_from_tab(&mut self, tab_idx: usize, pane: PaneId) -> bool {
        let mut emptied = false;
        if let Some(pos) = self.tabs[tab_idx]
            .floating
            .iter()
            .position(|f| f.pane_id == pane)
        {
            self.tabs[tab_idx].floating.remove(pos);
            if self.tabs[tab_idx].layout.is_none() && self.tabs[tab_idx].floating.is_empty() {
                emptied = true;
            } else {
                let t = &mut self.tabs[tab_idx];
                t.normalize_z(None);
                if t.origin == pane {
                    t.origin = t.first_available().unwrap_or(t.active);
                }
                if t.active == pane {
                    t.active = t
                        .top_floating()
                        .or_else(|| t.layout.as_ref().and_then(Layout::try_first_leaf))
                        .unwrap_or(t.origin);
                }
                if t.zoomed == Some(pane) || t.pane_count() < 2 {
                    t.zoomed = None;
                }
            }
        } else if let Some(layout) = self.tabs[tab_idx].layout.as_mut() {
            let next = layout.neighbour_of(pane);
            match layout.remove(pane) {
                Removed::NotFound => return false,
                Removed::Empty => {
                    self.tabs[tab_idx].layout = None;
                    if self.tabs[tab_idx].floating.is_empty() {
                        emptied = true;
                    } else {
                        let t = &mut self.tabs[tab_idx];
                        let fallback = t.top_floating().unwrap_or(t.active);
                        if t.origin == pane {
                            t.origin = fallback;
                        }
                        if t.active == pane {
                            t.active = fallback;
                        }
                        if t.zoomed == Some(pane) || t.pane_count() < 2 {
                            t.zoomed = None;
                        }
                    }
                }
                Removed::Done => {
                    let t = &mut self.tabs[tab_idx];
                    if t.origin == pane {
                        t.origin = t.first_available().unwrap_or(t.active);
                    }
                    if t.active == pane {
                        t.active = next.or_else(|| t.first_available()).unwrap_or(t.origin);
                    }
                    if t.zoomed == Some(pane) || t.pane_count() < 2 {
                        t.zoomed = None;
                    }
                }
            }
        }
        if emptied {
            self.tabs.remove(tab_idx);
            self.active = crate::ui::tabs::after_close(self.active, tab_idx, self.tabs.len());
            self.prune_empty_tab_groups();
        }
        emptied
    }

    /// Move `src` (tiled or floating, same tab or another tab) to split beside `dst` on `side`.
    pub fn move_pane_to_split(&mut self, src: PaneId, dst: PaneId, side: Dir) -> bool {
        self.plan_and_move_split(src, dst, side, None) == PaneMoveResult::Done
    }

    /// Move `src` to split beside `dst` on `side` only if the resulting layout fits `area` with
    /// minimum pane sizes.
    pub fn move_pane_to_split_checked(
        &mut self,
        src: PaneId,
        dst: PaneId,
        side: Dir,
        area: Rect,
        header: &dyn Fn(PaneId) -> f32,
    ) -> PaneMoveResult {
        self.plan_and_move_split(src, dst, side, Some((area, header)))
    }

    /// Query whether `move_pane_to_split_checked` would be refused without changing anything.
    pub fn move_pane_refusal(
        &self,
        src: PaneId,
        dst: PaneId,
        side: Dir,
        area: Rect,
        header: &dyn Fn(PaneId) -> f32,
    ) -> Option<PaneMoveResult> {
        self.plan_split_layout(src, dst, side, Some((area, header)))
            .err()
    }

    fn plan_split_layout(
        &self,
        src: PaneId,
        dst: PaneId,
        side: Dir,
        check_fit: Option<(Rect, &dyn Fn(PaneId) -> f32)>,
    ) -> Result<(usize, usize, Layout), PaneMoveResult> {
        if src == dst {
            return Err(PaneMoveResult::SamePane);
        }
        let (Some(src_tab), Some(dst_tab)) = (self.tab_index_of(src), self.tab_index_of(dst))
        else {
            return Err(PaneMoveResult::Gone);
        };
        let Some(dst_layout) = self.tabs[dst_tab].layout.as_ref() else {
            return Err(PaneMoveResult::Gone);
        };
        if !dst_layout.contains(dst) {
            return Err(PaneMoveResult::Gone);
        }
        let mut after = dst_layout.clone();
        if src_tab == dst_tab && after.contains(src) {
            match after.remove(src) {
                Removed::Empty | Removed::NotFound => return Err(PaneMoveResult::Gone),
                Removed::Done => {}
            }
        }
        if !after.insert_beside(dst, side, Layout::Leaf(src)) {
            return Err(PaneMoveResult::Gone);
        }
        if let Some((area, header)) = check_fit
            && !fits(&after, area, header)
        {
            return Err(PaneMoveResult::NoRoom);
        }
        Ok((src_tab, dst_tab, after))
    }

    fn plan_and_move_split(
        &mut self,
        src: PaneId,
        dst: PaneId,
        side: Dir,
        check_fit: Option<(Rect, &dyn Fn(PaneId) -> f32)>,
    ) -> PaneMoveResult {
        let (src_tab, dst_tab, after) = match self.plan_split_layout(src, dst, side, check_fit) {
            Ok(p) => p,
            Err(e) => return e,
        };
        let shown_id = self.tabs.get(self.active).map(|t| t.id);
        let src_tab_id = self.tabs[src_tab].id;
        let dst_tab_id = self.tabs[dst_tab].id;
        let saved_origin = (src_tab == dst_tab).then(|| self.tabs[src_tab].origin);
        self.detach_from_tab(src_tab, src);
        let Some(dst_idx) = self.tab_index_by_id(dst_tab_id) else {
            return PaneMoveResult::Gone;
        };
        let t = &mut self.tabs[dst_idx];
        t.layout = Some(after);
        if let Some(origin) = saved_origin {
            t.origin = origin;
        }
        t.active = src;
        t.zoomed = None;
        let keep = shown_id
            .filter(|&id| id != src_tab_id || self.tab_index_by_id(id).is_some())
            .unwrap_or(dst_tab_id);
        self.active = self.tab_index_by_id(keep).unwrap_or(dst_idx);
        self.debug_check();
        PaneMoveResult::Done
    }

    /// Move `pane_id` into another tab `target_tab_id` (docked as a split or sole leaf).
    pub fn move_pane_to_tab(&mut self, pane_id: PaneId, target_tab_id: u64) -> bool {
        let Some(src_tab) = self.tab_index_of(pane_id) else {
            return false;
        };
        let Some(dst_tab) = self.tab_index_by_id(target_tab_id) else {
            return false;
        };
        if src_tab == dst_tab {
            return false;
        }
        self.detach_from_tab(src_tab, pane_id);
        let Some(dst_idx) = self.tab_index_by_id(target_tab_id) else {
            return false;
        };
        let t = &mut self.tabs[dst_idx];
        match &mut t.layout {
            None => t.layout = Some(Layout::Leaf(pane_id)),
            Some(l) => {
                let target = l.last_leaf();
                l.split_leaf(target, Axis::Horizontal, pane_id);
            }
        }
        t.active = pane_id;
        t.zoomed = None;
        self.active = dst_idx;
        self.debug_check();
        true
    }

    /// Detach `pane_id` from a multi-pane tab into a new tab at the end of the strip and select it.
    /// Returns `None` if `pane_id` is already the only pane of its tab or missing.
    pub fn detach_pane_to_new_tab(
        &mut self,
        pane_id: PaneId,
        new_tab_id: u64,
        title: String,
    ) -> Option<usize> {
        self.detach_pane(pane_id, new_tab_id, title)
            .map(|d| d.new_tab)
    }

    /// Rotate the immediate parent split containing `pane` in tab `tab`.
    pub fn rotate_split(&mut self, tab: usize, pane: PaneId) -> bool {
        let Some(t) = self.tabs.get_mut(tab) else {
            return false;
        };
        let Some(layout) = t.layout.as_mut() else {
            return false;
        };
        let changed = layout.rotate_split_of(pane);
        if changed {
            t.zoomed = None;
            self.debug_check();
        }
        changed
    }

    /// Reset all split ratios in tab `tab` to equal shares.
    pub fn equalize_splits(&mut self, tab: usize) -> bool {
        let Some(t) = self.tabs.get_mut(tab) else {
            return false;
        };
        let Some(layout) = t.layout.as_mut() else {
            return false;
        };
        let changed = layout.equalize();
        if changed {
            self.debug_check();
        }
        changed
    }

    /// Number of pinned tabs (always contiguous at `0..pinned_count()`).
    pub fn pinned_count(&self) -> usize {
        self.tabs.iter().take_while(|t| t.pinned).count()
    }

    /// Pin or unpin `tab_id`, maintaining the pinned-first partition (`0..pinned_count`) and
    /// preserving the active tab. Returns `true` if state changed.
    pub fn set_tab_pinned(&mut self, tab_id: u64, pinned: bool) -> bool {
        let Some(idx) = self.tab_index_by_id(tab_id) else {
            return false;
        };
        if self.tabs[idx].pinned == pinned {
            return false;
        }
        let shown = self.tabs.get(self.active).map(|t| t.id);
        let old_pinned = self.pinned_count();
        let mut t = self.tabs.remove(idx);
        t.pinned = pinned;
        if pinned {
            // Pinned tabs are always ungrouped so they stay in the dedicated pinned partition.
            t.group_id = None;
        }
        let dest = if pinned {
            // Append at the end of the pinned partition.
            old_pinned.min(self.tabs.len())
        } else {
            // Place at the start of the unpinned partition (right after remaining pinned tabs).
            old_pinned.saturating_sub(1).min(self.tabs.len())
        };
        self.tabs.insert(dest, t);
        if pinned {
            self.prune_empty_tab_groups();
        }
        if let Some(id) = shown {
            self.active = self.tab_index_by_id(id).unwrap_or(0);
        }
        self.debug_check();
        true
    }

    /// Create a new named & coloured tab group and return its id.
    pub fn create_tab_group(&mut self, name: String, color_index: usize) -> u64 {
        let id = alloc_tab_group_id();
        self.tab_groups.push(TabGroup {
            id,
            name,
            color_index: color_index % TAB_GROUP_COLOR_COUNT,
            collapsed: false,
        });
        id
    }

    pub fn tab_group(&self, id: u64) -> Option<&TabGroup> {
        self.tab_groups.iter().find(|g| g.id == id)
    }

    pub fn tab_group_mut(&mut self, id: u64) -> Option<&mut TabGroup> {
        self.tab_groups.iter_mut().find(|g| g.id == id)
    }

    /// Assign `tab_id` to `group_id` (or remove it from any group when `None`). Refuses assigning
    /// a pinned tab to a group; auto-prunes any group left without member tabs.
    pub fn assign_tab_group(&mut self, tab_id: u64, group_id: Option<u64>) -> bool {
        if let Some(gid) = group_id
            && self.tab_group(gid).is_none()
        {
            return false;
        }
        let Some(idx) = self.tab_index_by_id(tab_id) else {
            return false;
        };
        if group_id.is_some() && self.tabs[idx].pinned {
            return false;
        }
        if self.tabs[idx].group_id == group_id {
            return false;
        }
        self.tabs[idx].group_id = group_id;
        self.prune_empty_tab_groups();
        self.debug_check();
        true
    }

    pub fn rename_tab_group(&mut self, group_id: u64, name: String) -> bool {
        let Some(g) = self.tab_group_mut(group_id) else {
            return false;
        };
        if g.name == name {
            return false;
        }
        g.name = name;
        true
    }

    pub fn recolor_tab_group(&mut self, group_id: u64, color_index: usize) -> bool {
        let Some(g) = self.tab_group_mut(group_id) else {
            return false;
        };
        let next = color_index % TAB_GROUP_COLOR_COUNT;
        if g.color_index == next {
            return false;
        }
        g.color_index = next;
        true
    }

    pub fn toggle_tab_group_collapsed(&mut self, group_id: u64) -> Option<bool> {
        let g = self.tab_group_mut(group_id)?;
        g.collapsed = !g.collapsed;
        Some(g.collapsed)
    }

    pub fn delete_tab_group(&mut self, group_id: u64) -> bool {
        let Some(pos) = self.tab_groups.iter().position(|g| g.id == group_id) else {
            return false;
        };
        self.tab_groups.remove(pos);
        for t in &mut self.tabs {
            if t.group_id == Some(group_id) {
                t.group_id = None;
            }
        }
        self.debug_check();
        true
    }

    pub(crate) fn prune_empty_tab_groups(&mut self) {
        self.tab_groups
            .retain(|g| self.tabs.iter().any(|t| t.group_id == Some(g.id)));
    }

    /// Move the tab at `from` so it sits at index `to` (the others shift to make room), staying
    /// within its pinned or unpinned partition. The active tab stays the same tab (the index
    /// follows it); panes, layouts, zoom and each tab's active pane are untouched, since only the
    /// order of `tabs` changes. False, and nothing moves, for a position that is not a tab or when
    /// `from == to` after partition clamping.
    pub fn move_tab(&mut self, from: usize, to: usize) -> bool {
        let n = self.tabs.len();
        if from >= n || to >= n || from == to {
            return false;
        }
        let pinned_n = self.pinned_count();
        let clamped_to = if self.tabs[from].pinned {
            to.min(pinned_n.saturating_sub(1))
        } else {
            to.max(pinned_n).min(n - 1)
        };
        if from == clamped_to {
            return false;
        }
        let shown = self.tabs.get(self.active).map(|t| t.id);
        let t = self.tabs.remove(from);
        self.tabs.insert(clamped_to, t);
        if let Some(id) = shown {
            self.active = self.tab_index_by_id(id).unwrap_or(0);
        }
        self.debug_check();
        true
    }

    /// The rules between the tree, the floating layer, the map, the active pane and the zoom.
    pub fn check(&self) -> Result<(), String> {
        if self.tabs.is_empty() {
            if self.active != 0 {
                return Err(format!(
                    "active tab index {} is non-zero with no tabs",
                    self.active
                ));
            }
        } else if self.active >= self.tabs.len() {
            return Err(format!(
                "active tab index {} is out of bounds for {} tabs",
                self.active,
                self.tabs.len()
            ));
        }
        let mut group_ids = std::collections::HashSet::new();
        for g in &self.tab_groups {
            if !group_ids.insert(g.id) {
                return Err(format!("duplicate tab group id {}", g.id));
            }
        }
        let mut seen_unpinned = false;
        let mut all = std::collections::HashSet::new();
        for t in &self.tabs {
            if t.pinned {
                if seen_unpinned {
                    return Err(format!("pinned tab {} appears after an unpinned tab", t.id));
                }
                if t.group_id.is_some() {
                    return Err(format!("pinned tab {} cannot belong to a tab group", t.id));
                }
            } else {
                seen_unpinned = true;
            }
            if let Some(gid) = t.group_id
                && !group_ids.contains(&gid)
            {
                return Err(format!("tab {} references missing tab group {}", t.id, gid));
            }
            if t.layout.is_none() && t.floating.is_empty() {
                return Err(format!("tab {} has neither tiled nor floating panes", t.id));
            }
            let mut tab_panes = std::collections::HashSet::new();
            if let Some(l) = &t.layout {
                l.check()?;
                for id in l.leaves() {
                    tab_panes.insert(id);
                }
            }
            let mut seen_z = std::collections::HashSet::new();
            for f in &t.floating {
                if !f.rect.is_valid() {
                    return Err(format!(
                        "tab {}: floating pane {:?} has invalid rect {:?}",
                        t.id, f.pane_id, f.rect
                    ));
                }
                if !seen_z.insert(f.z) {
                    return Err(format!("tab {}: duplicate floating z {}", t.id, f.z));
                }
                if !tab_panes.insert(f.pane_id) {
                    return Err(format!(
                        "tab {}: pane {:?} is in both layout and floating or duplicated",
                        t.id, f.pane_id
                    ));
                }
            }
            if !tab_panes.contains(&t.active) {
                return Err(format!("tab {}: the active pane is not in the tab", t.id));
            }
            if let Some(z) = t.zoomed
                && (z != t.active || tab_panes.len() < 2)
            {
                return Err(format!("tab {}: zoom is not on the active pane", t.id));
            }
            for id in tab_panes {
                if !self.panes.contains_key(&id) {
                    return Err(format!("tab {}: pane {id:?} has no state", t.id));
                }
                if !all.insert(id) {
                    return Err(format!("pane {id:?} is in two tabs"));
                }
            }
        }
        match self.panes.keys().find(|k| !all.contains(k)) {
            Some(k) => Err(format!("pane {k:?} has state but no tab")),
            None => Ok(()),
        }
    }

    pub(crate) fn debug_check(&self) {
        if let Err(e) = self.check() {
            debug_assert!(false, "workspace invariant broken: {e}");
        }
    }

    pub fn tab_index_of(&self, pane: PaneId) -> Option<usize> {
        self.tabs.iter().position(|t| t.contains(pane))
    }

    pub fn tab_index_by_id(&self, tab_id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == tab_id)
    }

    /// The pane the user means: the active pane of the active tab. The one resolver.
    pub fn active_pane_id(&self) -> Option<PaneId> {
        self.tabs.get(self.active).map(|t| t.active)
    }

    pub fn active_pane(&self) -> Option<(PaneId, &S)> {
        let id = self.active_pane_id()?;
        self.panes.get(&id).map(|s| (id, s))
    }

    pub fn active_pane_mut(&mut self) -> Option<(PaneId, &mut S)> {
        let id = self.active_pane_id()?;
        self.panes.get_mut(&id).map(|s| (id, s))
    }

    pub fn pane(&self, id: PaneId) -> Option<&S> {
        self.panes.get(&id)
    }

    pub fn pane_mut(&mut self, id: PaneId) -> Option<&mut S> {
        self.panes.get_mut(&id)
    }

    pub fn is_active(&self, id: PaneId) -> bool {
        self.active_pane_id() == Some(id)
    }

    /// Every pane's state, mutably (any order).
    pub fn panes_mut(&mut self) -> impl Iterator<Item = (PaneId, &mut S)> {
        self.panes.iter_mut().map(|(k, v)| (*k, v))
    }

    /// Every pane with its id (any order).
    pub fn panes(&self) -> impl Iterator<Item = (PaneId, &S)> {
        self.panes.iter().map(|(k, v)| (*k, v))
    }

    /// The panes of tab `tab` in layout order (tiled then floating).
    pub fn panes_of(&self, tab: usize) -> Vec<(PaneId, &S)> {
        self.tabs
            .get(tab)
            .map(|t| {
                t.all_panes()
                    .into_iter()
                    .filter_map(|id| self.panes.get(&id).map(|s| (id, s)))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Run `f` on the pane's state if the pane still exists. This is how every callback and
    /// subscription reaches a pane: by id, at delivery time. None: the pane is gone, nothing ran.
    pub fn deliver<R>(&mut self, id: PaneId, f: impl FnOnce(&mut S) -> R) -> Option<R> {
        self.panes.get_mut(&id).map(f)
    }

    /// Make `id` the active pane of its tab (and return that tab's index). If `id` is floating,
    /// raises it to the top of the z-order. Does not change the active tab.
    pub fn activate_pane(&mut self, id: PaneId) -> Option<usize> {
        let i = self.tab_index_of(id)?;
        let t = &mut self.tabs[i];
        if t.active != id {
            // The zoomed pane is the active one: any other pane taking over ends the zoom.
            t.zoomed = None;
        }
        t.active = id;
        if t.is_floating(id) {
            t.normalize_z(Some(id));
        }
        Some(i)
    }

    /// The primitive: remove a pane. Its tab keeps going with the neighbouring pane active, or
    /// goes too when this was its last pane. Returns the pane's state and what happened to the
    /// tab; None when the pane does not exist (already closed).
    pub fn close_pane(&mut self, id: PaneId) -> Option<(S, TabFate)> {
        let state = self.panes.remove(&id)?;
        let Some(i) = self.tab_index_of(id) else {
            // State without a tab cannot happen; drop it quietly rather than panic.
            return Some((
                state,
                TabFate::Removed {
                    tab: self.tabs.len(),
                    tab_id: 0,
                },
            ));
        };
        let tab_id = self.tabs[i].id;
        let next = self.tabs[i]
            .layout
            .as_ref()
            .and_then(|l| l.neighbour_of(id));
        let mut emptied = false;
        if let Some(pos) = self.tabs[i].floating.iter().position(|f| f.pane_id == id) {
            self.tabs[i].floating.remove(pos);
            if self.tabs[i].layout.is_none() && self.tabs[i].floating.is_empty() {
                emptied = true;
            } else {
                let t = &mut self.tabs[i];
                t.normalize_z(None);
                if t.origin == id {
                    t.origin = t.first_available().unwrap_or(t.active);
                }
                if t.active == id {
                    t.active = t
                        .top_floating()
                        .or_else(|| t.layout.as_ref().and_then(Layout::try_first_leaf))
                        .unwrap_or(t.origin);
                }
                if t.zoomed == Some(id) || t.pane_count() < 2 {
                    t.zoomed = None;
                }
            }
        } else if let Some(layout) = self.tabs[i].layout.as_mut() {
            match layout.remove(id) {
                Removed::Empty => {
                    self.tabs[i].layout = None;
                    if self.tabs[i].floating.is_empty() {
                        emptied = true;
                    } else {
                        let t = &mut self.tabs[i];
                        let fallback = t.top_floating().unwrap_or(t.active);
                        if t.origin == id {
                            t.origin = fallback;
                        }
                        if t.active == id {
                            t.active = fallback;
                        }
                        if t.zoomed == Some(id) || t.pane_count() < 2 {
                            t.zoomed = None;
                        }
                    }
                }
                _ => {
                    let t = &mut self.tabs[i];
                    if t.origin == id {
                        t.origin = t.first_available().unwrap_or(t.active);
                    }
                    if t.active == id {
                        t.active = next.or_else(|| t.first_available()).unwrap_or(t.origin);
                    }
                    // The zoomed pane is the active one, so it closes only as the active pane; a pane
                    // that was hidden behind it dying leaves the zoom alone, unless one pane is left.
                    if t.zoomed == Some(id) || t.pane_count() < 2 {
                        t.zoomed = None;
                    }
                }
            }
        }
        if emptied {
            self.tabs.remove(i);
            self.active = crate::ui::tabs::after_close(self.active, i, self.tabs.len());
            self.prune_empty_tab_groups();
            self.debug_check();
            Some((state, TabFate::Removed { tab: i, tab_id }))
        } else {
            let active = self.tabs[i].active;
            self.debug_check();
            Some((state, TabFate::Kept { tab: i, active }))
        }
    }

    /// Close a tab as one batch: the tab and every one of its panes go together, so no pane is
    /// re-laid-out (and resized) on its way out. Returns the removed states in layout order
    /// (dropping them ends the sessions), and updates `active` atomically.
    pub fn close_tab(&mut self, tab: usize) -> Vec<(PaneId, S)> {
        if tab >= self.tabs.len() {
            return Vec::new();
        }
        let t = self.tabs.remove(tab);
        self.active = crate::ui::tabs::after_close(self.active, tab, self.tabs.len());
        let out = t
            .all_panes()
            .into_iter()
            .filter_map(|id| self.panes.remove(&id).map(|s| (id, s)))
            .collect();
        self.prune_empty_tab_groups();
        self.debug_check();
        out
    }

    /// Detach the tab at `tab` and every one of its pane states for transfer to another window.
    /// Leaves the source workspace consistent and updates `active` atomically.
    pub fn take_tab(&mut self, tab: usize) -> Option<DetachedTab<S>> {
        if tab >= self.tabs.len() {
            return None;
        }
        let mut t = self.tabs.remove(tab);
        t.group_id = None;
        self.active = crate::ui::tabs::after_close(self.active, tab, self.tabs.len());
        let panes = t
            .all_panes()
            .into_iter()
            .filter_map(|id| self.panes.remove(&id).map(|s| (id, s)))
            .collect();
        // What the panes remember of the tabs docked into them goes with them.
        let came_from_tab_name = t
            .all_panes()
            .into_iter()
            .filter_map(|id| self.came_from_tab_name.remove(&id).map(|n| (id, n)))
            .collect();
        self.prune_empty_tab_groups();
        self.debug_check();
        Some(DetachedTab {
            tab: t,
            panes,
            came_from_tab_name,
        })
    }

    /// Insert a detached tab and all of its pane states at `at` (or at the end when `None`),
    /// returning its index. Ensures the tab id does not collide in this workspace and respects
    /// the pinned-first partition.
    pub fn insert_tab(&mut self, mut detached: DetachedTab<S>, at: Option<usize>) -> usize {
        if self.tabs.iter().any(|t| t.id == detached.tab.id) {
            detached.tab.id = alloc_tab_id();
        }
        if detached
            .tab
            .group_id
            .is_some_and(|gid| self.tab_group(gid).is_none())
        {
            detached.tab.group_id = None;
        }
        let pinned_n = self.pinned_count();
        let raw_idx = at.unwrap_or(self.tabs.len()).min(self.tabs.len());
        let idx = if detached.tab.pinned {
            raw_idx.min(pinned_n)
        } else {
            raw_idx.max(pinned_n)
        };
        for (id, state) in detached.panes {
            self.panes.insert(id, state);
        }
        self.came_from_tab_name.extend(detached.came_from_tab_name);
        self.tabs.insert(idx, detached.tab);
        self.active = idx;
        self.debug_check();
        idx
    }

    /// Move `pane` out of a multi-pane tab into its own new tab with id `new_tab_id` and
    /// `title`, keeping the pane's live session state in `self.panes` untouched.
    ///
    /// Refuses (returns `None` without mutating anything) when `pane` does not exist, when its
    /// tab has only one pane, or when `new_tab_id` is already used by another tab.
    pub fn detach_pane(
        &mut self,
        pane: PaneId,
        new_tab_id: u64,
        title: String,
    ) -> Option<DetachedPane> {
        if !self.panes.contains_key(&pane) || self.tab_index_by_id(new_tab_id).is_some() {
            return None;
        }
        let source_tab = self.tab_index_of(pane)?;
        if self.tabs[source_tab].pane_count() < 2 {
            return None;
        }
        if self.detach_from_tab(source_tab, pane) {
            return None;
        }
        let source_active = self.tabs[source_tab].active;
        // A pane that came from a tab the user had named gets that name back.
        let name = self.came_from_tab_name.remove(&pane);
        self.tabs.push(Tab {
            id: new_tab_id,
            title,
            origin: pane,
            name,
            layout: Some(Layout::Leaf(pane)),
            floating: Vec::new(),
            active: pane,
            zoomed: None,
            pinned: false,
            group_id: None,
        });
        let new_tab = self.tabs.len() - 1;
        self.active = new_tab;
        self.debug_check();
        Some(DetachedPane {
            source_tab,
            source_active,
            new_tab,
        })
    }

    /// Every pane's rectangle in `area` (each tab laid out on its own, in the same area): what a
    /// pane's size is, whichever pane or tab is active. A zoomed pane has the whole area; the
    /// panes it hides keep their tiled or floating rectangles.
    pub fn pane_rects(&self, area: Rect) -> Vec<(PaneId, Rect)> {
        self.tabs.iter().flat_map(|t| t.pane_rects(area)).collect()
    }

    /// [`Workspace::pane_rects`], each with whether the pane's terminal takes that size now. Only
    /// panes of the shown tab do: a pane of a hidden tab is sized when its tab is drawn again (the
    /// terminal's paint sets its bounds). A change around the panes while a tab is hidden (the
    /// "Save as bookmark?" bar going away on a tab switch, a window resize) so never resizes its
    /// session, and never starts the resize quiet time that would swallow the output arriving next
    /// as activity (rc.5 on-screen check).
    pub fn pane_sizes(&self, area: Rect) -> Vec<(PaneId, Rect, bool)> {
        let shown: Vec<PaneId> = self
            .tabs
            .get(self.active)
            .map(Tab::all_panes)
            .unwrap_or_default();
        self.pane_rects(area)
            .into_iter()
            .map(|(id, r)| (id, r, shown.contains(&id)))
            .collect()
    }

    /// Visit each pane of the active tab mutably without allocating a temporary `Vec<PaneId>`.
    pub fn visit_active_tab_panes_mut(
        &mut self,
        mut f: impl FnMut(PaneId, Option<PaneId>, &mut S),
    ) {
        if let Some(t) = self.tabs.get(self.active) {
            let zoomed = t.zoomed;
            let panes = &mut self.panes;
            if let Some(l) = &t.layout {
                l.for_each_leaf(|id| {
                    if let Some(s) = panes.get_mut(&id) {
                        f(id, zoomed, s);
                    }
                });
            }
            for fp in t.floating_ordered() {
                if let Some(s) = panes.get_mut(&fp.pane_id) {
                    f(fp.pane_id, zoomed, s);
                }
            }
        }
    }
}

/// Non-allocating counterpart to [`tab_attention`] for per-frame tab-strip rendering.
pub fn tab_has_attention(tab: &Tab, shown: bool, mut needs: impl FnMut(PaneId) -> bool) -> bool {
    if shown && tab.zoomed.is_none() {
        return false;
    }
    tab.any_pane(|id| (!shown || tab.zoomed != Some(id)) && needs(id))
}

/// A zoom hides every pane but the zoomed one. Does it hide a prompt (a pane in `prompts` other
/// than the zoomed one)? Such a zoom must end, or must not start: the prompt could be neither seen
/// nor answered.
pub fn zoom_hides_prompt(zoomed: Option<PaneId>, prompts: &[PaneId]) -> bool {
    zoomed.is_some_and(|z| prompts.iter().any(|p| *p != z))
}

/// Would zooming `active` hide a prompt? (Same rule, asked before the zoom starts.)
pub fn zooming_would_hide_prompt(active: PaneId, prompts: &[PaneId]) -> bool {
    zoom_hides_prompt(Some(active), prompts)
}

/// The toast for a zoom that ended because it hid a prompt (`zoom_hides_prompt`): the user pressed
/// nothing, so the view changing says why. `None` when the zoom hides nothing.
pub fn zoom_end_notice(zoomed: Option<PaneId>, prompts: &[PaneId]) -> Option<String> {
    let z = zoomed?;
    let hidden = prompts.iter().filter(|p| **p != z).count();
    match hidden {
        0 => None,
        1 => Some("Zoom ended: another pane is waiting for you.".to_string()),
        n => Some(format!("Zoom ended: {n} panes are waiting for you.")),
    }
}

/// Does a tab want the user's attention because of a prompt? In a tab that is not shown, any pane
/// with a prompt. The shown tab gets no mark: its waiting panes are on screen with their own
/// "Needs you" mark (rc.5 on-screen check: the dot on the tab in front of the user said nothing
/// new), unless a zoom (`zoomed`) hides one of them.
#[cfg(test)]
pub fn tab_attention(shown: bool, zoomed: Option<PaneId>, prompts: &[PaneId]) -> bool {
    if shown {
        zoom_hides_prompt(zoomed, prompts)
    } else {
        !prompts.is_empty()
    }
}

/// After a split completes in tab `tab`, does the shown tab (`shown`) change to it? Only when it
/// already is the shown one: a split that finishes late (a slow login, an unlock, a dialog) adds its
/// pane to its own tab and leaves the user where they are.
pub fn split_shows_tab(shown: usize, tab: usize) -> bool {
    shown == tab
}

impl<S: PaneEntry> Workspace<S> {
    /// Each tab's strip title is its name, else the label of its origin (first) pane. It does not
    /// follow the active pane: a tab's label must not change when the keyboard moves.
    pub fn refresh_titles(&mut self) {
        for t in &mut self.tabs {
            if let Some(n) = t.name.as_deref().filter(|n| !n.is_empty()) {
                t.title = n.to_string();
                continue;
            }
            let origin = t.label_pane();
            if let Some(s) = self.panes.get(&origin) {
                t.title = s.pane_title().to_string();
            }
        }
    }

    /// The automatic label of a tab (its origin pane's), whatever name it has. None for an unknown tab.
    pub fn auto_label(&self, tab_id: u64) -> Option<String> {
        let t = self.tabs.iter().find(|t| t.id == tab_id)?;
        self.panes
            .get(&t.label_pane())
            .map(|s| s.pane_title().to_string())
    }

    /// The names the panes of `tab` remember from tabs docked into them, in layout order (what
    /// the session file keeps).
    pub fn docked_tab_names(&self, tab: &Tab) -> Vec<(PaneId, String)> {
        tab.all_panes()
            .into_iter()
            .filter_map(|id| self.came_from_tab_name.get(&id).map(|n| (id, n.clone())))
            .collect()
    }

    /// Give `pane` (a pane of this workspace) a remembered tab name (a restored session).
    /// False when there is no such pane.
    pub fn set_docked_tab_name(&mut self, pane: PaneId, name: String) -> bool {
        if !self.panes.contains_key(&pane) {
            return false;
        }
        self.came_from_tab_name.insert(pane, name);
        true
    }

    /// Name a tab (by id); an empty name gives it back its automatic label. False when there is
    /// no such tab.
    pub fn set_tab_name(&mut self, tab_id: u64, name: Option<String>) -> bool {
        let Some(t) = self.tabs.iter_mut().find(|t| t.id == tab_id) else {
            return false;
        };
        let new = name.and_then(|n| crate::tab_label::clean_name(&n));
        // The user has named (or un-named) this tab since: the names its panes remember from
        // tabs docked into them are from before, and are not given back at a split-out. A
        // rename that leaves the name as it is changes nothing.
        if t.name != new {
            t.name = new;
            for pane in t.all_panes() {
                self.came_from_tab_name.remove(&pane);
            }
        }
        self.refresh_titles();
        true
    }

    /// A pane's title changed: record it on that pane and refresh the strip. No-op for a
    /// pane that is gone.
    pub fn set_title(&mut self, id: PaneId, title: String) -> bool {
        let done = self.deliver(id, |s| s.set_pane_title(title)).is_some();
        if done {
            self.refresh_titles();
        }
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(n: usize) -> Vec<PaneId> {
        (0..n).map(|_| PaneId::alloc()).collect()
    }

    fn split(axis: Axis, kids: Vec<Layout>) -> Layout {
        Layout::Split {
            axis,
            children: kids.into_iter().map(|k| (k, 1.0)).collect(),
        }
    }

    #[test]
    fn pane_ids_only_grow_and_are_not_reused() {
        let a = PaneId::alloc();
        let b = PaneId::alloc();
        assert!(b > a);
        let mut seen = std::collections::HashSet::new();
        assert!((0..1000).all(|_| seen.insert(PaneId::alloc())));
    }

    #[test]
    fn leaf_lookup_and_iteration_order() {
        let p = ids(4);
        let l = split(
            Axis::Horizontal,
            vec![
                Layout::Leaf(p[0]),
                split(Axis::Vertical, vec![Layout::Leaf(p[1]), Layout::Leaf(p[2])]),
                Layout::Leaf(p[3]),
            ],
        );
        assert_eq!(l.leaves(), vec![p[0], p[1], p[2], p[3]]);
        assert!(p.iter().all(|id| l.contains(*id)));
        assert!(!l.contains(PaneId::alloc()));
        assert_eq!(l.first_leaf(), p[0]);
    }

    #[test]
    fn removing_a_leaf_collapses_a_split_with_one_child() {
        let p = ids(3);
        let mut l = split(
            Axis::Horizontal,
            vec![
                Layout::Leaf(p[0]),
                split(Axis::Vertical, vec![Layout::Leaf(p[1]), Layout::Leaf(p[2])]),
            ],
        );
        assert_eq!(l.remove(p[2]), Removed::Done);
        let mut want = split(
            Axis::Horizontal,
            vec![Layout::Leaf(p[0]), Layout::Leaf(p[1])],
        );
        want.normalize();
        assert_eq!(l, want, "the inner split with one child became its child");
        assert_eq!(l.remove(p[0]), Removed::Done);
        assert_eq!(l, Layout::Leaf(p[1]), "the outer split collapsed too");
        assert_eq!(l.remove(PaneId::alloc()), Removed::NotFound);
        assert_eq!(l.remove(p[1]), Removed::Empty);
    }

    #[test]
    fn removing_a_leaf_keeps_the_ratio_total() {
        let p = ids(3);
        let mut l = Layout::Split {
            axis: Axis::Horizontal,
            children: vec![
                (Layout::Leaf(p[0]), 0.5),
                (Layout::Leaf(p[1]), 0.25),
                (Layout::Leaf(p[2]), 0.25),
            ],
        };
        l.remove(p[2]);
        let Layout::Split { children, .. } = &l else {
            panic!("two children remain");
        };
        let sum: f32 = children.iter().map(|(_, r)| r).sum();
        assert!((sum - 1.0).abs() < 1e-6);
        assert!((children[0].1 - 2.0 / 3.0).abs() < 1e-6);
    }

    #[test]
    fn neighbour_is_next_else_previous() {
        let p = ids(3);
        let l = split(
            Axis::Horizontal,
            vec![Layout::Leaf(p[0]), Layout::Leaf(p[1]), Layout::Leaf(p[2])],
        );
        assert_eq!(l.neighbour_of(p[0]), Some(p[1]));
        assert_eq!(l.neighbour_of(p[1]), Some(p[2]));
        assert_eq!(l.neighbour_of(p[2]), Some(p[1]));
        assert_eq!(Layout::Leaf(p[0]).neighbour_of(p[0]), None);
    }

    /// A pane state for tests: it records what was delivered to it.
    #[derive(Default, Debug)]
    struct Fake {
        title: String,
        notices: Vec<String>,
        ended: Option<bool>,
    }
    impl PaneEntry for Fake {
        fn pane_title(&self) -> &str {
            &self.title
        }
        fn set_pane_title(&mut self, title: String) {
            self.title = title;
        }
    }
    /// Append `pane` to the tab as a split of its last pane.
    fn add(ws: &mut Workspace<Fake>, tab: usize, axis: Axis, pane: PaneId, state: Fake) -> bool {
        let Some(last) = ws
            .tabs
            .get(tab)
            .and_then(|t| t.tiled_leaves().last().copied())
        else {
            return false;
        };
        let active = ws.tabs[tab].active;
        let done = ws.split_pane(last, axis, pane, state).is_some();
        // A test helper: the new pane joins without taking over (tests set the active pane).
        ws.tabs[tab].active = active;
        done
    }
    fn fake(t: &str) -> Fake {
        Fake {
            title: t.into(),
            ..Fake::default()
        }
    }

    #[test]
    fn the_active_pane_falls_back_to_a_neighbour_when_it_closes() {
        let p = ids(3);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "t".into(), p[0], fake("a"));
        add(&mut ws, 0, Axis::Horizontal, p[1], fake("b"));
        add(&mut ws, 0, Axis::Horizontal, p[2], fake("c"));
        ws.activate_pane(p[1]);
        let (_, fate) = ws.close_pane(p[1]).expect("exists");
        assert_eq!(
            fate,
            TabFate::Kept {
                tab: 0,
                active: p[2]
            }
        );
        assert_eq!(ws.active_pane_id(), Some(p[2]));
        // Closing a pane that is not active leaves the active one alone.
        ws.activate_pane(p[2]);
        ws.close_pane(p[0]);
        assert_eq!(ws.active_pane_id(), Some(p[2]));
        // The last pane closes the tab.
        let (_, fate) = ws.close_pane(p[2]).expect("exists");
        assert_eq!(fate, TabFate::Removed { tab: 0, tab_id: 1 });
        assert!(ws.is_empty());
    }

    #[test]
    fn events_for_a_closed_pane_are_ignored() {
        let p = ids(2);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "one".into(), p[0], fake("one"));
        ws.push_tab(2, "two".into(), p[1], fake("two"));
        assert!(ws.close_pane(p[1]).is_some());
        assert!(ws.close_pane(p[1]).is_none(), "closing twice is a no-op");
        assert!(
            ws.deliver(p[1], |s| s.notices.push("late".into()))
                .is_none()
        );
        assert!(!ws.set_title(p[1], "late title".into()));
        assert_eq!(ws.tabs.len(), 1);
        assert_eq!(ws.pane(p[0]).map(|s| s.title.as_str()), Some("one"));
        assert!(ws.pane(p[0]).is_some_and(|s| s.notices.is_empty()));
        // An id allocated later is never the closed one.
        assert_ne!(PaneId::alloc(), p[1]);
    }

    #[test]
    fn two_panes_in_one_tab_are_routed_apart() {
        let p = ids(2);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "first".into(), p[0], fake("first"));
        assert!(add(&mut ws, 0, Axis::Horizontal, p[1], fake("second")));
        assert_eq!(ws.tabs[0].tiled_leaves(), vec![p[0], p[1]]);
        assert_eq!(ws.tab_index_of(p[1]), Some(0));

        // Notice and end events for the second pane reach only it.
        assert!(ws.deliver(p[1], |s| s.notices.push("n".into())).is_some());
        assert!(ws.deliver(p[1], |s| s.ended = Some(false)).is_some());
        assert_eq!(ws.pane(p[1]).map(|s| s.notices.len()), Some(1));
        assert_eq!(ws.pane(p[1]).map(|s| s.ended), Some(Some(false)));
        assert_eq!(ws.pane(p[0]).map(|s| s.notices.len()), Some(0));
        assert_eq!(ws.pane(p[0]).map(|s| s.ended), Some(None));

        // A title event for the second pane never changes the strip: the label is the tab's
        // origin (first) pane's, whichever pane is focused.
        assert!(ws.set_title(p[1], "second!".into()));
        assert_eq!(ws.pane(p[0]).map(|s| s.title.as_str()), Some("first"));
        assert_eq!(ws.tabs[0].title, "first");
        ws.activate_pane(p[1]);
        ws.refresh_titles();
        assert_eq!(ws.tabs[0].title, "first", "focus does not change the label");

        // The second session ends cleanly: only its pane closes; the tab and the first pane stay.
        let (_, fate) = ws.close_pane(p[1]).expect("exists");
        assert_eq!(
            fate,
            TabFate::Kept {
                tab: 0,
                active: p[0]
            }
        );
        assert_eq!(ws.tabs.len(), 1);
        assert_eq!(ws.tabs[0].layout, Some(Layout::Leaf(p[0])));
        assert!(ws.pane(p[0]).is_some_and(|s| s.ended.is_none()));
        ws.refresh_titles();
        assert_eq!(ws.tabs[0].title, "first");
    }

    #[test]
    fn the_label_stays_the_origin_pane_whatever_is_focused_and_renamed() {
        let p = ids(2);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "prod".into(), p[0], fake("prod"));
        add(&mut ws, 0, Axis::Horizontal, p[1], fake("Files - prod"));
        ws.activate_pane(p[1]);
        ws.refresh_titles();
        assert_eq!(ws.tabs[0].title, "prod");
        // A name wins over every pane's label and survives refreshes and focus changes.
        assert!(ws.set_tab_name(1, Some("db".into())));
        ws.activate_pane(p[0]);
        ws.refresh_titles();
        assert_eq!(ws.tabs[0].title, "db");
        assert_eq!(ws.tabs[0].name.as_deref(), Some("db"));
        // An empty name restores the automatic label at once.
        assert!(ws.set_tab_name(1, Some("  ".into())));
        assert_eq!(ws.tabs[0].name, None);
        assert_eq!(ws.tabs[0].title, "prod");
        assert!(!ws.set_tab_name(99, Some("x".into())), "unknown tab");
        // When the origin pane closes, the next first pane gives the label.
        ws.close_pane(p[0]);
        ws.refresh_titles();
        assert_eq!(ws.tabs[0].title, "Files - prod");
    }

    #[test]
    fn the_label_is_the_origin_pane_even_when_it_is_not_the_first_leaf() {
        let p = ids(2);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "a".into(), p[0], fake("a"));
        add(&mut ws, 0, Axis::Horizontal, p[1], fake("b"));
        // Another pane came to the front of the layout (a tab docked as a split, say).
        ws.tabs[0].layout = Some(split(
            Axis::Horizontal,
            vec![Layout::Leaf(p[1]), Layout::Leaf(p[0])],
        ));
        ws.refresh_titles();
        assert_eq!(ws.tabs[0].title, "a", "the origin, not the first leaf");
        assert_eq!(ws.tabs[0].label_pane(), p[0]);
        // The origin closes: the first leaf takes over and stays the origin.
        ws.close_pane(p[0]);
        ws.refresh_titles();
        assert_eq!(ws.tabs[0].title, "b");
        assert_eq!(ws.tabs[0].origin, p[1]);
        assert_eq!(ws.auto_label(1).as_deref(), Some("b"));
        assert!(ws.set_tab_name(1, Some("db".into())));
        assert_eq!(
            ws.auto_label(1).as_deref(),
            Some("b"),
            "the automatic label ignores the name"
        );
        assert_eq!(ws.auto_label(9), None);
    }

    #[test]
    fn closing_a_tab_closes_each_of_its_panes() {
        let p = ids(3);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "a".into(), p[0], fake("a"));
        add(&mut ws, 0, Axis::Vertical, p[1], fake("b"));
        ws.push_tab(2, "c".into(), p[2], fake("c"));
        let gone: Vec<PaneId> = ws.close_tab(0).into_iter().map(|(i, _)| i).collect();
        assert_eq!(gone, vec![p[0], p[1]]);
        assert_eq!(ws.tabs.len(), 1);
        assert!(ws.pane(p[0]).is_none() && ws.pane(p[1]).is_none());
        assert!(ws.pane(p[2]).is_some());
    }

    #[test]
    fn the_active_pane_is_resolved_through_the_active_tab() {
        let p = ids(3);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "a".into(), p[0], fake("a"));
        ws.push_tab(2, "b".into(), p[1], fake("b"));
        add(&mut ws, 1, Axis::Horizontal, p[2], fake("c"));
        ws.active = 1;
        assert_eq!(ws.active_pane_id(), Some(p[1]));
        ws.activate_pane(p[2]);
        assert_eq!(ws.active_pane().map(|(i, _)| i), Some(p[2]));
        ws.active = 0;
        assert_eq!(ws.active_pane().map(|(i, _)| i), Some(p[0]));
    }

    // ------------------------------------------------------------ the tiled tree

    fn leaf(p: PaneId) -> Layout {
        Layout::Leaf(p)
    }

    fn ratios(l: &Layout) -> Vec<f32> {
        match l {
            Layout::Split { children, .. } => children.iter().map(|(_, r)| *r).collect(),
            Layout::Leaf(_) => vec![],
        }
    }

    #[test]
    fn splitting_along_the_parents_axis_joins_it_and_shares_the_targets_space() {
        let p = ids(4);
        let mut l = leaf(p[0]);
        assert!(l.split_leaf(p[0], Axis::Horizontal, p[1]));
        assert!(l.split_leaf(p[1], Axis::Horizontal, p[2]));
        assert_eq!(l.leaves(), vec![p[0], p[1], p[2]]);
        assert!(matches!(&l, Layout::Split { children, .. } if children.len() == 3));
        let r = ratios(&l);
        // p[0] kept its half; p[1]'s half was shared with the new pane.
        assert!(
            (r[0] - 0.5).abs() < 1e-6 && (r[1] - 0.25).abs() < 1e-6 && (r[2] - 0.25).abs() < 1e-6
        );
        l.check().expect("valid");
        // The new pane goes after the target, in the middle when the target is not last.
        assert!(l.split_leaf(p[0], Axis::Horizontal, p[3]));
        assert_eq!(l.leaves(), vec![p[0], p[3], p[1], p[2]]);
        l.check().expect("valid");
        // A target that is not here changes nothing.
        let before = l.clone();
        assert!(!l.split_leaf(PaneId::alloc(), Axis::Vertical, PaneId::alloc()));
        assert_eq!(l, before);
    }

    #[test]
    fn splitting_across_the_axis_nests_a_split_in_the_targets_slot() {
        let p = ids(3);
        let mut l = leaf(p[0]);
        l.split_leaf(p[0], Axis::Horizontal, p[1]);
        assert!(l.split_leaf(p[1], Axis::Vertical, p[2]));
        let Layout::Split { axis, children } = &l else {
            panic!("a split");
        };
        assert_eq!(*axis, Axis::Horizontal);
        assert_eq!(children.len(), 2, "the outer split still has two slots");
        assert!(
            matches!(&children[1].0, Layout::Split { axis: Axis::Vertical, children } if children.len() == 2)
        );
        assert!((children[0].1 - 0.5).abs() < 1e-6 && (children[1].1 - 0.5).abs() < 1e-6);
        l.check().expect("valid");
    }

    #[test]
    fn removing_a_pane_that_leaves_a_same_axis_split_inside_a_split_merges_them() {
        // [a | [b / [c | d]]]: removing b leaves [c | d] directly inside the outer horizontal
        // split, which must merge into it.
        let p = ids(4);
        let mut l = leaf(p[0]);
        l.split_leaf(p[0], Axis::Horizontal, p[1]);
        l.split_leaf(p[1], Axis::Vertical, p[2]);
        l.split_leaf(p[2], Axis::Horizontal, p[3]);
        l.check().expect("valid before");
        assert_eq!(l.remove(p[1]), Removed::Done);
        l.check().expect("valid after");
        assert_eq!(l.leaves(), vec![p[0], p[2], p[3]]);
        let Layout::Split { axis, children } = &l else {
            panic!("a split");
        };
        assert_eq!((*axis, children.len()), (Axis::Horizontal, 3));
        let r = ratios(&l);
        assert!((r.iter().sum::<f32>() - 1.0).abs() < 1e-5);
        assert!(
            (r[0] - 0.5).abs() < 1e-6,
            "the outer first child kept its half: {r:?}"
        );
    }

    #[test]
    fn check_names_the_rule_a_tree_breaks() {
        let p = ids(3);
        let one_child = Layout::Split {
            axis: Axis::Horizontal,
            children: vec![(leaf(p[0]), 1.0)],
        };
        assert!(one_child.check().is_err());
        let nested = Layout::Split {
            axis: Axis::Horizontal,
            children: vec![
                (leaf(p[0]), 0.5),
                (
                    Layout::Split {
                        axis: Axis::Horizontal,
                        children: vec![(leaf(p[1]), 0.5), (leaf(p[2]), 0.5)],
                    },
                    0.5,
                ),
            ],
        };
        assert!(nested.check().is_err(), "same-axis nesting");
        let twice = split(Axis::Horizontal, vec![leaf(p[0]), leaf(p[0])]);
        assert!(twice.check().is_err(), "an id twice");
        let bad_ratio = Layout::Split {
            axis: Axis::Horizontal,
            children: vec![(leaf(p[0]), 0.9), (leaf(p[1]), 0.9)],
        };
        assert!(bad_ratio.check().is_err());
        let nan = Layout::Split {
            axis: Axis::Horizontal,
            children: vec![(leaf(p[0]), f32::NAN), (leaf(p[1]), 0.5)],
        };
        assert!(nan.check().is_err());
        // `normalize` repairs what can be repaired: the nested split merges, ratios sum to one.
        let mut fixed = nested;
        fixed.normalize();
        fixed.check().expect("normalised");
        assert_eq!(fixed.leaves(), vec![p[0], p[1], p[2]]);
        let mut fixed = bad_ratio;
        fixed.normalize();
        fixed.check().expect("normalised");
        let mut fixed = nan;
        fixed.normalize();
        fixed.check().expect("normalised");
    }

    /// A small deterministic generator, so the property test needs no dependency and replays.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self, n: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 33) as usize) % n.max(1)
        }
    }

    // ------------------------------------------------------------ the workspace around the tree

    fn three_panes() -> (Workspace<Fake>, Vec<PaneId>) {
        let p = ids(3);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "t".into(), p[0], fake("a"));
        assert!(add(&mut ws, 0, Axis::Horizontal, p[1], fake("b")));
        assert!(add(&mut ws, 0, Axis::Horizontal, p[2], fake("c")));
        (ws, p)
    }

    #[test]
    fn a_split_makes_the_new_pane_active_and_ends_the_zoom() {
        let (mut ws, p) = three_panes();
        ws.activate_pane(p[0]);
        assert_eq!(ws.toggle_zoom(0), Some(true));
        assert_eq!(ws.tabs[0].zoomed, Some(p[0]));
        let n = PaneId::alloc();
        assert_eq!(ws.split_pane(p[0], Axis::Vertical, n, fake("n")), Some(0));
        assert_eq!(ws.active_pane_id(), Some(n));
        assert_eq!(ws.tabs[0].zoomed, None, "a split ends the zoom");
        ws.check().expect("consistent");
        // Splitting a pane that is in no tab adds nothing.
        let ghost = PaneId::alloc();
        assert_eq!(
            ws.split_pane(ghost, Axis::Vertical, PaneId::alloc(), fake("x")),
            None
        );
        assert_eq!(ws.panes().count(), 4);
        // Re-using a live pane id is refused, so the map can never lose a state.
        assert_eq!(ws.split_pane(p[0], Axis::Vertical, p[1], fake("dup")), None);
        ws.check().expect("consistent");
    }

    #[test]
    fn zoom_toggles_only_with_several_panes_and_follows_the_active_pane() {
        let p = ids(2);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "t".into(), p[0], fake("a"));
        assert_eq!(ws.toggle_zoom(0), None, "one pane: nothing to zoom out of");
        assert_eq!(ws.toggle_zoom(9), None, "no such tab");
        add(&mut ws, 0, Axis::Horizontal, p[1], fake("b"));
        assert_eq!(ws.toggle_zoom(0), Some(true));
        assert_eq!(ws.toggle_zoom(0), Some(false));
        assert_eq!(ws.toggle_zoom(0), Some(true));
        // Activating the zoomed pane again keeps the zoom; activating the other pane ends it.
        ws.activate_pane(p[0]);
        assert_eq!(ws.tabs[0].zoomed, Some(p[0]));
        ws.activate_pane(p[1]);
        assert_eq!(ws.tabs[0].zoomed, None);
        assert!(!ws.end_zoom(0), "already ended");
        ws.toggle_zoom(0);
        assert!(ws.end_zoom(0));
        ws.check().expect("consistent");
    }

    #[test]
    fn closing_the_zoomed_pane_ends_the_zoom_and_hands_over_to_a_neighbour() {
        let (mut ws, p) = three_panes();
        ws.activate_pane(p[1]);
        ws.toggle_zoom(0);
        let (_, fate) = ws.close_pane(p[1]).expect("exists");
        assert_eq!(
            fate,
            TabFate::Kept {
                tab: 0,
                active: p[2]
            }
        );
        assert_eq!(ws.tabs[0].zoomed, None);
        ws.check().expect("consistent");
    }

    #[test]
    fn the_zoom_indicator_follows_the_model() {
        let ind = |ws: &Workspace<Fake>, t: usize| ws.tabs[t].zoom_indicator();
        let (mut ws, p) = three_panes();
        assert_eq!(ind(&ws, 0), None, "not zoomed");
        ws.activate_pane(p[1]);
        ws.toggle_zoom(0);
        assert_eq!(ind(&ws, 0), Some(ZoomIndicator { index: 2, count: 3 }));
        assert_eq!(
            ind(&ws, 0).map(|i| i.chip_text()).as_deref(),
            Some("Zoomed, 1 of 3")
        );
        // Another pane closed: the count follows, the zoom stays.
        ws.close_pane(p[2]);
        assert_eq!(ind(&ws, 0), Some(ZoomIndicator { index: 2, count: 2 }));
        // A pane added while zoomed (a split) ends the zoom.
        let q = PaneId::alloc();
        assert!(add(&mut ws, 0, Axis::Vertical, q, fake("d")));
        assert_eq!(ind(&ws, 0), None, "a split ends the zoom");
        // The zoomed pane closed: gone.
        ws.activate_pane(p[0]);
        ws.toggle_zoom(0);
        assert!(ind(&ws, 0).is_some());
        ws.close_pane(p[0]);
        assert_eq!(ind(&ws, 0), None, "the zoomed pane closed");
        // Down to one pane: never marked.
        ws.toggle_zoom(0);
        assert!(ind(&ws, 0).is_some());
        ws.close_pane(q);
        assert_eq!(ws.tabs[0].tiled_leaves().len(), 1);
        assert_eq!(ind(&ws, 0), None, "one pane left");
        ws.check().expect("consistent");
    }

    #[test]
    fn the_zoom_indicator_needs_a_zoomed_pane_that_is_in_the_layout() {
        let (mut ws, p) = three_panes();
        ws.tabs[0].zoomed = Some(PaneId(u64::MAX));
        assert_eq!(ws.tabs[0].zoom_indicator(), None);
        ws.tabs[0].zoomed = Some(p[0]);
        assert!(ws.tabs[0].zoom_indicator().is_some());
    }

    #[test]
    fn a_second_tab_is_unaffected_by_the_zoom() {
        let (mut ws, _p) = three_panes();
        let (a, b) = (PaneId::alloc(), PaneId::alloc());
        ws.push_tab(2, "u".into(), a, fake("x"));
        assert!(add(&mut ws, 1, Axis::Horizontal, b, fake("y")));
        ws.toggle_zoom(0);
        assert!(ws.tabs[0].zoom_indicator().is_some());
        assert_eq!(ws.tabs[1].zoom_indicator(), None);
        ws.toggle_zoom(1);
        ws.end_zoom(0);
        assert_eq!(ws.tabs[0].zoom_indicator(), None);
        assert_eq!(
            ws.tabs[1].zoom_indicator(),
            Some(ZoomIndicator { index: 1, count: 2 })
        );
    }

    #[test]
    fn a_hidden_pane_ending_leaves_the_zoom_alone_until_one_pane_is_left() {
        let (mut ws, p) = three_panes();
        ws.activate_pane(p[0]);
        ws.toggle_zoom(0);
        ws.close_pane(p[2]);
        assert_eq!(ws.tabs[0].zoomed, Some(p[0]), "a pane behind the zoom died");
        assert_eq!(ws.active_pane_id(), Some(p[0]));
        ws.close_pane(p[1]);
        assert_eq!(ws.tabs[0].zoomed, None, "one pane left: no zoom to keep");
        assert_eq!(ws.tabs[0].layout, Some(Layout::Leaf(p[0])));
        ws.check().expect("consistent");
    }

    #[test]
    fn the_pane_that_takes_over_is_the_next_in_layout_order_else_the_previous() {
        // Documented rule: when the active pane closes, the next leaf in layout order (left to
        // right, top to bottom) becomes active; the last one hands over to the previous.
        let (mut ws, p) = three_panes();
        ws.activate_pane(p[0]);
        assert_eq!(
            ws.close_pane(p[0]).map(|(_, f)| f),
            Some(TabFate::Kept {
                tab: 0,
                active: p[1]
            })
        );
        ws.activate_pane(p[2]);
        assert_eq!(
            ws.close_pane(p[2]).map(|(_, f)| f),
            Some(TabFate::Kept {
                tab: 0,
                active: p[1]
            })
        );
        // Same layout, same answer.
        let (mut ws2, q) = three_panes();
        ws2.activate_pane(q[1]);
        assert_eq!(
            ws2.close_pane(q[1]).map(|(_, f)| f),
            Some(TabFate::Kept {
                tab: 0,
                active: q[2]
            })
        );
    }

    #[test]
    fn a_background_tab_losing_a_pane_changes_nothing_in_the_shown_tab() {
        let (mut ws, p) = three_panes();
        let other = PaneId::alloc();
        ws.push_tab(2, "o".into(), other, fake("o"));
        ws.activate_pane(p[1]);
        ws.active = 1;
        // A remote close in the hidden tab: the shown tab and its panes are untouched.
        ws.close_pane(p[2]);
        assert_eq!(ws.active, 1);
        assert_eq!(ws.tabs[0].active, p[1]);
        assert_eq!(ws.active_pane_id(), Some(other));
        // The tab's last pane closing removes the tab and says which.
        ws.close_pane(p[0]);
        let (_, fate) = ws.close_pane(p[1]).expect("exists");
        assert_eq!(fate, TabFate::Removed { tab: 0, tab_id: 1 });
        assert_eq!(ws.tabs.len(), 1);
        ws.check().expect("consistent");
    }

    #[test]
    fn check_catches_a_pane_in_the_tree_without_state_and_state_without_a_pane() {
        let (mut ws, _) = three_panes();
        ws.check().expect("consistent");
        // State without a tab.
        ws.panes.insert(PaneId::alloc(), fake("stray"));
        assert!(ws.check().is_err());
        // A leaf without state.
        let (mut ws, p) = three_panes();
        ws.panes.remove(&p[1]);
        assert!(ws.check().is_err());
        // An active pane that is not in the layout.
        let (mut ws, _) = three_panes();
        ws.tabs[0].active = PaneId::alloc();
        assert!(ws.check().is_err());
        // A zoom on a pane that is not the active one.
        let (mut ws, p) = three_panes();
        ws.tabs[0].zoomed = Some(p[1]);
        ws.tabs[0].active = p[0];
        assert!(ws.check().is_err());
    }

    // ------------------------------------------------------------ review round

    fn tiles_area() -> Rect {
        Rect::new(3.0, 7.0, 1000.0, 700.0)
    }

    /// The tiling and minimum-size rules, for every tab of `ws`.
    fn check_geometry(ws: &Workspace<Fake>, what: &str) {
        use crate::ui::tiles::{self, min_extent};
        let a = tiles_area();
        for t in &ws.tabs {
            let Some(layout) = &t.layout else { continue };
            let rects = layout.rects(a);
            let covered: f32 = rects.iter().map(|(_, r)| r.w * r.h).sum::<f32>()
                + layout
                    .dividers(a)
                    .iter()
                    .map(|d| d.rect.w * d.rect.h)
                    .sum::<f32>();
            assert!(
                (covered - a.w * a.h).abs() < 2.0,
                "{what}: panes and dividers cover {covered}, not {}",
                a.w * a.h
            );
            for (_, r) in &rects {
                assert!(
                    r.x >= a.x - 0.01
                        && r.y >= a.y - 0.01
                        && r.right() <= a.right() + 0.01
                        && r.bottom() <= a.bottom() + 0.01,
                    "{what}: {r:?} leaves the area"
                );
            }
            if min_extent(layout, Axis::Horizontal) <= a.w
                && min_extent(layout, Axis::Vertical) <= a.h
            {
                for (_, r) in &rects {
                    assert!(
                        r.w >= tiles::MIN_PANE_W - 0.01 && r.h >= tiles::MIN_PANE_H - 0.01,
                        "{what}: the minima fit but {r:?} is smaller"
                    );
                }
            }
        }
    }

    #[test]
    fn random_operations_keep_every_rule_and_replay_from_their_seed() {
        use crate::ui::tabs::after_close;
        for seed in 0..60u64 {
            let mut rng = Lcg(seed);
            let mut ws: Workspace<Fake> = Workspace::default();
            ws.push_tab(1, "t".into(), PaneId::alloc(), fake("p"));
            let mut next_tab = 2u64;
            for step in 0..250 {
                let what = format!("seed {seed} step {step}");
                // Sorted, so the same seed picks the same pane in every run.
                let mut all: Vec<PaneId> = ws.panes().map(|(i, _)| i).collect();
                all.sort();
                if all.is_empty() {
                    ws.push_tab(next_tab, "t".into(), PaneId::alloc(), fake("n"));
                    next_tab += 1;
                    ws.active = 0;
                    continue;
                }
                let pick = all[rng.next(all.len())];
                let tab = ws.tab_index_of(pick).expect("a pane is in a tab");
                let leaves = ws.tabs[tab].tiled_leaves();
                let (was_active, was_zoomed) = (ws.tabs[tab].active, ws.tabs[tab].zoomed);
                match rng.next(8) {
                    0 | 1 => {
                        let axis = if rng.next(2) == 0 {
                            Axis::Horizontal
                        } else {
                            Axis::Vertical
                        };
                        let new = PaneId::alloc();
                        assert_eq!(ws.split_pane(pick, axis, new, fake("s")), Some(tab));
                        let now = ws.tabs[tab].tiled_leaves();
                        let at = now.iter().position(|l| *l == pick).expect("target stays");
                        assert_eq!(now.get(at + 1), Some(&new), "{what}: next to its target");
                        assert_eq!(ws.tabs[tab].active, new, "{what}: the new pane is active");
                        assert_eq!(ws.tabs[tab].zoomed, None, "{what}: a split ends the zoom");
                        assert_eq!(now.len(), leaves.len() + 1, "{what}");
                    }
                    2 | 3 => {
                        // The handover rule, worked out here from the leaf order: the next
                        // leaf, else the previous one.
                        let i = leaves.iter().position(|l| *l == pick).expect("leaf");
                        let expected = leaves
                            .get(i + 1)
                            .or_else(|| i.checked_sub(1).map(|p| &leaves[p]))
                            .copied();
                        let prev_active = ws.active;
                        let (_, fate) = ws.close_pane(pick).expect("exists");
                        match fate {
                            TabFate::Removed { tab: t, .. } => {
                                assert_eq!(
                                    leaves.len(),
                                    1,
                                    "{what}: only a last pane removes its tab"
                                );
                                assert_eq!(
                                    ws.active,
                                    after_close(prev_active, t, ws.tabs.len()),
                                    "{what}: active tab updated atomically"
                                );
                            }
                            TabFate::Kept { tab: t, active } => {
                                assert_eq!(t, tab, "{what}");
                                if was_active == pick {
                                    assert_eq!(Some(active), expected, "{what}: handover");
                                } else {
                                    assert_eq!(active, was_active, "{what}: active untouched");
                                }
                                let left = ws.tabs[t].tiled_leaves().len();
                                let zoom_should_end = was_zoomed == Some(pick) || left < 2;
                                if zoom_should_end {
                                    assert_eq!(ws.tabs[t].zoomed, None, "{what}: zoom ends");
                                } else {
                                    assert_eq!(ws.tabs[t].zoomed, was_zoomed, "{what}: zoom stays");
                                }
                            }
                        }
                    }
                    4 => {
                        ws.activate_pane(pick);
                        assert_eq!(ws.tabs[tab].active, pick, "{what}");
                        if pick != was_active {
                            assert_eq!(ws.tabs[tab].zoomed, None, "{what}: another pane ends zoom");
                        } else {
                            assert_eq!(ws.tabs[tab].zoomed, was_zoomed, "{what}");
                        }
                    }
                    5 => {
                        let r = ws.toggle_zoom(tab);
                        if leaves.len() < 2 {
                            assert_eq!((r, ws.tabs[tab].zoomed), (None, None), "{what}");
                        } else if was_zoomed.is_some() {
                            assert_eq!((r, ws.tabs[tab].zoomed), (Some(false), None), "{what}");
                        } else {
                            assert_eq!(
                                (r, ws.tabs[tab].zoomed),
                                (Some(true), Some(was_active)),
                                "{what}"
                            );
                        }
                    }
                    6 => {
                        ws.end_zoom(tab);
                        assert_eq!(ws.tabs[tab].zoomed, None, "{what}");
                    }
                    _ => {
                        let idx = ws.push_tab(next_tab, "t".into(), PaneId::alloc(), fake("n"));
                        next_tab += 1;
                        ws.active = idx;
                    }
                }
                if let Err(e) = ws.check() {
                    panic!("{what}: {e}");
                }
                assert!(
                    ws.tabs.is_empty() || ws.active < ws.tabs.len(),
                    "{what}: the shown tab is a real tab"
                );
                check_geometry(&ws, &what);
            }
        }
    }

    #[test]
    fn a_zoom_ended_for_a_hidden_prompt_says_why() {
        let p = ids(3);
        assert_eq!(zoom_end_notice(Some(p[0]), &[]), None);
        assert_eq!(zoom_end_notice(None, &[p[1]]), None);
        assert_eq!(zoom_end_notice(Some(p[0]), &[p[0]]), None);
        let one = zoom_end_notice(Some(p[0]), &[p[0], p[1]]).expect("a notice");
        assert!(one.contains("another pane"), "{one}");
        let two = zoom_end_notice(Some(p[0]), &[p[1], p[2]]).expect("a notice");
        assert!(two.contains("2 panes"), "{two}");
    }

    #[test]
    fn a_prompt_behind_a_zoom_is_a_prompt_the_zoom_must_not_hide() {
        let p = ids(3);
        assert!(!zoom_hides_prompt(None, &[p[1]]), "no zoom hides nothing");
        assert!(!zoom_hides_prompt(Some(p[0]), &[]));
        assert!(
            !zoom_hides_prompt(Some(p[0]), &[p[0]]),
            "the zoomed pane's own prompt is in front"
        );
        assert!(zoom_hides_prompt(Some(p[0]), &[p[1]]));
        assert!(zoom_hides_prompt(Some(p[0]), &[p[0], p[2]]));
        assert!(zooming_would_hide_prompt(p[0], &[p[1]]));
        assert!(!zooming_would_hide_prompt(p[0], &[p[0]]));
    }

    #[test]
    fn the_tab_marker_is_for_background_tabs_and_panes_hidden_by_a_zoom() {
        let p = ids(2);
        // Another tab: any prompt.
        assert!(tab_attention(false, None, &[p[0]]));
        assert!(!tab_attention(false, None, &[]));
        // The shown tab: its waiting panes are on screen with their own mark (rc.5 on-screen
        // check: two panes needed an answer with the sidebar focused, and the shown tab had a dot).
        assert!(!tab_attention(true, None, &[p[0]]));
        assert!(!tab_attention(true, None, &[p[0], p[1]]));
        assert!(!tab_attention(true, None, &[]));
        // ...unless a zoom hides one.
        assert!(tab_attention(true, Some(p[0]), &[p[1]]));
        assert!(!tab_attention(true, Some(p[0]), &[p[0]]));
    }

    /// rc.5 on-screen check: switching tabs hid the "Save as bookmark?" bar, which resized the
    /// panes of the tab just left; the remote resize quiet time then swallowed the output that
    /// came right after. Only the shown tab's panes take a new size at once.
    #[test]
    fn only_the_shown_tabs_panes_are_resized_at_once() {
        let (mut ws, p) = three_panes();
        let other = PaneId::alloc();
        ws.push_tab(2, "o".into(), other, fake("o"));
        let a = tiles_area();
        for (shown, hidden) in [(0, 1), (1, 0)] {
            ws.active = shown;
            let sizes = ws.pane_sizes(a);
            assert_eq!(sizes.len(), 4);
            let shown_panes = ws.tabs[shown].all_panes();
            let hidden_panes = ws.tabs[hidden].all_panes();
            for (id, _, now) in &sizes {
                if shown_panes.contains(id) {
                    assert!(*now, "{id:?} of the shown tab is resized");
                } else {
                    assert!(hidden_panes.contains(id));
                    assert!(!*now, "{id:?} of a hidden tab is not resized");
                }
            }
            // Same rectangles as `pane_rects`.
            let rects: Vec<(PaneId, Rect)> = sizes.iter().map(|(i, r, _)| (*i, *r)).collect();
            assert_eq!(rects, ws.pane_rects(a));
        }
        let _ = p;
    }

    #[test]
    fn a_pane_size_is_its_own_whichever_pane_or_tab_is_active() {
        let (mut ws, p) = three_panes();
        let other = PaneId::alloc();
        ws.push_tab(2, "o".into(), other, fake("o"));
        let a = tiles_area();
        let baseline = ws.pane_rects(a);
        assert_eq!(baseline.len(), 4);
        for active_tab in 0..2 {
            for &pane in &p {
                ws.active = active_tab;
                ws.tabs[0].active = pane;
                assert_eq!(
                    ws.pane_rects(a),
                    baseline,
                    "tab {active_tab}, pane {pane:?}"
                );
            }
        }
        // A zoom changes only the zoomed pane's rectangle (the whole area); the hidden ones keep theirs.
        ws.tabs[0].active = p[1];
        ws.toggle_zoom(0);
        let zoomed = ws.pane_rects(a);
        for (id, r) in &zoomed {
            let before = baseline.iter().find(|(b, _)| b == id).map(|(_, r)| *r);
            if *id == p[1] {
                assert_eq!(*r, a);
            } else {
                assert_eq!(Some(*r), before, "{id:?} keeps its tiled size");
            }
        }
    }

    #[test]
    fn closing_a_tab_is_one_batch_that_never_relays_out_its_panes() {
        let (mut ws, p) = three_panes();
        let other = PaneId::alloc();
        ws.push_tab(2, "o".into(), other, fake("o"));
        ws.activate_pane(p[1]);
        ws.toggle_zoom(0);
        let before_other = ws.tabs[1].layout.clone();
        let gone = ws.close_tab(0);
        assert_eq!(
            gone.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
            p,
            "layout order"
        );
        // No pane was left behind and none was ever "closed alone": the other tab is intact.
        assert_eq!(ws.tabs.len(), 1);
        assert_eq!(ws.tabs[0].id, 2);
        assert_eq!(ws.tabs[0].layout, before_other);
        assert!(p.iter().all(|i| ws.pane(*i).is_none()));
        ws.check().expect("consistent");
        // A tab that is not there closes nothing.
        assert!(ws.close_tab(7).is_empty());
        ws.check().expect("consistent");
    }

    #[test]
    fn a_split_that_finishes_in_a_tab_that_is_not_shown_leaves_the_shown_tab_alone() {
        let (mut ws, p) = three_panes();
        let other = PaneId::alloc();
        ws.push_tab(2, "o".into(), other, fake("o"));
        ws.activate_pane(p[0]);
        ws.toggle_zoom(0);
        ws.active = 1; // the user moved to the second tab while the connect waited
        let n = PaneId::alloc();
        let t = ws
            .split_pane(p[0], Axis::Horizontal, n, fake("late"))
            .expect("target is here");
        assert_eq!(t, 0);
        assert!(
            !split_shows_tab(ws.active, t),
            "the root does not switch to it"
        );
        assert!(split_shows_tab(0, t));
        assert_eq!(ws.active, 1, "the shown tab did not change");
        assert_eq!(
            ws.active_pane_id(),
            Some(other),
            "the keyboard's pane did not change"
        );
        assert_eq!(ws.tabs[0].active, n, "it is its own tab's active pane");
        assert_eq!(ws.tabs[0].zoomed, None);
        ws.check().expect("consistent");
    }

    /// Tabs with ids 1..=n (the first pane of each is a new id); the shown tab is `active`.
    fn strip(n: usize, active: usize) -> Workspace<Fake> {
        let mut ws: Workspace<Fake> = Workspace::default();
        for i in 0..n {
            ws.push_tab(i as u64 + 1, format!("t{i}"), PaneId::alloc(), fake("p"));
        }
        ws.active = active;
        ws
    }

    fn order(ws: &Workspace<Fake>) -> Vec<u64> {
        ws.tabs.iter().map(|t| t.id).collect()
    }

    #[test]
    fn moving_a_tab_reorders_and_the_shown_tab_stays_the_same_tab() {
        // The shown tab is moved: the index follows it, both ways.
        let mut ws = strip(4, 1);
        assert!(ws.move_tab(1, 3));
        assert_eq!((order(&ws), ws.active), (vec![1, 3, 4, 2], 3));
        assert!(ws.move_tab(3, 0));
        assert_eq!((order(&ws), ws.active), (vec![2, 1, 3, 4], 0));
        // Another tab moves across the shown one, from the left and from the right.
        let mut ws = strip(4, 2);
        assert!(ws.move_tab(0, 3));
        assert_eq!((order(&ws), ws.active), (vec![2, 3, 4, 1], 1));
        assert_eq!(ws.tabs[ws.active].id, 3);
        assert!(ws.move_tab(3, 0));
        assert_eq!((order(&ws), ws.active), (vec![1, 2, 3, 4], 2));
        // Another tab moves without crossing the shown one: its index does not change.
        let mut ws = strip(4, 0);
        assert!(ws.move_tab(2, 3));
        assert_eq!((order(&ws), ws.active), (vec![1, 2, 4, 3], 0));
        ws.check().expect("consistent");
    }

    #[test]
    fn moving_a_tab_to_the_ends_and_to_nowhere() {
        let mut ws = strip(3, 2);
        assert!(ws.move_tab(0, 2), "first to last");
        assert_eq!((order(&ws), ws.active), (vec![2, 3, 1], 1));
        assert!(ws.move_tab(2, 0), "last to first");
        assert_eq!((order(&ws), ws.active), (vec![1, 2, 3], 2));
        // Same place, and places that are not tabs: nothing happens.
        assert!(!ws.move_tab(1, 1));
        assert!(!ws.move_tab(0, 3));
        assert!(!ws.move_tab(3, 0));
        assert_eq!((order(&ws), ws.active), (vec![1, 2, 3], 2));
        let mut one = strip(1, 0);
        assert!(!one.move_tab(0, 0));
        let mut none: Workspace<Fake> = Workspace::default();
        assert!(!none.move_tab(0, 1));
        assert_eq!(none.active, 0);
    }

    #[test]
    fn moving_a_tab_keeps_panes_zoom_and_each_tabs_active_pane() {
        let mut ws = strip(3, 0);
        let first = ws.tabs[0].active;
        let second = PaneId::alloc();
        assert!(add(&mut ws, 0, Axis::Horizontal, second, fake("b")));
        ws.tabs[0].active = second;
        assert_eq!(ws.toggle_zoom(0), Some(true));
        let before: Vec<_> = {
            let mut v: Vec<PaneId> = ws.panes().map(|(i, _)| i).collect();
            v.sort();
            v
        };
        assert!(ws.move_tab(0, 2));
        assert_eq!(ws.active, 2, "the shown tab is the moved one");
        assert_eq!(ws.tabs[2].zoomed, Some(second));
        assert_eq!(ws.tabs[2].active, second);
        assert_eq!(ws.tabs[2].tiled_leaves(), vec![first, second]);
        assert_eq!(ws.active_pane_id(), Some(second), "the keyboard's pane");
        let mut after: Vec<PaneId> = ws.panes().map(|(i, _)| i).collect();
        after.sort();
        assert_eq!(before, after);
        ws.check().expect("consistent");
        // Every tab is still found by the pane that lives in it.
        for (i, t) in ws.tabs.iter().enumerate() {
            for l in t.all_panes() {
                assert_eq!(ws.tab_index_of(l), Some(i));
            }
        }
    }

    #[test]
    fn random_moves_keep_every_rule_and_the_shown_tab() {
        for seed in 0..30u64 {
            let mut rng = Lcg(seed);
            let n = 2 + rng.next(6);
            let mut ws = strip(n, rng.next(n));
            for step in 0..100 {
                let shown = ws.tabs[ws.active].id;
                let (from, to) = (rng.next(n), rng.next(n));
                let mut want = order(&ws);
                let moved = ws.move_tab(from, to);
                assert_eq!(moved, from != to, "seed {seed} step {step}");
                let t = want.remove(from);
                want.insert(to, t);
                assert_eq!(order(&ws), want, "seed {seed} step {step}");
                assert_eq!(ws.tabs[ws.active].id, shown, "seed {seed} step {step}");
                ws.check().expect("consistent");
            }
        }
    }

    #[test]
    fn closing_the_active_last_tab_updates_active_atomically() {
        let mut ws = strip(3, 2);
        let last_pane = ws.tabs[2].active;
        let (_, fate) = ws.close_pane(last_pane).expect("exists");
        assert!(matches!(fate, TabFate::Removed { tab: 2, .. }));
        assert_eq!(ws.active, 1, "active clamped immediately on close_pane");
        ws.check().expect("workspace invariant holds immediately");

        let removed = ws.close_tab(1);
        assert_eq!(removed.len(), 1);
        assert_eq!(ws.active, 0, "active clamped immediately on close_tab");
        ws.check().expect("workspace invariant holds immediately");

        let removed = ws.close_tab(0);
        assert_eq!(removed.len(), 1);
        assert_eq!(ws.active, 0, "empty workspace keeps active == 0");
        ws.check().expect("empty workspace invariant holds");
    }

    #[test]
    fn check_rejects_out_of_bounds_active_index() {
        let mut ws = strip(2, 1);
        ws.active = 2;
        assert!(ws.check().is_err());

        let empty: Workspace<Fake> = Workspace {
            active: 1,
            ..Default::default()
        };
        assert!(empty.check().is_err());
    }

    #[test]
    fn non_allocating_layout_helpers_match_leaves() {
        let p = [
            PaneId::alloc(),
            PaneId::alloc(),
            PaneId::alloc(),
            PaneId::alloc(),
        ];
        let leaf = Layout::Leaf(p[0]);
        assert_eq!(leaf.leaf_count(), leaf.leaves().len());
        assert_eq!(leaf.try_first_leaf(), leaf.leaves().first().copied());
        assert!(leaf.any_leaf(|id| id == p[0]));
        assert!(!leaf.any_leaf(|id| id == p[1]));

        let nested = Layout::Split {
            axis: Axis::Horizontal,
            children: vec![
                (Layout::Leaf(p[0]), 0.3),
                (
                    Layout::Split {
                        axis: Axis::Vertical,
                        children: vec![(Layout::Leaf(p[1]), 0.5), (Layout::Leaf(p[2]), 0.5)],
                    },
                    0.4,
                ),
                (Layout::Leaf(p[3]), 0.3),
            ],
        };
        let leaves = nested.leaves();
        assert_eq!(nested.leaf_count(), leaves.len());
        assert_eq!(nested.try_first_leaf(), leaves.first().copied());

        let mut collected = Vec::new();
        nested.for_each_leaf(|id| collected.push(id));
        assert_eq!(collected, leaves);

        for target in p {
            assert_eq!(nested.any_leaf(|id| id == target), leaves.contains(&target));
            assert_eq!(
                nested.find_leaf(|id| (id == target).then_some(id)),
                Some(target)
            );
        }
        let missing = PaneId::alloc();
        assert!(!nested.any_leaf(|id| id == missing));
        assert_eq!(nested.find_leaf(|id| (id == missing).then_some(id)), None);

        let tab = Tab {
            id: 1,
            title: "t".into(),
            name: None,
            origin: p[2],
            layout: Some(nested),
            floating: Vec::new(),
            active: p[1],
            zoomed: Some(p[1]),
            pinned: false,
            group_id: None,
        };
        assert_eq!(tab.label_pane(), p[2]);
        assert_eq!(
            tab.zoom_indicator(),
            Some(ZoomIndicator { index: 2, count: 4 })
        );
        // Attention check matches tab_attention for background, shown, and zoomed tabs.
        assert!(!tab_has_attention(&tab, true, |id| id == p[1]));
        assert!(tab_has_attention(&tab, true, |id| id == p[2]));
        assert!(tab_has_attention(&tab, false, |id| id == p[1]));
        assert!(!tab_has_attention(&tab, false, |_| false));
    }

    #[test]
    fn floating_and_docking_preserve_invariants_and_last_floating_closes_tab() {
        let a = Rect::new(0.0, 0.0, 1200.0, 800.0);
        let p = ids(3);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "t".into(), p[0], fake("a"));
        assert!(
            ws.split_pane(p[0], Axis::Horizontal, p[1], fake("b"))
                .is_some()
        );
        assert!(
            ws.split_pane(p[1], Axis::Vertical, p[2], fake("c"))
                .is_some()
        );

        // Float p[1] and p[2].
        assert!(ws.float_pane_in(p[1], a));
        assert!(!ws.float_pane_in(p[1], a), "already floating");
        assert!(ws.float_pane_in(p[2], a));
        ws.check().expect("valid with 1 tiled + 2 floating");
        assert_eq!(ws.tabs[0].tiled_leaves(), vec![p[0]]);
        assert_eq!(ws.tabs[0].top_floating(), Some(p[2]));

        // Raise p[1] to top z.
        assert!(ws.raise_floating(p[1]));
        assert_eq!(ws.tabs[0].top_floating(), Some(p[1]));

        // Float the last tiled pane p[0]: layout becomes None, tab stays alive.
        assert!(ws.float_pane_in(p[0], a));
        assert!(ws.tabs[0].layout.is_none());
        assert_eq!(ws.tabs[0].floating.len(), 3);
        assert_eq!(ws.tabs[0].top_floating(), Some(p[0]));
        ws.check().expect("valid with all floating");

        // Move & resize clamping never allows off-screen or undersized floating panes.
        assert!(ws.move_floating(p[0], FloatRect::new(-1.0, 2.0, 0.5, 0.5), a));
        let r0 = ws.tabs[0].floating_pane(p[0]).expect("floating").rect;
        assert!(r0.is_valid());
        assert_eq!(r0.x, 0.0);
        assert!((r0.y - 0.5).abs() < 1e-5);
        assert!(ws.resize_floating(p[0], FloatRect::new(0.9, 0.9, 0.01, 0.01), a));
        let r0 = ws.tabs[0].floating_pane(p[0]).expect("floating").rect;
        assert!(r0.is_valid());
        assert!(r0.w * a.w >= crate::ui::tiles::MIN_PANE_W - 0.5);

        // Zoom works when floating panes exist and hides them in indicator count.
        // Activating p[1] raises it to top of z-order ([p[2], p[0], p[1]]), so it is 3 of 3.
        ws.activate_pane(p[1]);
        assert_eq!(ws.toggle_zoom(0), Some(true));
        assert_eq!(
            ws.tabs[0].zoom_indicator(),
            Some(ZoomIndicator { index: 3, count: 3 })
        );
        let zoomed_rects = ws.pane_rects(a);
        assert_eq!(
            zoomed_rects
                .iter()
                .find(|(id, _)| *id == p[1])
                .map(|(_, r)| *r),
            Some(a)
        );
        // Unzooming restores floating panes.
        assert_eq!(ws.toggle_zoom(0), Some(false));
        ws.check().expect("valid after unzoom");

        // Dock p[0] back into tiled tree.
        assert_eq!(ws.toggle_float_pane_in(p[0], a), Some(false));
        assert_eq!(ws.tabs[0].tiled_leaves(), vec![p[0]]);
        assert_eq!(ws.tabs[0].floating.len(), 2);

        // Closing the active floating pane focuses the next top-most floating pane.
        ws.activate_pane(p[1]);
        let (_, fate) = ws.close_pane(p[1]).expect("exists");
        assert_eq!(
            fate,
            TabFate::Kept {
                tab: 0,
                active: p[2]
            }
        );
        // Close remaining tiled pane p[0]: tab stays with floating p[2] active.
        let (_, fate) = ws.close_pane(p[0]).expect("exists");
        assert_eq!(
            fate,
            TabFate::Kept {
                tab: 0,
                active: p[2]
            }
        );
        assert!(ws.tabs[0].layout.is_none());
        // Closing the last floating pane closes the tab cleanly!
        let (_, fate) = ws.close_pane(p[2]).expect("exists");
        assert_eq!(fate, TabFate::Removed { tab: 0, tab_id: 1 });
        assert!(ws.is_empty());
        ws.check().expect("empty workspace valid");
    }

    #[test]
    fn swap_panes_works_for_tiled_floating_and_cross_tab() {
        let a = Rect::new(0.0, 0.0, 1200.0, 800.0);
        let p = ids(4);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "t1".into(), p[0], fake("0"));
        ws.split_pane(p[0], Axis::Horizontal, p[1], fake("1"));
        ws.split_pane(p[1], Axis::Vertical, p[2], fake("2"));
        ws.push_tab(2, "t2".into(), p[3], fake("3"));

        // Self or unknown -> false.
        assert!(!ws.swap_panes(p[0], p[0]));
        assert!(!ws.swap_panes(p[0], PaneId::alloc()));

        // Tiled <-> tiled within tab 0.
        assert!(ws.swap_panes(p[0], p[2]));
        assert_eq!(ws.tabs[0].tiled_leaves(), vec![p[2], p[1], p[0]]);
        ws.check().expect("valid");

        // Float p[1], then swap floating p[1] with tiled p[0].
        assert!(ws.float_pane_in(p[1], a));
        assert!(ws.swap_panes(p[1], p[0]));
        assert!(ws.tabs[0].is_floating(p[0]));
        assert!(!ws.tabs[0].is_floating(p[1]));
        assert_eq!(ws.tabs[0].tiled_leaves(), vec![p[2], p[1]]);
        ws.check().expect("valid");

        // Cross-tab swap (floating p[0] in tab 0 <-> tiled p[3] in tab 1).
        assert!(ws.swap_panes(p[0], p[3]));
        assert!(ws.tabs[0].is_floating(p[3]));
        assert_eq!(ws.tabs[1].tiled_leaves(), vec![p[0]]);
        ws.check().expect("valid");
    }

    #[test]
    fn move_pane_to_split_handles_same_tab_floating_cross_tab_and_no_room() {
        let area = Rect::new(0.0, 0.0, 1000.0, 600.0);
        let no_hdr = |_: PaneId| 0.0;
        let p = ids(4);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "t1".into(), p[0], fake("0"));
        ws.split_pane(p[0], Axis::Horizontal, p[1], fake("1"));
        ws.push_tab(2, "t2".into(), p[2], fake("2"));
        ws.split_pane(p[2], Axis::Horizontal, p[3], fake("3"));

        // Refused on self or missing.
        assert_eq!(
            ws.move_pane_refusal(p[0], p[0], Dir::Left, area, &no_hdr),
            Some(PaneMoveResult::SamePane)
        );
        assert_eq!(
            ws.move_pane_refusal(p[0], PaneId::alloc(), Dir::Left, area, &no_hdr),
            Some(PaneMoveResult::Gone)
        );

        // Same-tab move: p[0] moves below p[1].
        assert_eq!(
            ws.move_pane_to_split_checked(p[0], p[1], Dir::Down, area, &no_hdr),
            PaneMoveResult::Done
        );
        assert_eq!(ws.tabs[0].tiled_leaves(), vec![p[1], p[0]]);
        ws.check().expect("valid");

        // Float p[0], then dock-split it to the Left of p[1].
        assert!(ws.float_pane_in(p[0], area));
        assert!(ws.move_pane_to_split(p[0], p[1], Dir::Left));
        assert!(!ws.tabs[0].is_floating(p[0]));
        assert_eq!(ws.tabs[0].tiled_leaves(), vec![p[0], p[1]]);
        ws.check().expect("valid");

        // Cross-tab move: p[3] from tab 2 moves into tab 1 right of p[1].
        assert_eq!(
            ws.move_pane_to_split_checked(p[3], p[1], Dir::Right, area, &no_hdr),
            PaneMoveResult::Done
        );
        assert_eq!(ws.tabs[0].tiled_leaves(), vec![p[0], p[1], p[3]]);
        assert_eq!(ws.tabs[1].tiled_leaves(), vec![p[2]]);
        ws.check().expect("valid");

        // No room check: tiny area refuses without mutating.
        let tiny = Rect::new(0.0, 0.0, 500.0, 600.0);
        assert_eq!(
            ws.move_pane_to_split_checked(p[2], p[3], Dir::Right, tiny, &no_hdr),
            PaneMoveResult::NoRoom
        );
        assert_eq!(ws.tabs.len(), 2);
        ws.check().expect("valid");

        // Moving the sole pane of tab 2 into tab 1 closes tab 2 cleanly.
        assert_eq!(
            ws.move_pane_to_split_checked(p[2], p[3], Dir::Down, area, &no_hdr),
            PaneMoveResult::Done
        );
        assert_eq!(ws.tabs.len(), 1);
        assert_eq!(ws.tabs[0].pane_count(), 4);
        ws.check().expect("valid");
    }

    #[test]
    fn move_pane_to_tab_and_detach_to_new_tab_preserve_invariants() {
        let p = ids(3);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "t1".into(), p[0], fake("0"));
        ws.split_pane(p[0], Axis::Horizontal, p[1], fake("1"));
        ws.push_tab(2, "t2".into(), p[2], fake("2"));

        // Detaching from a 1-pane tab is a no-op.
        assert_eq!(ws.detach_pane_to_new_tab(p[2], 3, "t3".into()), None);

        // Detaching p[1] from tab 1 creates tab 3 and selects it.
        let idx = ws
            .detach_pane_to_new_tab(p[1], 3, "t3".into())
            .expect("detached");
        assert_eq!(idx, 2);
        assert_eq!(ws.active, 2);
        assert_eq!(ws.tabs[0].tiled_leaves(), vec![p[0]]);
        assert_eq!(ws.tabs[2].tiled_leaves(), vec![p[1]]);
        ws.check().expect("valid");

        // Moving sole pane p[1] of tab 3 into tab 2 removes tab 3 and selects tab 2.
        assert!(!ws.move_pane_to_tab(p[1], 3), "same tab is no-op");
        assert!(ws.move_pane_to_tab(p[1], 2));
        assert_eq!(ws.tabs.len(), 2);
        assert_eq!(ws.tabs[1].tiled_leaves(), vec![p[2], p[1]]);
        assert_eq!(ws.active, 1);
        ws.check().expect("valid");
    }

    #[test]
    fn check_catches_floating_invariant_violations() {
        let p = ids(2);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "t".into(), p[0], fake("0"));
        ws.split_pane(p[0], Axis::Horizontal, p[1], fake("1"));

        // Pane in both layout and floating.
        ws.tabs[0].floating.push(FloatingPane {
            pane_id: p[0],
            rect: FloatRect::new(0.1, 0.1, 0.5, 0.5),
            z: 1,
        });
        assert!(ws.check().is_err());

        // Empty tab (neither layout nor floating).
        ws.tabs[0].floating.clear();
        ws.tabs[0].layout = None;
        assert!(ws.check().is_err());

        // Invalid floating rect (off-screen).
        ws.tabs[0].floating.push(FloatingPane {
            pane_id: p[0],
            rect: FloatRect::new(0.8, 0.8, 0.5, 0.5),
            z: 1,
        });
        assert!(ws.check().is_err());
    }

    #[test]
    fn tab_pane_rects_is_scoped_to_that_tab_so_neighbour_never_crosses_tabs() {
        let area = Rect::new(0.0, 0.0, 1000.0, 600.0);
        let p = ids(3);
        let (p1a, p1b, p2) = (p[0], p[1], p[2]);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "t1".into(), p1a, fake("1a"));
        ws.split_pane(p1a, Axis::Horizontal, p1b, fake("1b"));
        ws.push_tab(2, "t2".into(), p2, fake("2"));
        assert!(ws.float_pane_in(p2, area));
        assert!(ws.snap_floating(p2, SnapZone::RightHalf, area));

        let tab2_rects = ws.tabs[1].pane_rects(area);
        assert_eq!(tab2_rects.len(), 1);
        assert_eq!(tab2_rects[0].0, p2);
        assert_eq!(
            crate::ui::tiles::neighbour(&tab2_rects, p2, Dir::Left),
            None,
            "Tab 2 neighbour search must never jump to P1a in hidden Tab 1"
        );
    }

    #[test]
    fn intra_tab_move_pane_to_split_preserves_tab_origin() {
        let p = ids(2);
        let (a, b) = (p[0], p[1]);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "t1".into(), a, fake("origin"));
        ws.split_pane(a, Axis::Horizontal, b, fake("other"));
        assert_eq!(ws.tabs[0].origin, a);

        assert!(ws.move_pane_to_split(a, b, Dir::Right));
        assert_eq!(ws.tabs[0].tiled_leaves(), vec![b, a]);
        assert_eq!(
            ws.tabs[0].origin, a,
            "rearranging panes within the same tab must preserve tab.origin"
        );
        ws.check().expect("valid");
    }

    #[test]
    fn swapping_active_tiled_pane_with_background_floating_pane_raises_it_to_top_z() {
        let area = Rect::new(0.0, 0.0, 1200.0, 800.0);
        let p = ids(3);
        let (t1, f1, f2) = (p[0], p[1], p[2]);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "t1".into(), t1, fake("t1"));
        ws.split_pane(t1, Axis::Horizontal, f1, fake("f1"));
        ws.split_pane(f1, Axis::Vertical, f2, fake("f2"));

        // Float f1 (z=1), then f2 (z=2), then activate tiled t1.
        assert!(ws.float_pane_in(f1, area));
        assert!(ws.float_pane_in(f2, area));
        assert_eq!(ws.tabs[0].top_floating(), Some(f2));
        ws.activate_pane(t1);
        assert_eq!(ws.tabs[0].active, t1);

        // Swap active tiled t1 with background floating f1: t1 becomes floating and stays active,
        // so it must rise to top z-order above f2.
        assert!(ws.swap_panes(f1, t1));
        assert!(ws.tabs[0].is_floating(t1));
        assert_eq!(ws.tabs[0].active, t1);
        assert_eq!(ws.tabs[0].top_floating(), Some(t1));
        ws.check().expect("valid");
    }

    #[test]
    fn push_layout_tab_and_replace_in_place_preserve_tree_and_ratios() {
        let p = ids(4);
        let mut layout = Layout::Split {
            axis: Axis::Horizontal,
            children: vec![
                (Layout::Leaf(p[0]), 0.3),
                (
                    Layout::Split {
                        axis: Axis::Vertical,
                        children: vec![(Layout::Leaf(p[1]), 0.25), (Layout::Leaf(p[2]), 0.75)],
                    },
                    0.7,
                ),
            ],
        };
        layout.normalize();
        let mut ws: Workspace<Fake> = Workspace::default();
        let idx = ws
            .push_layout_tab(
                42,
                "Layout".into(),
                Some("My tab".into()),
                layout,
                vec![
                    (p[0], fake("local")),
                    (p[1], fake("bm")),
                    (p[2], fake("ssh")),
                ],
            )
            .expect("valid layout tab");
        assert_eq!(idx, 0);
        ws.tabs[0].zoomed = Some(p[1]);
        ws.tabs[0].active = p[1];
        ws.tabs[0].origin = p[1];

        let (prev, rep_idx) = ws
            .replace_pane_in_place(p[1], p[3], fake("connected"))
            .expect("replaced");
        assert_eq!(prev.title, "bm");
        assert_eq!(rep_idx, 0);
        assert_eq!(ws.tabs[0].id, 42);
        assert_eq!(ws.tabs[0].name.as_deref(), Some("My tab"));
        assert_eq!(ws.tabs[0].active, p[3]);
        assert_eq!(ws.tabs[0].origin, p[3]);
        assert_eq!(ws.tabs[0].zoomed, Some(p[3]));
        assert_eq!(ws.tabs[0].tiled_leaves(), vec![p[0], p[3], p[2]]);
        let Some(Layout::Split { children, .. }) = &ws.tabs[0].layout else {
            panic!("expected outer split");
        };
        assert!((children[0].1 - 0.3).abs() < 1e-5);
        assert!((children[1].1 - 0.7).abs() < 1e-5);
        ws.check().expect("workspace invariants hold");
    }

    #[test]
    fn take_and_insert_tab_preserves_multi_pane_split_tree_and_all_states() {
        let mut src: Workspace<Fake> = Workspace::default();
        let (p0, p1, p2, other) = (
            PaneId::alloc(),
            PaneId::alloc(),
            PaneId::alloc(),
            PaneId::alloc(),
        );
        let tab_id = alloc_tab_id();
        src.push_tab(tab_id, "prod".into(), p0, fake("p0"));
        assert_eq!(
            src.split_pane(p0, Axis::Horizontal, p1, fake("p1")),
            Some(0)
        );
        assert_eq!(src.split_pane(p1, Axis::Vertical, p2, fake("p2")), Some(0));
        src.set_tab_name(tab_id, Some("custom".into()));
        src.activate_pane(p1);
        assert_eq!(src.toggle_zoom(0), Some(true));
        src.push_tab(alloc_tab_id(), "other".into(), other, fake("other"));

        let expected_layout = src.tabs[0].layout.clone();
        let detached = src.take_tab(0).expect("tab exists");
        assert_eq!(detached.pane_ids(), vec![p0, p1, p2]);
        src.check().expect("source consistent after take");
        assert_eq!(src.tabs.len(), 1);
        assert_eq!(src.tabs[0].active, other);
        assert!(src.pane(p0).is_none() && src.pane(p1).is_none() && src.pane(p2).is_none());

        let mut dst: Workspace<Fake> = Workspace::default();
        let dst_p = PaneId::alloc();
        dst.push_tab(alloc_tab_id(), "dst".into(), dst_p, fake("dst"));
        let idx = dst.insert_tab(detached, Some(0));
        assert_eq!(idx, 0);
        assert_eq!(dst.active, 0);
        dst.check().expect("dest consistent after insert");
        assert_eq!(dst.tabs[0].layout, expected_layout);
        assert_eq!(dst.tabs[0].active, p1);
        assert_eq!(dst.tabs[0].zoomed, Some(p1));
        assert_eq!(dst.tabs[0].name.as_deref(), Some("custom"));
        assert_eq!(dst.tabs[0].origin, p0);
        assert_eq!(dst.pane(p0).map(|s| s.title.as_str()), Some("p0"));
        assert_eq!(dst.pane(p1).map(|s| s.title.as_str()), Some("p1"));
        assert_eq!(dst.pane(p2).map(|s| s.title.as_str()), Some("p2"));
    }

    #[test]
    fn detaching_a_pane_preserves_state_collapses_split_and_focuses_new_tab() {
        let p = ids(3);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "one".into(), p[0], fake("one"));
        // Single-pane tab refuses to detach.
        assert_eq!(ws.detach_pane(p[0], 2, "x".into()), None);
        assert_eq!(ws.tabs.len(), 1);
        assert_eq!(ws.active, 0);

        // Nested split [p0 | [p1 / p2]]: detaching p1 collapses the inner vertical split.
        assert!(
            ws.split_pane(p[0], Axis::Horizontal, p[1], fake("two"))
                .is_some()
        );
        assert!(
            ws.split_pane(p[1], Axis::Vertical, p[2], fake("three"))
                .is_some()
        );
        assert!(
            ws.deliver(p[1], |s| s.notices.push("kept".into()))
                .is_some()
        );
        ws.activate_pane(p[1]);
        ws.toggle_zoom(0);

        let detached = ws
            .detach_pane(p[1], 10, "two".into())
            .expect("detaches from multi-pane tab");
        assert_eq!(
            detached,
            DetachedPane {
                source_tab: 0,
                source_active: p[2],
                new_tab: 1,
            }
        );
        assert_eq!(ws.tabs.len(), 2);
        assert_eq!(ws.active, 1);
        assert_eq!(ws.active_pane_id(), Some(p[1]));
        assert_eq!(ws.tabs[0].tiled_leaves(), vec![p[0], p[2]]);
        assert!(matches!(
            &ws.tabs[0].layout,
            Some(Layout::Split { axis: Axis::Horizontal, children }) if children.len() == 2
        ));
        assert_eq!(ws.tabs[0].zoomed, None, "zoom on detached pane ends");
        assert_eq!(ws.tabs[1].id, 10);
        assert_eq!(ws.tabs[1].layout, Some(Layout::Leaf(p[1])));
        assert_eq!(ws.tabs[1].origin, p[1]);
        assert_eq!(
            ws.pane(p[1]).map(|s| s.notices.as_slice()),
            Some(&["kept".into()][..])
        );
        ws.check().expect("consistent");

        // Duplicate new_tab_id or missing pane refuses cleanly.
        assert_eq!(ws.detach_pane(p[0], 10, "dup-id".into()), None);
        assert_eq!(ws.detach_pane(PaneId::alloc(), 11, "missing".into()), None);
        // Detaching the second pane from a 2-pane tab collapses source back to a single leaf.
        let second = ws.detach_pane(p[0], 11, "one".into()).expect("detaches");
        assert_eq!(second.new_tab, 2);
        assert_eq!(ws.tabs[0].layout, Some(Layout::Leaf(p[2])));
        assert_eq!(ws.tabs[0].origin, p[2]);
        assert_eq!(ws.tabs[0].active, p[2]);
        ws.check().expect("consistent");
    }

    /// Audit 4 R1: the keyboard and menu "Detach pane" (`detach_pane`) gives a pane that came from
    /// a tab the user named that name back, as dragging it to the strip does.
    #[test]
    fn detach_pane_gives_back_the_name_of_the_tab_the_pane_came_from() {
        let p = ids(2);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "one".into(), p[0], fake("one"));
        ws.split_pane(p[0], Axis::Horizontal, p[1], fake("two"));
        ws.came_from_tab_name.insert(p[1], "Build box".into());
        ws.detach_pane(p[1], 10, "two".into()).expect("detaches");
        assert_eq!(ws.tabs[1].name.as_deref(), Some("Build box"));
        assert!(ws.came_from_tab_name.is_empty(), "the name is used once");
        assert_eq!(ws.tabs[0].name, None);
        // The strip way gives the same answer.
        let q = ids(2);
        let mut ws2: Workspace<Fake> = Workspace::default();
        ws2.push_tab(1, "one".into(), q[0], fake("one"));
        ws2.split_pane(q[0], Axis::Horizontal, q[1], fake("two"));
        ws2.came_from_tab_name.insert(q[1], "Build box".into());
        ws2.detach_pane_to_new_tab(q[1], 10, "two".into())
            .expect("detaches");
        assert_eq!(ws2.tabs[1].name, ws.tabs[1].name);
    }

    /// Audit 4 R3: a pane replaced in place (a Reconnect) keeps the tab name it would give back.
    #[test]
    fn replacing_a_pane_in_place_moves_its_remembered_tab_name() {
        let p = ids(3);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "one".into(), p[0], fake("one"));
        ws.split_pane(p[0], Axis::Horizontal, p[1], fake("two"));
        ws.came_from_tab_name.insert(p[1], "Build box".into());
        ws.replace_pane_in_place(p[1], p[2], fake("again"))
            .expect("replaces");
        assert_eq!(
            ws.came_from_tab_name.get(&p[2]).map(String::as_str),
            Some("Build box")
        );
        assert!(!ws.came_from_tab_name.contains_key(&p[1]));
        ws.detach_pane(p[2], 10, "again".into()).expect("detaches");
        assert_eq!(ws.tabs[1].name.as_deref(), Some("Build box"));
    }

    /// Audit 5 B3: the tab name a pane remembers belongs to the pane: a tab moved to another
    /// window takes it along, and splitting the pane out there gives the name back.
    #[test]
    fn a_remembered_tab_name_moves_with_its_pane_to_another_workspace() {
        let p = ids(2);
        let mut src: Workspace<Fake> = Workspace::default();
        src.push_tab(1, "one".into(), p[0], fake("one"));
        src.split_pane(p[0], Axis::Horizontal, p[1], fake("two"));
        src.came_from_tab_name.insert(p[1], "Build box".into());
        let detached = src.take_tab(0).expect("takes");
        assert!(
            src.came_from_tab_name.is_empty(),
            "the source no longer holds it"
        );
        let mut dst: Workspace<Fake> = Workspace::default();
        dst.push_tab(9, "other".into(), PaneId::alloc(), fake("other"));
        dst.insert_tab(detached, None);
        dst.detach_pane(p[1], 20, "two".into()).expect("detaches");
        let t = dst.tabs.iter().find(|t| t.id == 20).expect("new tab");
        assert_eq!(t.name.as_deref(), Some("Build box"));
    }

    /// Audit 5 B3: naming (or un-naming) the tab that now hosts a docked pane ends what the pane
    /// remembers, so a later split-out does not bring back a name from before.
    #[test]
    fn renaming_the_host_tab_drops_the_names_its_panes_remember() {
        let p = ids(2);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "one".into(), p[0], fake("one"));
        ws.split_pane(p[0], Axis::Horizontal, p[1], fake("two"));
        ws.came_from_tab_name.insert(p[1], "Build box".into());
        // The name it has already (none) is no rename.
        assert!(ws.set_tab_name(1, None));
        assert_eq!(ws.came_from_tab_name.len(), 1);
        assert!(ws.set_tab_name(1, Some("Servers".into())));
        assert!(ws.came_from_tab_name.is_empty());
        ws.detach_pane(p[1], 10, "two".into()).expect("detaches");
        assert_eq!(ws.tabs[1].name, None);
        // A rename of another tab leaves it alone.
        let q = ids(3);
        let mut ws2: Workspace<Fake> = Workspace::default();
        ws2.push_tab(1, "one".into(), q[0], fake("one"));
        ws2.split_pane(q[0], Axis::Horizontal, q[1], fake("two"));
        ws2.push_tab(2, "other".into(), q[2], fake("other"));
        ws2.came_from_tab_name.insert(q[1], "Build box".into());
        assert!(ws2.set_tab_name(2, Some("x".into())));
        assert_eq!(ws2.came_from_tab_name.len(), 1);
    }

    #[test]
    fn detaching_the_origin_pane_updates_source_origin_for_title_refresh() {
        let p = ids(2);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "alpha".into(), p[0], fake("alpha"));
        ws.split_pane(p[0], Axis::Horizontal, p[1], fake("beta"));
        ws.activate_pane(p[0]);
        let detached = ws.detach_pane(p[0], 2, "alpha".into()).expect("detaches");
        assert_eq!(detached.source_active, p[1]);
        assert_eq!(ws.tabs[0].origin, p[1]);
        ws.refresh_titles();
        assert_eq!(ws.tabs[0].title, "beta");
        assert_eq!(ws.tabs[1].title, "alpha");
        ws.check().expect("consistent");
    }

    #[test]
    fn sync_tab_layout_replaces_tree_atomically_and_maintains_invariants() {
        let p = ids(4);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "win".into(), p[0], fake("p0"));

        // Grow from 1 pane to 3 panes (p0 kept, p1 and p2 added).
        let layout_3 = Layout::Split {
            axis: Axis::Horizontal,
            children: vec![
                (Layout::Leaf(p[0]), 0.5),
                (
                    Layout::Split {
                        axis: Axis::Vertical,
                        children: vec![(Layout::Leaf(p[1]), 0.5), (Layout::Leaf(p[2]), 0.5)],
                    },
                    0.5,
                ),
            ],
        };
        let removed = ws
            .sync_tab_layout(1, layout_3, vec![(p[1], fake("p1")), (p[2], fake("p2"))])
            .expect("sync 1->3");
        assert!(removed.is_empty());
        assert_eq!(ws.tabs[0].tiled_leaves(), vec![p[0], p[1], p[2]]);
        ws.check().expect("consistent");

        // Replace p0 and p2 with p3 (p1 survives, p0 and p2 removed).
        ws.activate_pane(p[0]);
        let layout_2 = Layout::Split {
            axis: Axis::Vertical,
            children: vec![(Layout::Leaf(p[1]), 0.4), (Layout::Leaf(p[3]), 0.6)],
        };
        let removed = ws
            .sync_tab_layout(1, layout_2, vec![(p[3], fake("p3"))])
            .expect("sync 3->2");
        let removed_ids: Vec<PaneId> = removed.into_iter().map(|(id, _)| id).collect();
        assert_eq!(removed_ids, vec![p[0], p[2]]);
        assert_eq!(ws.tabs[0].tiled_leaves(), vec![p[1], p[3]]);
        assert_eq!(ws.tabs[0].active, p[1]);
        assert!(ws.pane(p[0]).is_none());
        assert!(ws.pane(p[2]).is_none());
        ws.check().expect("consistent");
    }

    #[test]
    fn push_layout_tab_and_sync_tab_layout_reject_duplicate_and_cross_tab_panes() {
        let p = ids(4);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "tab1".into(), p[0], fake("p0"));
        ws.push_tab(2, "tab2".into(), p[1], fake("p1"));

        // Duplicate leaf inside a layout is rejected by both push_layout_tab and sync_tab_layout.
        let dup_layout = Layout::Split {
            axis: Axis::Horizontal,
            children: vec![(Layout::Leaf(p[2]), 0.5), (Layout::Leaf(p[2]), 0.5)],
        };
        assert!(
            ws.push_layout_tab(
                3,
                "dup".into(),
                None,
                dup_layout.clone(),
                vec![(p[2], fake("p2")), (p[3], fake("p3"))],
            )
            .is_none()
        );
        assert!(
            ws.sync_tab_layout(1, dup_layout, vec![(p[2], fake("p2"))])
                .is_none()
        );

        // Cross-tab leaf collision (referencing tab1's p0 inside tab2 or a new tab3) is rejected.
        let cross_tab = Layout::Split {
            axis: Axis::Horizontal,
            children: vec![(Layout::Leaf(p[1]), 0.5), (Layout::Leaf(p[0]), 0.5)],
        };
        assert!(ws.sync_tab_layout(2, cross_tab, vec![]).is_none());
        assert!(
            ws.push_layout_tab(
                3,
                "cross".into(),
                None,
                Layout::Leaf(p[0]),
                vec![(p[0], fake("dup0"))],
            )
            .is_none()
        );

        // Duplicate tab id is rejected.
        assert!(
            ws.push_layout_tab(
                1,
                "dup-id".into(),
                None,
                Layout::Leaf(p[2]),
                vec![(p[2], fake("p2"))],
            )
            .is_none()
        );

        // Workspace remains completely consistent and untouched after all rejected operations.
        assert_eq!(ws.tabs.len(), 2);
        ws.check().expect("consistent");
    }

    #[test]
    fn rotate_split_flips_parent_axis_and_normalizes_nested_merges() {
        let p = ids(3);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "t".into(), p[0], fake("a"));
        assert!(!ws.rotate_split(0, p[0]), "single leaf cannot rotate");

        ws.split_pane(p[0], Axis::Horizontal, p[1], fake("b"));
        assert!(ws.rotate_split(0, p[0]));
        assert!(matches!(
            ws.tabs[0].layout,
            Some(Layout::Split {
                axis: Axis::Vertical,
                ..
            })
        ));
        ws.check().expect("valid after rotate");

        // Nested split: split p[1] horizontally inside a vertical root, then rotate p[1] ->
        // its split becomes Vertical, matching the root, so normalize() merges into 3 vertical children!
        ws.split_pane(p[1], Axis::Horizontal, p[2], fake("c"));
        assert!(ws.rotate_split(0, p[2]));
        ws.check().expect("valid after nested merge rotate");
        match &ws.tabs[0].layout {
            Some(Layout::Split {
                axis: Axis::Vertical,
                children,
            }) => assert_eq!(children.len(), 3),
            other => panic!("expected merged 3-child vertical split, got {other:?}"),
        }
    }

    #[test]
    fn equalize_splits_resets_nested_ratios_to_equal_shares() {
        let p = ids(3);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "t".into(), p[0], fake("a"));
        assert!(!ws.equalize_splits(0));
        let layout = Layout::Split {
            axis: Axis::Horizontal,
            children: vec![
                (Layout::Leaf(p[0]), 0.8),
                (
                    Layout::Split {
                        axis: Axis::Vertical,
                        children: vec![(Layout::Leaf(p[1]), 0.2), (Layout::Leaf(p[2]), 0.8)],
                    },
                    0.2,
                ),
            ],
        };
        ws.sync_tab_layout(1, layout, vec![(p[1], fake("b")), (p[2], fake("c"))])
            .expect("sync");
        assert!(ws.equalize_splits(0));
        ws.check().expect("valid after equalize");
        if let Some(Layout::Split { children, .. }) = &ws.tabs[0].layout {
            assert!((children[0].1 - 0.5).abs() < 1e-4);
            assert!((children[1].1 - 0.5).abs() < 1e-4);
            if let Layout::Split {
                children: inner, ..
            } = &children[1].0
            {
                assert!((inner[0].1 - 0.5).abs() < 1e-4);
                assert!((inner[1].1 - 0.5).abs() < 1e-4);
            } else {
                panic!("expected inner split");
            }
        } else {
            panic!("expected root split");
        }
        assert!(
            !ws.equalize_splits(0),
            "second equalize is an idempotent no-op"
        );
    }

    #[test]
    fn pinned_tabs_maintain_partition_and_constrain_reordering() {
        let p = ids(4);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(10, "t0".into(), p[0], fake("0"));
        ws.push_tab(20, "t1".into(), p[1], fake("1"));
        ws.push_tab(30, "t2".into(), p[2], fake("2"));
        ws.push_tab(40, "t3".into(), p[3], fake("3"));
        ws.active = 2; // tab 30

        // Pin tab 30: moves to index 0, active follows it to 0.
        assert!(ws.set_tab_pinned(30, true));
        assert_eq!(ws.pinned_count(), 1);
        assert_eq!(ws.tabs[0].id, 30);
        assert_eq!(ws.active, 0);

        // Pin tab 40: moves to index 1 (after tab 30).
        assert!(ws.set_tab_pinned(40, true));
        assert_eq!(ws.pinned_count(), 2);
        assert_eq!(
            ws.tabs.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![30, 40, 10, 20]
        );

        // Moving pinned tab 30 to index 3 clamps to pinned partition (index 1).
        assert!(ws.move_tab(0, 3));
        assert_eq!(
            ws.tabs.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![40, 30, 10, 20]
        );
        // Moving unpinned tab 10 (idx 2) to index 0 clamps to unpinned start (idx 2) -> no-op.
        assert!(!ws.move_tab(2, 0));
        // Moving unpinned tab 20 (idx 3) to index 0 clamps to idx 2.
        assert!(ws.move_tab(3, 0));
        assert_eq!(
            ws.tabs.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![40, 30, 20, 10]
        );

        // Unpin tab 40: moves to start of unpinned partition (index 1).
        assert!(ws.set_tab_pinned(40, false));
        assert_eq!(ws.pinned_count(), 1);
        assert_eq!(
            ws.tabs.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![30, 40, 20, 10]
        );
        ws.check().expect("valid pinned partition");
    }

    #[test]
    fn tab_groups_lifecycle_and_auto_pruning_on_tab_close() {
        let p = ids(3);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "t1".into(), p[0], fake("1"));
        ws.push_tab(2, "t2".into(), p[1], fake("2"));
        ws.push_tab(3, "t3".into(), p[2], fake("3"));

        let g1 = ws.create_tab_group("Prod".into(), 0);
        assert!(ws.assign_tab_group(1, Some(g1)));
        assert!(ws.assign_tab_group(2, Some(g1)));
        assert!(ws.rename_tab_group(g1, "Production".into()));
        assert!(ws.recolor_tab_group(g1, 3));
        assert_eq!(ws.toggle_tab_group_collapsed(g1), Some(true));
        assert_eq!(ws.tab_group(g1).unwrap().name, "Production");
        assert_eq!(ws.tab_group(g1).unwrap().color_index, 3);
        ws.check().expect("valid groups");

        // Closing one tab leaves group alive.
        ws.close_tab(0);
        assert!(ws.tab_group(g1).is_some());
        // Closing last member tab auto-prunes the group.
        ws.close_tab(0);
        assert!(ws.tab_group(g1).is_none());
        assert!(ws.tab_groups.is_empty());
        ws.check().expect("valid after auto-prune");

        // Pinning a grouped tab clears its group and prunes empty group; pinned tabs refuse grouping.
        let g2 = ws.create_tab_group("Ops".into(), 1);
        assert!(ws.assign_tab_group(3, Some(g2)));
        assert!(ws.set_tab_pinned(3, true));
        assert_eq!(ws.tabs[0].group_id, None);
        assert!(ws.tab_groups.is_empty(), "empty group pruned on pin");
        let g3 = ws.create_tab_group("Other".into(), 2);
        assert!(
            !ws.assign_tab_group(3, Some(g3)),
            "pinned tab must refuse group assignment"
        );
        ws.check().expect("valid after pin + refused group");

        // Moving the sole pane of a grouped tab into another tab (emptying the source tab via
        // detach_from_tab) also prunes its empty group.
        let p_extra = PaneId::alloc();
        ws.push_tab(4, "t4".into(), p_extra, fake("4"));
        assert!(ws.assign_tab_group(4, Some(g3)));
        assert!(ws.move_pane_to_split(p_extra, ws.tabs[0].active, Dir::Right));
        assert!(
            ws.tab_group(g3).is_none(),
            "empty group must be pruned when detach_from_tab empties a tab"
        );
        ws.check().expect("valid after move_pane_to_split prune");

        // Docking a grouped tab into another tab via dock_tab also prunes its empty group.
        let p_dock = PaneId::alloc();
        ws.push_tab(5, "t5".into(), p_dock, fake("5"));
        let g4 = ws.create_tab_group("DockMe".into(), 4);
        assert!(ws.assign_tab_group(5, Some(g4)));
        let docked = ws.dock_tab(
            5,
            ws.tabs[0].active,
            Dir::Right,
            Rect::new(0.0, 0.0, 1200.0, 800.0),
            &|_| 0.0,
        );
        assert!(matches!(docked, crate::ui::dock::Docked::Done { .. }));
        assert!(
            ws.tab_group(g4).is_none(),
            "empty group must be pruned when dock_tab removes the source tab"
        );
        ws.check().expect("valid after dock_tab prune");
    }
}
