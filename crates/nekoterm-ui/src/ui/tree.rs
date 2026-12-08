//! Pure tree logic for the sidebar: flattening with expansion and filtering, keyboard
//! navigation and drag-and-drop targets. No gpui types, so everything is unit tested.

use std::collections::HashSet;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeNode {
    pub key: String,
    pub is_group: bool,
    pub children: Vec<TreeNode>,
}

impl TreeNode {
    pub fn group(key: &str, children: Vec<TreeNode>) -> TreeNode {
        TreeNode {
            key: key.into(),
            is_group: true,
            children,
        }
    }
    pub fn item(key: &str) -> TreeNode {
        TreeNode {
            key: key.into(),
            is_group: false,
            children: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    Group { expanded: bool, child_count: usize },
    Item,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlatRow {
    pub key: String,
    pub depth: u16,
    pub kind: RowKind,
    pub parent: Option<String>,
}

impl FlatRow {
    pub fn is_group(&self) -> bool {
        matches!(self.kind, RowKind::Group { .. })
    }
}

/// The visible rows. With a `filter` (keys of matching items) only matching items and their
/// ancestor groups are shown, and those groups are forced open; without it, a group's
/// children show when the group is in `expanded`. Linear in the size of the tree.
pub fn flatten(
    nodes: &[TreeNode],
    expanded: &HashSet<String>,
    filter: Option<&HashSet<String>>,
) -> Vec<FlatRow> {
    let filtered = filter.is_some();
    flatten_with(nodes, filter, &|k| filtered || expanded.contains(k))
}

/// [`flatten`] with `open` saying whether a shown group is open.
fn flatten_with(
    nodes: &[TreeNode],
    filter: Option<&HashSet<String>>,
    open: &dyn Fn(&str) -> bool,
) -> Vec<FlatRow> {
    let mut out = Vec::new();
    // For a filter, find in one pass every node that is a match or has a matching descendant.
    let mut keep: HashSet<&str> = HashSet::new();
    if let Some(f) = filter {
        fn mark<'a>(n: &'a TreeNode, f: &HashSet<String>, keep: &mut HashSet<&'a str>) -> bool {
            let hit = if n.is_group {
                let mut any = false;
                for c in &n.children {
                    any |= mark(c, f, keep);
                }
                any
            } else {
                f.contains(&n.key)
            };
            if hit {
                keep.insert(&n.key);
            }
            hit
        }
        for n in nodes {
            mark(n, f, &mut keep);
        }
    }
    let filtered = filter.is_some();
    fn walk(
        nodes: &[TreeNode],
        depth: u16,
        parent: Option<&str>,
        is_open: &dyn Fn(&str) -> bool,
        filtered: bool,
        keep: &HashSet<&str>,
        out: &mut Vec<FlatRow>,
    ) {
        for n in nodes {
            if filtered && !keep.contains(n.key.as_str()) {
                continue;
            }
            if n.is_group {
                let open = is_open(&n.key);
                let child_count = if filtered {
                    n.children
                        .iter()
                        .filter(|c| keep.contains(c.key.as_str()))
                        .count()
                } else {
                    n.children.len()
                };
                out.push(FlatRow {
                    key: n.key.clone(),
                    depth,
                    kind: RowKind::Group {
                        expanded: open,
                        child_count,
                    },
                    parent: parent.map(str::to_string),
                });
                if open {
                    walk(
                        &n.children,
                        depth + 1,
                        Some(&n.key),
                        is_open,
                        filtered,
                        keep,
                        out,
                    );
                }
            } else {
                out.push(FlatRow {
                    key: n.key.clone(),
                    depth,
                    kind: RowKind::Item,
                    parent: parent.map(str::to_string),
                });
            }
        }
    }
    walk(nodes, 0, None, open, filtered, &keep, &mut out);
    out
}

/// How a folder row is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Open {
    Closed,
    /// In the user's own expansion (the saved one), or chosen by the user during the filter.
    ByUser,
    /// Open only because a filter matched inside it: a view state of the filter.
    ForcedByFilter,
}

impl Open {
    pub fn is_open(self) -> bool {
        self != Open::Closed
    }
}

/// The folders' expansion. `user` is the user's own set, the one that is saved. While a filter
/// is on, the folders on the way to a match are open as a view state of that filter, apart from
/// `user`; a folder the user opens or closes during the filter shows (and saves) that choice.
#[derive(Clone, Debug, Default)]
pub struct Expansion {
    user: HashSet<String>,
    /// The folders the user opened or closed while the current filter is on.
    chosen_in_filter: HashSet<String>,
    /// The filter the rows were last built with (`None`: no filter).
    filter_id: Option<String>,
}

impl Expansion {
    /// The user's own expansion: what is saved.
    pub fn user(&self) -> &HashSet<String> {
        &self.user
    }

