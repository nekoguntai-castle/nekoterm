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
//! There is no split UI yet: the data model and the routing are done, the layout is always one
//! leaf in practice, and rendering shows the tab's active leaf only.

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

    pub fn first_leaf(&self) -> PaneId {
        match self {
            Layout::Leaf(l) => *l,
            Layout::Split { children, .. } => match children.first() {
                Some((c, _)) => c.first_leaf(),
                // A split with no children is never built; keep the function total.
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
                if children[i].0.remove(id) == Removed::Empty {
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

/// One entry of the tab strip.
#[derive(Clone, Debug)]
pub struct Tab {
    /// Identity for strip operations only (select, reorder, close button); never a session identity.
    pub id: u64,
    /// Shown on the strip: derived from the active pane (`Workspace::refresh_titles`).
    pub title: String,
    pub layout: Layout,
    /// The pane that has the tab's keyboard and answers "the session of this tab".
    pub active: PaneId,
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

/// The tabs, the active tab, and the map of every pane's state.
pub struct Workspace<S> {
    pub tabs: Vec<Tab>,
    /// Index of the active tab (a strip operation).
    pub active: usize,
    panes: HashMap<PaneId, S>,
}

impl<S> Default for Workspace<S> {
    fn default() -> Self {
        Workspace {
            tabs: Vec::new(),
            active: 0,
            panes: HashMap::new(),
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
            layout: Layout::Leaf(pane),
            active: pane,
        });
        self.tabs.len() - 1
    }

    /// Add a pane to an existing tab as the new last leaf of a split. Used by tests now and by
    /// the split actions later; no UI creates splits yet.
    pub fn add_pane(&mut self, tab: usize, axis: Axis, pane: PaneId, state: S) -> bool {
        let Some(t) = self.tabs.get_mut(tab) else {
            return false;
        };
        self.panes.insert(pane, state);
        let old = std::mem::replace(&mut t.layout, Layout::Leaf(pane));
        t.layout = match old {
            Layout::Split {
                axis: a,
                mut children,
            } if a == axis => {
                children.push((Layout::Leaf(pane), 1.0));
                Layout::Split { axis, children }
            }
            other => Layout::Split {
                axis,
                children: vec![(other, 1.0), (Layout::Leaf(pane), 1.0)],
            },
        };
        true
    }

    pub fn tab_index_of(&self, pane: PaneId) -> Option<usize> {
        self.tabs.iter().position(|t| t.layout.contains(pane))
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

    /// The panes of tab `tab` in layout order.
    pub fn panes_of(&self, tab: usize) -> Vec<(PaneId, &S)> {
        self.tabs
            .get(tab)
            .map(|t| {
                t.layout
                    .leaves()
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

    /// Make `id` the active pane of its tab (and return that tab's index). Does not change the
    /// active tab.
    pub fn activate_pane(&mut self, id: PaneId) -> Option<usize> {
        let i = self.tab_index_of(id)?;
        self.tabs[i].active = id;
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
        let next = self.tabs[i].layout.neighbour_of(id);
        match self.tabs[i].layout.remove(id) {
            Removed::Empty => {
                let t = self.tabs.remove(i);
                Some((
                    state,
                    TabFate::Removed {
                        tab: i,
                        tab_id: t.id,
                    },
                ))
            }
            _ => {
                let t = &mut self.tabs[i];
                if t.active == id {
                    t.active = next.unwrap_or_else(|| t.layout.first_leaf());
                }
                let active = t.active;
                Some((state, TabFate::Kept { tab: i, active }))
            }
        }
    }

    /// Close a tab by closing each of its panes (so the last one closes the tab). Returns the
    /// removed states (dropping them ends the sessions) and the pane ids that went.
    pub fn close_tab(&mut self, tab: usize) -> Vec<(PaneId, S)> {
        let Some(t) = self.tabs.get(tab) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for id in t.layout.leaves() {
            if let Some((s, _)) = self.close_pane(id) {
                out.push((id, s));
            }
        }
        out
    }
}

impl<S: PaneEntry> Workspace<S> {
    /// Each tab's strip title follows its active pane's title.
    pub fn refresh_titles(&mut self) {
        for t in &mut self.tabs {
            if let Some(s) = self.panes.get(&t.active) {
                t.title = s.pane_title().to_string();
            }
        }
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
        assert_eq!(
            l,
            split(
                Axis::Horizontal,
                vec![Layout::Leaf(p[0]), Layout::Leaf(p[1])]
            ),
            "the inner split with one child became its child"
        );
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
        ws.add_pane(0, Axis::Horizontal, p[1], fake("b"));
        ws.add_pane(0, Axis::Horizontal, p[2], fake("c"));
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
        assert!(ws.add_pane(0, Axis::Horizontal, p[1], fake("second")));
        assert_eq!(ws.tabs[0].layout.leaves(), vec![p[0], p[1]]);
        assert_eq!(ws.tab_index_of(p[1]), Some(0));

        // Notice and end events for the second pane reach only it.
        assert!(ws.deliver(p[1], |s| s.notices.push("n".into())).is_some());
        assert!(ws.deliver(p[1], |s| s.ended = Some(false)).is_some());
        assert_eq!(ws.pane(p[1]).map(|s| s.notices.len()), Some(1));
        assert_eq!(ws.pane(p[1]).map(|s| s.ended), Some(Some(false)));
        assert_eq!(ws.pane(p[0]).map(|s| s.notices.len()), Some(0));
        assert_eq!(ws.pane(p[0]).map(|s| s.ended), Some(None));

        // A title event for the second pane changes the strip only while it is the tab's active pane.
        assert!(ws.set_title(p[1], "second!".into()));
        assert_eq!(ws.pane(p[0]).map(|s| s.title.as_str()), Some("first"));
        assert_eq!(ws.tabs[0].title, "first");
        ws.activate_pane(p[1]);
        ws.refresh_titles();
        assert_eq!(ws.tabs[0].title, "second!");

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
        assert_eq!(ws.tabs[0].layout, Layout::Leaf(p[0]));
        assert!(ws.pane(p[0]).is_some_and(|s| s.ended.is_none()));
        ws.refresh_titles();
        assert_eq!(ws.tabs[0].title, "first");
    }

    #[test]
    fn closing_a_tab_closes_each_of_its_panes() {
        let p = ids(3);
        let mut ws: Workspace<Fake> = Workspace::default();
        ws.push_tab(1, "a".into(), p[0], fake("a"));
        ws.add_pane(0, Axis::Vertical, p[1], fake("b"));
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
        ws.add_pane(1, Axis::Horizontal, p[2], fake("c"));
        ws.active = 1;
        assert_eq!(ws.active_pane_id(), Some(p[1]));
        ws.activate_pane(p[2]);
        assert_eq!(ws.active_pane().map(|(i, _)| i), Some(p[2]));
        ws.active = 0;
        assert_eq!(ws.active_pane().map(|(i, _)| i), Some(p[0]));
    }
}