    /// Replace the user's own expansion (loaded from the settings).
    pub fn set_user(&mut self, user: HashSet<String>) {
        self.user = user;
    }

    /// How folder `key` is open in the rows last built (for a filtered tree: a folder the
    /// filter shows).
    pub fn open(&self, key: &str) -> Open {
        if self.user.contains(key) {
            Open::ByUser
        } else if self.filter_id.is_some() && !self.chosen_in_filter.contains(key) {
            Open::ForcedByFilter
        } else {
            Open::Closed
        }
    }

    /// The user opens or closes folder `key`. During a filter the choice also overrides the
    /// filter's forced opening until the filter ends. True when the user's own (saved)
    /// expansion changed.
    pub fn set(&mut self, key: &str, open: bool) -> bool {
        let changed = if open {
            self.user.insert(key.to_string())
        } else {
            self.user.remove(key)
        };
        if self.filter_id.is_some() {
            self.chosen_in_filter.insert(key.to_string());
        }
        changed
    }

    /// The user toggles folder `key` as it is shown; see [`Expansion::set`].
    pub fn toggle(&mut self, key: &str) -> bool {
        let open = self.open(key).is_open();
        self.set(key, !open)
    }

    /// The visible rows (see [`flatten`]) for `filter`: what the filter is (`id`, e.g. the
    /// search text and the other filters) and its matches. Without a filter, or with a
    /// different one, the choices made during the last one are dropped.
    pub fn rows(
        &mut self,
        nodes: &[TreeNode],
        filter: Option<(&str, &HashSet<String>)>,
    ) -> Vec<FlatRow> {
        let (id, filter) = match filter {
            Some((id, f)) => (Some(id), Some(f)),
            None => (None, None),
        };
        if self.filter_id.as_deref() != id {
            self.chosen_in_filter.clear();
            self.filter_id = id.map(str::to_string);
        }
        flatten_with(nodes, filter, &|k| self.open(k).is_open())
    }
}

pub fn visible_index_of(rows: &[FlatRow], key: &str) -> Option<usize> {
    rows.iter().position(|r| r.key == key)
}

/// What a key press asks of the tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TreeAction {
    None,
    Select(usize),
    Expand(String),
    Collapse(String),
    Toggle(String),
    Activate(String),
}

pub fn tree_key(rows: &[FlatRow], selected: Option<usize>, key: &str) -> TreeAction {
    if rows.is_empty() {
        return TreeAction::None;
    }
    let last = rows.len() - 1;
    let sel = selected.filter(|i| *i <= last);
    match key {
        "down" => TreeAction::Select(sel.map_or(0, |i| (i + 1).min(last))),
        "up" => TreeAction::Select(sel.map_or(last, |i| i.saturating_sub(1))),
        "home" => TreeAction::Select(0),
        "end" => TreeAction::Select(last),
        "pagedown" => TreeAction::Select(sel.map_or(0, |i| (i + 10).min(last))),
        "pageup" => TreeAction::Select(sel.map_or(0, |i| i.saturating_sub(10))),
        _ => {
            let Some(i) = sel else {
                return TreeAction::None;
            };
            let r = &rows[i];
            match key {
                "right" => match r.kind {
                    RowKind::Group {
                        expanded: false,
                        child_count,
                    } if child_count > 0 => TreeAction::Expand(r.key.clone()),
                    RowKind::Group {
                        expanded: true,
                        child_count,
                    } if child_count > 0 => TreeAction::Select(i + 1),
                    _ => TreeAction::None,
                },
                "left" => match r.kind {
                    RowKind::Group { expanded: true, .. } => TreeAction::Collapse(r.key.clone()),
                    _ => match &r.parent {
                        Some(p) => {
                            visible_index_of(rows, p).map_or(TreeAction::None, TreeAction::Select)
                        }
                        None => TreeAction::None,
                    },
                },
                "enter" => TreeAction::Activate(r.key.clone()),
                "space" | "*" | " " => {
                    if r.is_group() {
                        TreeAction::Toggle(r.key.clone())
                    } else {
                        TreeAction::Activate(r.key.clone())
                    }
                }
                _ => TreeAction::None,
            }
        }
    }
}

/// Where a dragged row would land.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DropTarget {
    pub parent: Option<String>,
    /// Insert before this sibling; `None` appends to `parent`.
    pub before: Option<String>,
}

/// Is `rows[idx]` the row with key `ancestor` or below it? (Parents precede their children.)
fn within(rows: &[FlatRow], idx: usize, ancestor: &str) -> bool {
    let mut cur = idx;
    loop {
        if rows[cur].key == ancestor {
            return true;
        }
        let Some(p) = rows[cur].parent.as_deref() else {
            return false;
        };
        match rows[..cur].iter().rposition(|r| r.key == p) {
            Some(i) => cur = i,
            None => return false,
        }
    }
}

/// The sibling after the subtree of `rows[idx]`, as a `before` key.
fn next_sibling_key(rows: &[FlatRow], idx: usize) -> Option<String> {
    let d = rows[idx].depth;
    for r in &rows[idx + 1..] {
        if r.depth < d {
            return None;
        }
        if r.depth == d {
            return Some(r.key.clone());
        }
    }
    None
}

/// Drop target for a pointer over `rows[over]` at `y_fraction` (0 top .. 1 bottom) of the row.
/// Upper quarter: before; lower quarter: after; middle of a group: inside (append); middle of
/// an item: before or after by half. A group cannot go into itself or its descendants.
pub fn drop_target(
    rows: &[FlatRow],
    over: usize,
    y_fraction: f32,
    dragged: &str,
) -> Option<DropTarget> {
    let r = rows.get(over)?;
    if within(rows, over, dragged) {
        return None;
    }
    let y = y_fraction.clamp(0.0, 1.0);
    let target = if y < 0.25 || (!r.is_group() && y < 0.5) {
        DropTarget {
            parent: r.parent.clone(),
            before: Some(r.key.clone()),
        }
    } else if y > 0.75 || !r.is_group() {
        DropTarget {
            parent: r.parent.clone(),
            before: next_sibling_key(rows, over),
        }
    } else {
        DropTarget {
            parent: Some(r.key.clone()),
            before: None,
        }
    };
    if target.before.as_deref() == Some(dragged) {
        return None;
    }
    Some(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<TreeNode> {
        vec![
            TreeNode::group(
                "g1",
                vec![
                    TreeNode::group("g1a", vec![TreeNode::item("b1"), TreeNode::item("b2")]),
                    TreeNode::item("b3"),
                ],
            ),
            TreeNode::group("g2", vec![]),
            TreeNode::item("b4"),
        ]
    }

    fn set(keys: &[&str]) -> HashSet<String> {
        keys.iter().map(|s| s.to_string()).collect()
    }

    fn keys(rows: &[FlatRow]) -> Vec<&str> {
        rows.iter().map(|r| r.key.as_str()).collect()
    }

    #[test]
    fn collapsed_shows_only_the_top_level() {
        let rows = flatten(&sample(), &set(&[]), None);
        assert_eq!(keys(&rows), ["g1", "g2", "b4"]);
        assert_eq!(
            rows[0].kind,
            RowKind::Group {
                expanded: false,
                child_count: 2
            }
        );
        assert_eq!(
            rows[1].kind,
            RowKind::Group {
                expanded: false,
                child_count: 0
            }
        );
    }

    #[test]
    fn expansion_is_per_group_and_depths_are_right() {
        let rows = flatten(&sample(), &set(&["g1", "g1a"]), None);
        assert_eq!(keys(&rows), ["g1", "g1a", "b1", "b2", "b3", "g2", "b4"]);
        let depths: Vec<u16> = rows.iter().map(|r| r.depth).collect();
        assert_eq!(depths, [0, 1, 2, 2, 1, 0, 0]);
        assert_eq!(rows[2].parent.as_deref(), Some("g1a"));
        assert_eq!(
            keys(&flatten(&sample(), &set(&["g1a"]), None)),
            ["g1", "g2", "b4"]
        );
    }

    #[test]
    fn filter_forces_ancestors_open_and_hides_the_rest() {
        let rows = flatten(&sample(), &set(&[]), Some(&set(&["b2"])));
        assert_eq!(keys(&rows), ["g1", "g1a", "b2"]);
        assert_eq!(
            rows[0].kind,
            RowKind::Group {
                expanded: true,
                child_count: 1
            }
        );
        assert!(flatten(&sample(), &set(&[]), Some(&set(&[]))).is_empty());
        let two = flatten(&sample(), &set(&[]), Some(&set(&["b3", "b4"])));
        assert_eq!(keys(&two), ["g1", "b3", "b4"]);
    }

    fn open_of(rows: &[FlatRow], key: &str) -> Option<bool> {
        rows.iter()
            .find(|r| r.key == key)
            .and_then(|r| match r.kind {
                RowKind::Group { expanded, .. } => Some(expanded),
                RowKind::Item => None,
            })
    }

    #[test]
    fn search_forced_folders_are_not_the_users_expansion() {
        let mut e = Expansion::default();
        let rows = e.rows(&sample(), Some(("q", &set(&["b2"]))));
        assert_eq!(keys(&rows), ["g1", "g1a", "b2"]);
        assert_eq!(e.open("g1"), Open::ForcedByFilter);
        assert!(e.user().is_empty(), "forced folders are not saved");
        let rows = e.rows(&sample(), None);
        assert_eq!(keys(&rows), ["g1", "g2", "b4"], "back to the user's own");
        assert_eq!(e.open("g1"), Open::Closed);
    }

    #[test]
    fn toggling_a_search_forced_folder_collapses_it_visibly() {
        let mut e = Expansion::default();
        let f = set(&["b2"]);
        e.rows(&sample(), Some(("q", &f)));
        e.toggle("g1");
        let rows = e.rows(&sample(), Some(("q", &f)));
        assert_eq!(keys(&rows), ["g1"], "the click shows");
        assert_eq!(open_of(&rows, "g1"), Some(false));
        assert_eq!(e.open("g1"), Open::Closed);
        assert!(
            e.user().is_empty(),
            "closing a folder the user never opened saves nothing"
        );
        e.toggle("g1");
        let rows = e.rows(&sample(), Some(("q", &f)));
        assert_eq!(keys(&rows), ["g1", "g1a", "b2"]);
        assert_eq!(e.open("g1"), Open::ByUser);
        assert_eq!(e.user(), &set(&["g1"]), "opening one is the user's choice");
    }

    #[test]
    fn a_choice_made_during_a_search_survives_clearing_it() {
        let mut e = Expansion::default();
        e.set_user(set(&["g1", "g1a"]));
        let f = set(&["b2"]);
        e.rows(&sample(), Some(("q", &f)));
        // Collapse g1a with the keyboard (left), which acts on what is shown.
        e.set("g1a", false);
        let rows = e.rows(&sample(), Some(("q", &f)));
        assert_eq!(keys(&rows), ["g1", "g1a"]);
        assert_eq!(e.user(), &set(&["g1"]));
        let rows = e.rows(&sample(), None);
        assert_eq!(keys(&rows), ["g1", "g1a", "b3", "g2", "b4"]);
        assert_eq!(open_of(&rows, "g1a"), Some(false), "the choice is kept");
        assert_eq!(
            open_of(&rows, "g1"),
            Some(true),
            "untouched: the user's own"
        );
    }

    #[test]
    fn a_new_search_forces_folders_open_again() {
        let mut e = Expansion::default();
        let f = set(&["b2"]);
        e.rows(&sample(), Some(("q", &f)));
        e.toggle("g1a");
        assert_eq!(keys(&e.rows(&sample(), Some(("q", &f)))), ["g1", "g1a"]);
        e.rows(&sample(), None);
        assert_eq!(
            keys(&e.rows(&sample(), Some(("q", &f)))),
            ["g1", "g1a", "b2"]
        );
        assert_eq!(e.open("g1a"), Open::ForcedByFilter);
        assert!(e.user().is_empty());
    }

    #[test]
    fn changing_the_filter_drops_choices_made_under_the_old_one() {
        let mut e = Expansion::default();
        let f = set(&["b2"]);
        e.rows(&sample(), Some(("web", &f)));
        e.toggle("g1a");
        assert_eq!(keys(&e.rows(&sample(), Some(("web", &f)))), ["g1", "g1a"]);
        // The query is edited in place: no pass through an empty search.
        let rows = e.rows(&sample(), Some(("db", &f)));
        assert_eq!(
            keys(&rows),
            ["g1", "g1a", "b2"],
            "a new search shows its matches"
        );
        assert_eq!(e.open("g1a"), Open::ForcedByFilter);
    }

    #[test]
    fn set_reports_whether_the_saved_expansion_changed() {
        let mut e = Expansion::default();
        let f = set(&["b2"]);
        e.rows(&sample(), Some(("q", &f)));
        assert!(
            !e.toggle("g1"),
            "closing a forced folder changes nothing saved"
        );
        assert!(e.toggle("g1"), "opening it is the user's choice");
        assert!(!e.set("g1", true), "already open");
        e.rows(&sample(), None);
        assert!(!e.set("g2", false), "already closed");
        assert!(e.set("g2", true));
        assert_eq!(e.user(), &set(&["g1", "g2"]));
    }

    #[test]
    fn five_thousand_rows_in_two_hundred_groups() {
        let nodes: Vec<TreeNode> = (0..200)
            .map(|g| {
                TreeNode::group(
                    &format!("g{g}"),
                    (0..25)
                        .map(|i| TreeNode::item(&format!("b{g}-{i}")))
                        .collect(),
                )
            })
            .collect();
        let all: HashSet<String> = nodes.iter().map(|n| n.key.clone()).collect();
        let t = std::time::Instant::now();
        let rows = flatten(&nodes, &all, None);
        assert_eq!(rows.len(), 200 + 5000);
        assert_eq!(flatten(&nodes, &set(&[]), None).len(), 200);
        let f = flatten(&nodes, &set(&[]), Some(&set(&["b7-3", "b199-24"])));
        assert_eq!(keys(&f), ["g7", "b7-3", "g199", "b199-24"]);
        assert!(
            t.elapsed().as_millis() < 1000,
            "flatten must be linear, took {:?}",
            t.elapsed()
        );
    }

    #[test]
    fn keyboard_navigation() {
        let rows = flatten(&sample(), &set(&["g1"]), None); // g1, g1a, b3, g2, b4
        assert_eq!(keys(&rows), ["g1", "g1a", "b3", "g2", "b4"]);
        assert_eq!(tree_key(&rows, None, "down"), TreeAction::Select(0));
        assert_eq!(tree_key(&rows, Some(4), "down"), TreeAction::Select(4));
        assert_eq!(tree_key(&rows, Some(0), "up"), TreeAction::Select(0));
        assert_eq!(tree_key(&rows, Some(2), "home"), TreeAction::Select(0));
        assert_eq!(tree_key(&rows, Some(0), "end"), TreeAction::Select(4));
        assert_eq!(
            tree_key(&rows, Some(1), "right"),
            TreeAction::Expand("g1a".into())
        );
        assert_eq!(tree_key(&rows, Some(0), "right"), TreeAction::Select(1));
        assert_eq!(tree_key(&rows, Some(2), "right"), TreeAction::None);
        assert_eq!(
            tree_key(&rows, Some(3), "right"),
            TreeAction::None,
            "empty group has nothing to open"
        );
        assert_eq!(
            tree_key(&rows, Some(0), "left"),
            TreeAction::Collapse("g1".into())
        );
        assert_eq!(tree_key(&rows, Some(2), "left"), TreeAction::Select(0));
        assert_eq!(tree_key(&rows, Some(4), "left"), TreeAction::None);
        assert_eq!(
            tree_key(&rows, Some(2), "enter"),
            TreeAction::Activate("b3".into())
        );
        assert_eq!(
            tree_key(&rows, Some(0), "space"),
            TreeAction::Toggle("g1".into())
        );
        assert_eq!(
            tree_key(&rows, Some(0), "*"),
            TreeAction::Toggle("g1".into())
        );
        assert_eq!(tree_key(&[], None, "down"), TreeAction::None);
    }

    #[test]
    fn drop_before_after_and_inside() {
        let rows = flatten(&sample(), &set(&["g1", "g1a"]), None); // g1 g1a b1 b2 b3 g2 b4
        assert_eq!(
            drop_target(&rows, 4, 0.1, "b4"),
            Some(DropTarget {
                parent: Some("g1".into()),
                before: Some("b3".into())
            })
        );
        // Lower half of b3 (an item): after it, i.e. the end of g1.
        assert_eq!(
            drop_target(&rows, 4, 0.9, "b4"),
            Some(DropTarget {
                parent: Some("g1".into()),
                before: None
            })
        );
        // Middle of group g2: inside, appended.
        assert_eq!(
            drop_target(&rows, 5, 0.5, "b4"),
            Some(DropTarget {
                parent: Some("g2".into()),
                before: None
            })
        );
        // Lower quarter of the expanded group g1: before its next top-level sibling g2.
        assert_eq!(
            drop_target(&rows, 0, 0.9, "b4"),
            Some(DropTarget {
                parent: None,
                before: Some("g2".into())
            })
        );
        // Middle of an item splits by half.
        assert_eq!(
            drop_target(&rows, 6, 0.4, "b1").map(|t| t.before),
            Some(Some("b4".into()))
        );
        assert_eq!(
            drop_target(&rows, 6, 0.6, "b1").map(|t| t.before),
            Some(None)
        );
    }

    #[test]
    fn a_group_cannot_move_into_itself_or_below_itself() {
        let rows = flatten(&sample(), &set(&["g1", "g1a"]), None);
        assert_eq!(drop_target(&rows, 0, 0.5, "g1"), None, "onto itself");
        assert_eq!(drop_target(&rows, 1, 0.5, "g1"), None, "into a child group");
        assert_eq!(
            drop_target(&rows, 2, 0.1, "g1"),
            None,
            "between its grandchildren"
        );
        assert_eq!(drop_target(&rows, 1, 0.5, "g1a"), None);
        assert!(drop_target(&rows, 5, 0.5, "g1").is_some());
        // Dropping right before itself is a no-op and reports nothing.
        assert_eq!(drop_target(&rows, 6, 0.1, "b4"), None);
        assert_eq!(drop_target(&rows, 99, 0.5, "b4"), None);
    }
}
