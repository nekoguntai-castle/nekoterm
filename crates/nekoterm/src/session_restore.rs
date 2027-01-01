//! Opt-in "Restore last session on start" (`session-restore.json`, Decision D3).
//!
//! Privacy & safety rules:
//! * Private tabs/panes, Files (SFTP) panes, and "What's new" tabs are NEVER written.
//! * Passwords, secrets, and live terminal scrollback are NEVER written.
//! * Titles come only from the bookmark label, sanitized destination, or user-given tab name —
//!   never from untrusted live terminal titles (OSC 0/2).
//! * Restored local shell panes start fresh in their validated CWD; remote panes return as
//!   "Reconnect" placeholders (`NoticeView`) so NekoTerm never opens surprise connections or
//!   password prompts at launch.
//! * Files are written atomically with owner-only permissions (`private_file` + `restrict_file`)
//!   and read with strict size, tab, depth, and pane bounds; corrupt or oversized files are
//!   ignored cleanly without breaking startup.

use crate::layouts_ui::StartupRestoreMode;
use crate::main_bounds::MainWindowBounds;
use crate::pane_origin::RestoreTarget;
use crate::ui::panes::{Axis, Layout, PaneId};
use crate::update::restore::{TabKind, TabRecord};
use nekoterm_core::update::text;
use nekoterm_store::layouts::{LayoutAxis, SavedLayout, is_safe_local_cwd};
use nekoterm_store::util::{
    has_control_chars, is_unsafe_id_char, strip_password_from_userinfo, valid_id,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

pub const FILE: &str = "session-restore.json";
pub const FORMAT: u32 = 1;
pub const MAX_TABS: usize = 30;
/// Most windows a snapshot restores.
pub const MAX_WINDOWS: usize = 8;
pub const MAX_PANES_PER_TAB: usize = 32;
pub const MAX_DEPTH: usize = 12;
pub const MAX_FILE_BYTES: u64 = 512 * 1024;
const TITLE_MAX: usize = 120;
const QUICK_MAX: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RestoredPaneKind {
    Local {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
    },
    Bookmark {
        id: String,
        #[serde(default)]
        label: String,
    },
    Quick {
        text: String,
        #[serde(default)]
        label: String,
    },
    /// A container shell, discovered host or listed shell, as structured names and ids. It comes
    /// back as a placeholder whose Reconnect rebuilds it through the usual validators.
    Target {
        target: RestoreTarget,
        #[serde(default)]
        label: String,
    },
    /// A pane type this build does not know (a file from a newer build): that pane is left out
    /// instead of the whole file being ignored.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestoredChild {
    pub node: RestoredNode,
    pub ratio: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "node", rename_all = "snake_case")]
pub enum RestoredNode {
    Leaf(RestoredPaneKind),
    Split {
        axis: LayoutAxis,
        children: Vec<RestoredChild>,
    },
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Persisted lightweight tab group metadata for a restored tab (backward-compatible `FORMAT = 1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoredTabGroup {
    pub name: String,
    #[serde(default)]
    pub color_index: usize,
    #[serde(default, skip_serializing_if = "is_false")]
    pub collapsed: bool,
}

fn clean_restored_group(raw: Option<RestoredTabGroup>) -> Option<RestoredTabGroup> {
    let g = raw?;
    let name =
        crate::tab_label::clean_name(&g.name).filter(|n| !n.chars().any(is_unsafe_id_char))?;
    Some(RestoredTabGroup {
        name,
        color_index: g.color_index % crate::ui::panes::TAB_GROUP_COLOR_COUNT,
        collapsed: g.collapsed,
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestoredTab {
    #[serde(default)]
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub tree: RestoredNode,
    /// The tab names panes of this tab remember from tabs docked into them (split that pane out
    /// and the name comes back), by the pane's place among the tree's leaves.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub docked_names: Vec<DockedName>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<RestoredTabGroup>,
}

/// A name a pane remembers from a tab docked into it: the pane is the `leaf`th leaf of the tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DockedName {
    pub leaf: usize,
    pub name: String,
}

/// Which leaves of a tree `normalize_and_clean_node` kept: `seen` leaves were looked at, in
/// order, and `kept` holds the number (among those seen) of each leaf that stayed.
#[derive(Default)]
struct LeafLog {
    seen: usize,
    kept: Vec<usize>,
}

fn leaf_count(node: &RestoredNode) -> usize {
    match node {
        RestoredNode::Leaf(_) => 1,
        RestoredNode::Split { children, .. } => children.iter().map(|c| leaf_count(&c.node)).sum(),
    }
}

/// `names` (leaf numbers before cleaning) as leaf numbers of the cleaned tree: a name whose leaf
/// was dropped is dropped, a name cleans like a tab's name does, and a leaf keeps one name.
fn remap_docked_names(names: &[DockedName], log: &LeafLog) -> Vec<DockedName> {
    let mut out: Vec<DockedName> = Vec::new();
    for n in names {
        let Some(leaf) = log.kept.iter().position(|k| *k == n.leaf) else {
            continue;
        };
        let Some(name) =
            crate::tab_label::clean_name(&n.name).filter(|n| !n.chars().any(is_unsafe_id_char))
        else {
            continue;
        };
        if out.iter().all(|o| o.leaf != leaf) {
            out.push(DockedName { leaf, name });
        }
    }
    out.sort_by_key(|n| n.leaf);
    out
}

/// One window's tabs in a snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionWindow {
    #[serde(default)]
    pub active: usize,
    pub tabs: Vec<RestoredTab>,
    /// Where this window was, in the stored form of [`MainWindowBounds`] (finding J1: each
    /// window's place is its own, kept with its tabs; the app-wide `ui.main_window_bounds` is
    /// only where a brand-new first window opens). Absent in snapshots written before it was
    /// kept and for a window whose place was never known: it then opens as a new window does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<String>,
}

impl SessionWindow {
    /// Where the window was, when the snapshot holds a valid place.
    pub fn place(&self) -> Option<MainWindowBounds> {
        self.bounds.as_deref().and_then(MainWindowBounds::parse)
    }
}

/// `session-restore.json`. The first window is stored in `active` / `tabs` (the original
/// one-window layout, so older builds and older files still read as one window); any further
/// windows follow in `more_windows`, which is absent when there is only one window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub format: u32,
    #[serde(default)]
    pub active: usize,
    pub tabs: Vec<RestoredTab>,
    /// The first window's place ([`SessionWindow::bounds`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub more_windows: Vec<SessionWindow>,
    /// Tabs `build_windows` could not keep: over `MAX_TABS` in a window. Written, so the next
    /// start can say so instead of opening fewer tabs without a word.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub dropped_tabs: usize,
    /// Tabs of windows past `MAX_WINDOWS` that `build_windows` could not keep (written, as above).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub dropped_window_tabs: usize,
    /// What reading the file left out (never written; filled by [`parse`]).
    #[serde(skip)]
    pub left_out: LeftOut,
}

/// Tabs a read of the saved session did not bring back, by reason, so the restore can say so
/// instead of opening fewer tabs without a word.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LeftOut {
    /// Tabs whose panes could not be read (or were all unusable).
    pub unreadable: usize,
    /// Tabs past the per-window limit of [`MAX_TABS`].
    pub over_tab_limit: usize,
    /// Tabs of windows past the limit of [`MAX_WINDOWS`].
    pub over_window_limit: usize,
    /// The titles of the first [`MAX_LEFT_OUT_TITLES`] tabs left out, so the notice can name them
    /// (a count that only an older write recorded has no title).
    pub titles: Vec<String>,
}

/// How many left-out tab titles a restore notice lists; the rest reads "and N more".
pub const MAX_LEFT_OUT_TITLES: usize = 10;

/// The text a restore notice names a left-out tab by: the name the user gave it, else its title.
pub fn left_out_title(name: Option<&str>, title: &str) -> String {
    // The notice puts each title in double quotes: a quote inside one would end it early.
    let shown = name
        .filter(|n| !n.trim().is_empty())
        .unwrap_or(title)
        .replace('"', "'");
    let shown = shown.trim();
    if shown.is_empty() {
        "(untitled)".to_string()
    } else {
        shown.to_string()
    }
}

/// Add a left-out tab to the named ones, while there is room in the list.
pub(crate) fn note_left_out(titles: &mut Vec<String>, name: Option<&str>, title: &str) {
    if titles.len() < MAX_LEFT_OUT_TITLES {
        // Read from a file: cleaned the way a title is, whoever wrote it.
        let name = name.and_then(crate::tab_label::clean_name);
        titles.push(left_out_title(
            name.as_deref(),
            &text::title(title, TITLE_MAX),
        ));
    }
}

/// The sentence that names the tabs left out (None when no title is known). `total` is every tab
/// left out, so what the list does not reach reads "and N more".
pub fn left_out_titles_clause(titles: &[String], total: usize) -> Option<String> {
    if titles.is_empty() {
        return None;
    }
    let named = titles
        .iter()
        .map(|t| format!("\"{t}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let more = total.saturating_sub(titles.len());
    Some(if more == 0 {
        format!("Left out: {named}.")
    } else {
        format!("Left out: {named} and {more} more.")
    })
}

impl LeftOut {
    pub fn total(&self) -> usize {
        self.unreadable
            .saturating_add(self.over_tab_limit)
            .saturating_add(self.over_window_limit)
    }

    /// The one line the restore shows, or None when nothing was left out.
    pub fn message(&self) -> Option<String> {
        if self.total() == 0 {
            return None;
        }
        let mut why = Vec::new();
        if self.unreadable > 0 {
            why.push(format!("{} could not be read", self.unreadable));
        }
        if self.over_tab_limit > 0 {
            why.push(format!(
                "{} over the limit of {MAX_TABS} tabs per window",
                self.over_tab_limit
            ));
        }
        if self.over_window_limit > 0 {
            why.push(format!(
                "{} in windows over the limit of {MAX_WINDOWS}",
                self.over_window_limit
            ));
        }
        let n = self.total();
        let mut line = format!(
            "{n} {} from the last session {} not restored: {}.",
            if n == 1 { "tab" } else { "tabs" },
            if n == 1 { "was" } else { "were" },
            why.join("; ")
        );
        if let Some(named) = left_out_titles_clause(&self.titles, n) {
            line.push(' ');
            line.push_str(&named);
        }
        Some(line)
    }
}

/// What a live pane supplies for session snapshot capture.
#[derive(Debug, Clone)]
pub enum SessionLeafSource {
    Private,
    Files,
    WhatsNew,
    Local {
        cwd: Option<String>,
    },
    Bookmark {
        id: String,
        label: String,
    },
    Quick {
        text: String,
        label: String,
    },
    Target {
        target: RestoreTarget,
        label: String,
    },
    Reconnect(TabRecord),
}

fn clean_cwd(cwd: Option<String>) -> Option<String> {
    let s = cwd?;
    let t = s.trim();
    if !is_safe_local_cwd(t) {
        return None;
    }
    Some(t.to_string())
}

fn clean_quick_text(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty()
        || t.chars().count() > QUICK_MAX
        || has_control_chars(t)
        || strip_password_from_userinfo(t) != t
    {
        return None;
    }
    Some(t.to_string())
}

fn clean_pane_kind(kind: RestoredPaneKind) -> Option<RestoredPaneKind> {
    match kind {
        RestoredPaneKind::Local { cwd } => Some(RestoredPaneKind::Local {
            cwd: clean_cwd(cwd),
        }),
        RestoredPaneKind::Bookmark { id, label } => {
            if !valid_id(&id) {
                return None;
            }
            Some(RestoredPaneKind::Bookmark {
                id,
                label: text::title(&label, TITLE_MAX),
            })
        }
        RestoredPaneKind::Unknown => None,
        RestoredPaneKind::Quick { text: q, label } => {
            let text = clean_quick_text(&q)?;
            Some(RestoredPaneKind::Quick {
                text,
                label: text::title(&label, TITLE_MAX),
            })
        }
        RestoredPaneKind::Target { target, label } => {
            // A shell-list tab's directory is cleaned like a plain shell's (and checked again
            // against the disk when it is used).
            let target = match target {
                RestoreTarget::ShellProfile { id, cwd } => RestoreTarget::ShellProfile {
                    id,
                    cwd: clean_cwd(cwd),
                },
                other => other,
            };
            Some(RestoredPaneKind::Target {
                target,
                label: text::title(&label, TITLE_MAX),
            })
        }
    }
}

fn normalize_and_clean_node(
    node: RestoredNode,
    depth: usize,
    count: &mut usize,
    log: &mut LeafLog,
) -> Option<RestoredNode> {
    if depth > MAX_DEPTH {
        log.seen += leaf_count(&node);
        return None;
    }
    match node {
        RestoredNode::Leaf(kind) => {
            let number = log.seen;
            log.seen += 1;
            if *count >= MAX_PANES_PER_TAB {
                return None;
            }
            let cleaned = clean_pane_kind(kind)?;
            *count += 1;
            log.kept.push(number);
            Some(RestoredNode::Leaf(cleaned))
        }
        RestoredNode::Split { axis, children } => {
            let mut flat = Vec::with_capacity(children.len());
            for c in children {
                let ratio = if c.ratio.is_finite() && c.ratio > 0.0 {
                    c.ratio
                } else {
                    0.01
                };
                let Some(child_node) = normalize_and_clean_node(c.node, depth + 1, count, log)
                else {
                    continue;
                };
                match child_node {
                    RestoredNode::Split {
                        axis: ca,
                        children: inner,
                    } if ca == axis && !inner.is_empty() => {
                        let total: f32 = inner.iter().map(|ic| ic.ratio).sum();
                        for ic in inner {
                            flat.push(RestoredChild {
                                node: ic.node,
                                ratio: if total > 0.0 {
                                    ratio * ic.ratio / total
                                } else {
                                    ratio
                                },
                            });
                        }
                    }
                    other => flat.push(RestoredChild { node: other, ratio }),
                }
            }
            if flat.is_empty() {
                return None;
            }
            let sum: f32 = flat.iter().map(|c| c.ratio).sum();
            if sum.is_finite() && sum > 0.0 {
                for c in flat.iter_mut() {
                    c.ratio /= sum;
                }
            }
            if flat.len() == 1 {
                Some(flat.remove(0).node)
            } else {
                Some(RestoredNode::Split {
                    axis,
                    children: flat,
                })
            }
        }
    }
}

fn first_kept_pane_title(node: &RestoredNode) -> String {
    match node {
        RestoredNode::Leaf(kind) => match kind {
            RestoredPaneKind::Local { .. } => "Local".to_string(),
            RestoredPaneKind::Bookmark { label, .. } => {
                if label.trim().is_empty() {
                    "Saved connection".to_string()
                } else {
                    label.clone()
                }
            }
            RestoredPaneKind::Unknown => "Local".to_string(),
            RestoredPaneKind::Quick { label, text } => {
                if !label.trim().is_empty() {
                    label.clone()
                } else if !text.trim().is_empty() {
                    text.clone()
                } else {
                    "Quick connect".to_string()
                }
            }
            RestoredPaneKind::Target { label, .. } => {
                if label.trim().is_empty() {
                    "Restored session".to_string()
                } else {
                    label.clone()
                }
            }
        },
        RestoredNode::Split { children, .. } => children
            .first()
            .map(|c| first_kept_pane_title(&c.node))
            .unwrap_or_else(|| "Local".to_string()),
    }
}

/// Capture one live tab into a `RestoredTab`, returning `None` if every pane in the tab is
/// private, a Files pane, or a What's new notice.
#[cfg_attr(not(test), allow(dead_code))]
pub fn capture_tab(
    layout: &Layout,
    tab_title: &str,
    tab_name: Option<&str>,
    docked: &[(PaneId, String)],
    source_of: &dyn Fn(PaneId) -> SessionLeafSource,
) -> Option<RestoredTab> {
    capture_tab_with_meta(layout, tab_title, tab_name, docked, false, None, source_of)
}

/// Like [`capture_tab`], also carrying pinned state and optional tab group metadata (scrubbing
/// group metadata whenever any pane in the tab was Private).
pub fn capture_tab_with_meta(
    layout: &Layout,
    tab_title: &str,
    tab_name: Option<&str>,
    docked: &[(PaneId, String)],
    pinned: bool,
    group: Option<RestoredTabGroup>,
    source_of: &dyn Fn(PaneId) -> SessionLeafSource,
) -> Option<RestoredTab> {
    fn walk(
        layout: &Layout,
        source_of: &dyn Fn(PaneId) -> SessionLeafSource,
        saw_private: &mut bool,
        kept_ids: &mut Vec<PaneId>,
    ) -> Option<RestoredNode> {
        match layout {
            Layout::Leaf(id) => {
                let node = match source_of(*id) {
                    SessionLeafSource::Private => {
                        *saw_private = true;
                        None
                    }
                    SessionLeafSource::Files | SessionLeafSource::WhatsNew => None,
                    SessionLeafSource::Local { cwd } => {
                        Some(RestoredNode::Leaf(RestoredPaneKind::Local {
                            cwd: clean_cwd(cwd),
                        }))
                    }
                    SessionLeafSource::Bookmark { id, label } => valid_id(&id).then(|| {
                        RestoredNode::Leaf(RestoredPaneKind::Bookmark {
                            id,
                            label: text::title(&label, TITLE_MAX),
                        })
                    }),
                    SessionLeafSource::Quick { text: q, label } => {
                        clean_quick_text(&q).map(|text| {
                            RestoredNode::Leaf(RestoredPaneKind::Quick {
                                text,
                                label: text::title(&label, TITLE_MAX),
                            })
                        })
                    }
                    SessionLeafSource::Target { target, label } => {
                        Some(RestoredNode::Leaf(RestoredPaneKind::Target {
                            target,
                            label: text::title(&label, TITLE_MAX),
                        }))
                    }
                    SessionLeafSource::Reconnect(rec) => match rec.kind {
                        TabKind::Local => {
                            Some(RestoredNode::Leaf(RestoredPaneKind::Local { cwd: None }))
                        }
                        TabKind::Bookmark { id } => valid_id(&id).then(|| {
                            RestoredNode::Leaf(RestoredPaneKind::Bookmark {
                                id,
                                label: text::title(&rec.title, TITLE_MAX),
                            })
                        }),
                        TabKind::Unknown => None,
                        TabKind::Target { target } => {
                            Some(RestoredNode::Leaf(RestoredPaneKind::Target {
                                target,
                                label: text::title(&rec.title, TITLE_MAX),
                            }))
                        }
                        TabKind::Quick { text: q } => clean_quick_text(&q).map(|text| {
                            RestoredNode::Leaf(RestoredPaneKind::Quick {
                                text,
                                label: text::title(&rec.title, TITLE_MAX),
                            })
                        }),
                    },
                };
                if node.is_some() {
                    kept_ids.push(*id);
                }
                node
            }
            Layout::Split { axis, children } => {
                let axis = match axis {
                    Axis::Horizontal => LayoutAxis::Horizontal,
                    Axis::Vertical => LayoutAxis::Vertical,
                };
                let kept: Vec<RestoredChild> = children
                    .iter()
                    .filter_map(|(c, r)| {
                        walk(c, source_of, saw_private, kept_ids)
                            .map(|node| RestoredChild { node, ratio: *r })
                    })
                    .collect();
                match kept.len() {
                    0 => None,
                    1 => Some(kept.into_iter().next()?.node),
                    _ => Some(RestoredNode::Split {
                        axis,
                        children: kept,
                    }),
                }
            }
        }
    }

    let mut saw_private = false;
    let mut kept_ids = Vec::new();
    let raw = walk(layout, source_of, &mut saw_private, &mut kept_ids)?;
    let mut count = 0;
    let mut log = LeafLog::default();
    let tree = normalize_and_clean_node(raw, 1, &mut count, &mut log)?;
    // The names the panes remember, by the leaf number the walk gave the pane.
    let docked_names = remap_docked_names(
        &docked
            .iter()
            .filter_map(|(pane, name)| {
                kept_ids
                    .iter()
                    .position(|k| k == pane)
                    .map(|leaf| DockedName {
                        leaf,
                        name: name.clone(),
                    })
            })
            .collect::<Vec<_>>(),
        &log,
    );
    let name = tab_name
        .and_then(crate::tab_label::clean_name)
        .filter(|n| !n.chars().any(is_unsafe_id_char));
    // Never leak a Private origin pane's `tab.title` (e.g. `secret@internal.corp`) or group name
    // into the snapshot if any pane in the tab was Private; derive title only from kept non-private
    // panes and scrub group metadata.
    let title_src = if saw_private {
        first_kept_pane_title(&tree)
    } else {
        tab_title.to_string()
    };
    let group = if saw_private {
        None
    } else {
        clean_restored_group(group)
    };
    Some(RestoredTab {
        title: text::title(&title_src, TITLE_MAX),
        name,
        tree,
        docked_names,
        pinned,
        group,
    })
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// One live tab, as [`capture_window`] reads it.
pub struct LiveTab<'a> {
    /// The tab's layout, or None when it has none to capture.
    pub layout: Option<Layout>,
    pub title: &'a str,
    pub name: Option<&'a str>,
    /// The names its panes remember from tabs docked into them (`Workspace::docked_tab_names`).
    pub docked_names: Vec<(PaneId, String)>,
    pub pinned: bool,
    pub group: Option<RestoredTabGroup>,
    /// The tab the saved session marks as active.
    pub shown: bool,
}

/// One window's tabs for the snapshot, in order: each live tab through [`capture_tab_with_meta`].
/// Every captured tab is kept (`build_windows` applies the limit and counts what it cuts); `active`
/// is the shown tab's place among them.
pub fn capture_window<'a>(
    tabs: impl IntoIterator<Item = LiveTab<'a>>,
    source_of: &dyn Fn(PaneId) -> SessionLeafSource,
) -> SessionWindow {
    let mut out = Vec::new();
    let mut active = 0usize;
    for tab in tabs {
        let Some(layout) = tab.layout else { continue };
        let Some(restored) = capture_tab_with_meta(
            &layout,
            tab.title,
            tab.name,
            &tab.docked_names,
            tab.pinned,
            tab.group,
            source_of,
        ) else {
            continue;
        };
        if tab.shown {
            active = out.len();
        }
        out.push(restored);
    }
    SessionWindow {
        active,
        tabs: out,
        bounds: None,
    }
}

impl SessionSnapshot {
    pub fn build(tabs: Vec<RestoredTab>, active: usize) -> Self {
        let tabs: Vec<RestoredTab> = tabs.into_iter().take(MAX_TABS).collect();
        let active = if tabs.is_empty() {
            0
        } else {
            active.min(tabs.len() - 1)
        };
        SessionSnapshot {
            format: FORMAT,
            active,
            tabs,
            bounds: None,
            more_windows: Vec::new(),
            dropped_tabs: 0,
            dropped_window_tabs: 0,
            left_out: LeftOut::default(),
        }
    }

    /// Build one snapshot from every open window, in window order. Windows without tabs are
    /// dropped; each window keeps at most `MAX_TABS` tabs and at most `MAX_WINDOWS` windows are kept.
    pub fn build_windows(windows: Vec<SessionWindow>) -> Self {
        let mut kept: Vec<SessionWindow> = Vec::new();
        let (mut dropped_tabs, mut dropped_window_tabs) = (0, 0);
        for w in windows {
            if kept.len() >= MAX_WINDOWS {
                dropped_window_tabs += w.tabs.len();
                continue;
            }
            dropped_tabs += w.tabs.len().saturating_sub(MAX_TABS);
            let tabs: Vec<RestoredTab> = w.tabs.into_iter().take(MAX_TABS).collect();
            if tabs.is_empty() {
                continue;
            }
            let active = w.active.min(tabs.len() - 1);
            kept.push(SessionWindow {
                active,
                tabs,
                bounds: w.bounds,
            });
        }
        let mut it = kept.into_iter();
        let Some(first) = it.next() else {
            return Self::build(Vec::new(), 0);
        };
        SessionSnapshot {
            format: FORMAT,
            active: first.active,
            tabs: first.tabs,
            bounds: first.bounds,
            more_windows: it.collect(),
            dropped_tabs,
            dropped_window_tabs,
            left_out: LeftOut::default(),
        }
    }

    /// Where the first window was ([`SessionWindow::place`]).
    pub fn first_place(&self) -> Option<MainWindowBounds> {
        self.bounds.as_deref().and_then(MainWindowBounds::parse)
    }

    /// Every window of the snapshot in order (the first window, then `more_windows`).
    pub fn into_windows(self) -> Vec<SessionWindow> {
        let mut out = vec![SessionWindow {
            active: self.active,
            tabs: self.tabs,
            bounds: self.bounds,
        }];
        out.extend(self.more_windows);
        out
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }
}

/// [`parse`], and what the read left out even when nothing could be restored (a file whose tabs
/// are all unreadable gives `None` and a count, so the restore can still say so).
pub fn parse_counted(bytes: &[u8]) -> (Option<SessionSnapshot>, LeftOut) {
    parse_inner(bytes).unwrap_or((None, LeftOut::default()))
}

/// Parse and sanitize a `session-restore.json` byte slice. Returns `None` on oversized,
/// malformed, or unusable files.
#[cfg(test)]
pub fn parse(bytes: &[u8]) -> Option<SessionSnapshot> {
    parse_counted(bytes).0
}

fn parse_inner(bytes: &[u8]) -> Option<(Option<SessionSnapshot>, LeftOut)> {
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return None;
    }
    let raw: SessionSnapshot = serde_json::from_slice(bytes).ok()?;
    if raw.format != FORMAT {
        return None;
    }
    let (saved_tabs, saved_window_tabs) = (raw.dropped_tabs, raw.dropped_window_tabs);
    let mut windows = vec![SessionWindow {
        active: raw.active,
        tabs: raw.tabs,
        bounds: raw.bounds,
    }];
    let mut left_out = LeftOut::default();
    // Tabs of windows past the limit that were never read: named after the tabs read.
    let mut unread_windows: Vec<RestoredTab> = Vec::new();
    for (i, w) in raw.more_windows.into_iter().enumerate() {
        if i < MAX_WINDOWS {
            windows.push(w);
        } else {
            left_out.over_window_limit += w.tabs.len();
            unread_windows.extend(w.tabs);
        }
    }
    let cleaned: Vec<SessionWindow> = windows
        .into_iter()
        .map(|w| {
            // A place that does not read is no place (the window opens as a new one does).
            let bounds = w.place().map(MainWindowBounds::to_text);
            let (tabs, unreadable, over) = clean_tabs(w.tabs, &mut left_out.titles);
            left_out.unreadable += unreadable;
            left_out.over_tab_limit += over;
            SessionWindow {
                active: w.active,
                tabs,
                bounds,
            }
        })
        .collect();
    // Same rules as when writing: empty windows drop out, caps and `active` clamping apply.
    let cleaned_tabs: usize = cleaned.iter().map(|w| w.tabs.len()).sum();
    for w in cleaned
        .iter()
        .filter(|w| !w.tabs.is_empty())
        .skip(MAX_WINDOWS)
    {
        for t in &w.tabs {
            note_left_out(&mut left_out.titles, t.name.as_deref(), &t.title);
        }
    }
    for t in &unread_windows {
        note_left_out(&mut left_out.titles, t.name.as_deref(), &t.title);
    }
    let mut snap = SessionSnapshot::build_windows(cleaned);
    let kept: usize = snap.tabs.len()
        + snap
            .more_windows
            .iter()
            .map(|w| w.tabs.len())
            .sum::<usize>();
    left_out.over_window_limit += cleaned_tabs.saturating_sub(kept);
    // What the writer could not keep, said when it wrote (not counted twice if written again).
    left_out.over_tab_limit = left_out.over_tab_limit.saturating_add(saved_tabs);
    left_out.over_window_limit = left_out.over_window_limit.saturating_add(saved_window_tabs);
    snap.dropped_tabs = 0;
    snap.dropped_window_tabs = 0;
    snap.left_out = left_out.clone();
    Some(((!snap.tabs.is_empty()).then_some(snap), left_out))
}

/// What a save should do with `session-restore.json`.
#[derive(Debug, PartialEq)]
pub enum SaveAction {
    Skip,
    Remove,
    Write(SessionSnapshot),
}

/// Decide what a save does. `windows` is every ready window's tabs (`None` when no window is
/// ready, e.g. still starting or a temporary profile).
///
/// * No ready window: leave the file alone.
/// * Setting is not "restore last session": a quit removes the file, a debounced save leaves it
///   (the settings change itself removes it), so a window holding stale settings cannot rewrite it.
/// * Ready windows but no tabs at all: a quit removes the file (the user closed everything on
///   purpose); a debounced save leaves it until the next real change or the quit.
pub fn plan_save(
    mode_last: bool,
    windows: Option<Vec<SessionWindow>>,
    final_write: bool,
) -> SaveAction {
    let Some(windows) = windows else {
        return SaveAction::Skip;
    };
    let removal = if final_write {
        SaveAction::Remove
    } else {
        SaveAction::Skip
    };
    if !mode_last {
        return removal;
    }
    let snap = SessionSnapshot::build_windows(windows);
    if snap.tabs.is_empty() {
        return removal;
    }
    SaveAction::Write(snap)
}

/// Sanitize one window's saved tabs (at most `MAX_TABS`): the kept ones, how many were
/// unreadable and how many were over the limit.
fn clean_tabs(
    raw: Vec<RestoredTab>,
    left_out_titles: &mut Vec<String>,
) -> (Vec<RestoredTab>, usize, usize) {
    let mut budget = MAX_TABS;
    let mut tabs = Vec::new();
    let mut unreadable = 0;
    let mut over = 0;
    for t in raw {
        if budget == 0 {
            over += 1;
            note_left_out(left_out_titles, t.name.as_deref(), &t.title);
            continue;
        }
        let mut count = 0;
        let mut log = LeafLog::default();
        let Some(tree) = normalize_and_clean_node(t.tree, 1, &mut count, &mut log) else {
            unreadable += 1;
            note_left_out(left_out_titles, t.name.as_deref(), &t.title);
            continue;
        };
        let name = t
            .name
            .as_deref()
            .and_then(crate::tab_label::clean_name)
            .filter(|n| !n.chars().any(is_unsafe_id_char));
        tabs.push(RestoredTab {
            title: text::title(&t.title, TITLE_MAX),
            name,
            tree,
            docked_names: remap_docked_names(&t.docked_names, &log),
            pinned: t.pinned,
            group: clean_restored_group(t.group),
        });
        budget -= 1;
    }
    (tabs, unreadable, over)
}

/// How long a folder gets to answer "is this a directory?" on the UI thread.
pub(crate) const DIR_PROBE_WAIT: std::time::Duration = std::time::Duration::from_millis(400);

/// Whether `path` is a directory (see [`nekoterm_core::DirCheck`]), asked on a helper thread and given up on after `wait`: a dead
/// network path (a gone UNC share, a mapped drive that went away) can block a plain `is_dir` for
/// minutes, and this is called while a window is starting or a tab opens. The answer says
/// whether the path is a directory, is not, or did not answer in time.
pub(crate) fn bounded_dir_check(
    path: &Path,
    wait: std::time::Duration,
    probe: impl FnOnce(PathBuf) -> bool + Send + 'static,
) -> nekoterm_core::DirCheck {
    let owned = path.to_path_buf();
    nekoterm_core::answer_within(path, wait, move || probe(owned))
}

/// Validate a saved CWD on restore: must satisfy [`is_safe_local_cwd`], be native-absolute for
/// the current OS, and exist as a directory on disk. Falls back to `None` otherwise without
/// touching the filesystem for unsafe paths.
#[cfg(test)]
pub fn validated_cwd(raw: Option<&str>) -> Option<PathBuf> {
    restored_cwd(raw).dir
}

/// A saved start folder after the restore check: the folder to start in, or the folder that was
/// dropped (a definite "not a folder") so the user is told, as for any start folder that cannot
/// be used.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RestoredCwd {
    pub dir: Option<PathBuf>,
    pub dropped: Option<PathBuf>,
}

impl RestoredCwd {
    /// The warning for a dropped folder (the same sentence a spawn gives). Pure.
    pub fn notice(&self) -> Option<String> {
        self.dropped.as_ref().map(|folder| {
            nekoterm_core::CwdFallback {
                folder: folder.clone(),
                reason: nekoterm_core::DirCheck::NotDir,
                used: None,
            }
            .notice_text()
        })
    }
}

/// [`validated_cwd`] that also says which folder was dropped.
pub fn restored_cwd(raw: Option<&str>) -> RestoredCwd {
    restored_cwd_with(raw, DIR_PROBE_WAIT, |p| p.is_dir())
}

/// What the check said about a saved folder, as a restore result. Pure.
pub(crate) fn restore_decision(path: PathBuf, check: nekoterm_core::DirCheck) -> RestoredCwd {
    match check {
        nekoterm_core::DirCheck::NotDir => RestoredCwd {
            dir: None,
            dropped: Some(path),
        },
        _ => RestoredCwd {
            dir: Some(path),
            dropped: None,
        },
    }
}

/// [`validated_cwd`] with the directory probe and the time it is given supplied.
#[cfg(test)]
pub fn validated_cwd_with(
    raw: Option<&str>,
    wait: std::time::Duration,
    probe: impl FnOnce(PathBuf) -> bool + Send + 'static,
) -> Option<PathBuf> {
    restored_cwd_with(raw, wait, probe).dir
}

/// [`restored_cwd`] with the directory probe and the time it is given supplied.
pub fn restored_cwd_with(
    raw: Option<&str>,
    wait: std::time::Duration,
    probe: impl FnOnce(PathBuf) -> bool + Send + 'static,
) -> RestoredCwd {
    let Some(s) = raw.map(str::trim) else {
        return RestoredCwd::default();
    };
    if !is_safe_local_cwd(s) {
        return RestoredCwd::default();
    }
    #[cfg(unix)]
    if !s.starts_with('/') {
        return RestoredCwd::default();
    }
    #[cfg(windows)]
    if !nekoterm_store::layouts::is_windows_drive_abs(s) {
        return RestoredCwd::default();
    }
    let p = PathBuf::from(s);
    // Only a definite "not a directory" drops the folder. One that did not answer in time is kept
    // (the spawn layer asks again, bounded, and starts the shell elsewhere if it still hangs), so
    // the next saved session does not forget a folder on a share that was merely slow.
    let check = bounded_dir_check(&p, wait, probe);
    restore_decision(p, check)
}

/// Instantiate a `RestoredNode` into a `ui::panes::Layout` and `(PaneId, RestoredPaneKind)` leaves.
pub fn instantiate_restored(node: &RestoredNode) -> (Layout, Vec<(PaneId, RestoredPaneKind)>) {
    fn walk(node: &RestoredNode, leaves: &mut Vec<(PaneId, RestoredPaneKind)>) -> Layout {
        match node {
            RestoredNode::Leaf(kind) => {
                let id = PaneId::alloc();
                leaves.push((id, kind.clone()));
                Layout::Leaf(id)
            }
            RestoredNode::Split { axis, children } => {
                let a = match axis {
                    LayoutAxis::Horizontal => Axis::Horizontal,
                    LayoutAxis::Vertical => Axis::Vertical,
                };
                let kids = children
                    .iter()
                    .map(|c| (walk(&c.node, leaves), c.ratio))
                    .collect();
                Layout::Split {
                    axis: a,
                    children: kids,
                }
            }
        }
    }
    let mut leaves = Vec::new();
    let mut layout = walk(node, &mut leaves);
    layout.normalize();
    (layout, leaves)
}

/// Tests of a dead mount use `Q:\` as a drive that is not a fixed one. A machine that has a fixed
/// `Q:` drive cannot run them (a fixed disk is given the longer wait): they skip there.
#[cfg(all(test, windows))]
pub(crate) fn q_drive_is_fixed() -> bool {
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    let root: Vec<u16> = "Q:\\\0".encode_utf16().collect();
    // SAFETY: `root` is a NUL-terminated UTF-16 string that lives for the call. 3 = DRIVE_FIXED.
    unsafe { GetDriveTypeW(root.as_ptr()) == 3 }
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
static SAVE_GEN: AtomicU64 = AtomicU64::new(1);
static FILE_GEN_LOCK: OnceLock<Mutex<HashMap<PathBuf, u64>>> = OnceLock::new();

fn gen_lock() -> &'static Mutex<HashMap<PathBuf, u64>> {
    FILE_GEN_LOCK.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn next_save_gen() -> u64 {
    SAVE_GEN.fetch_add(1, Ordering::SeqCst)
}

fn write_locked(dir: &Path, snap: &SessionSnapshot) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(dir)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!("{FILE}.{}.{seq}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    nekoterm_core::platform::private_file(&mut opts);
    let res = (|| {
        let mut f = opts.open(&tmp)?;
        nekoterm_core::platform::restrict_file(&tmp)?;
        f.write_all(&snap.to_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, dir.join(FILE))
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

fn remove_locked(dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(dir.join(FILE)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Atomically write `session-restore.json` with owner-only permissions.
#[cfg(test)]
pub fn write(dir: &Path, snap: &SessionSnapshot) -> std::io::Result<()> {
    sync_file(dir, Some(snap))
}

/// The settings key that records a session file that could not be written (or removed) at quit.
pub const WRITE_FAILED_KEY: &str = "session.write_failed";

/// What the quit did to the session file: wrote a snapshot, or removed the file (restore off, or
/// no tab left). The two failures mean different things to the person, so the record keeps which.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionStep {
    Write,
    Remove,
    /// The panel layout or window bounds, written last at a quit. Shares the record with the session
    /// file steps (one place to look) but never hides or clears theirs.
    Layout,
}

impl SessionStep {
    fn text(self) -> &'static str {
        match self {
            SessionStep::Write => "write",
            SessionStep::Remove => "remove",
            SessionStep::Layout => "layout",
        }
    }
}

/// What the quit's session-file step left in settings: a failure is recorded with its kind and
/// reason, a step that worked clears an earlier record. True when `extra` changed. The next start
/// reads it with [`write_failed_record`] and [`write_failed_notice`], then [`clear_write_failed`].
pub fn record_write_result(
    extra: &mut serde_json::Map<String, serde_json::Value>,
    step: SessionStep,
    result: Result<(), &str>,
) -> bool {
    if step == SessionStep::Layout {
        // Only a failure is recorded, and only where no session-file failure is already.
        return match result {
            Err(_) if extra.contains_key(WRITE_FAILED_KEY) && !is_layout_record(extra) => false,
            Err(why) => insert_record(extra, step, why),
            Ok(()) => false,
        };
    }
    match result {
        Ok(()) => extra.remove(WRITE_FAILED_KEY).is_some(),
        Err(why) => insert_record(extra, step, why),
    }
}

fn insert_record(
    extra: &mut serde_json::Map<String, serde_json::Value>,
    step: SessionStep,
    why: &str,
) -> bool {
    let v = serde_json::json!({
        "kind": step.text(),
        "reason": crate::update::restore::bound_reason(why),
    });
    extra.insert(WRITE_FAILED_KEY.to_string(), v.clone()) != Some(v)
}

fn is_layout_record(extra: &serde_json::Map<String, serde_json::Value>) -> bool {
    extra
        .get(WRITE_FAILED_KEY)
        .and_then(|r| r.get("kind"))
        .and_then(|k| k.as_str())
        == Some("layout")
}

/// The stored record of a failed session-file step, as it is now.
pub fn write_failed_record(
    extra: &serde_json::Map<String, serde_json::Value>,
) -> Option<serde_json::Value> {
    extra.get(WRITE_FAILED_KEY).cloned()
}

/// Does the stored record mean the session file on disk is not this quit's? A failed layout write
/// does not: the file was written. (A record without a kind is a write failure.)
pub fn record_blocks_restore(record: &serde_json::Value) -> bool {
    record.get("kind").and_then(|k| k.as_str()) != Some("layout")
}

/// The warning for a stored record (a record without a kind is a write failure, as the first
/// version stored it).
pub fn write_failed_notice(record: &serde_json::Value) -> String {
    let why = record
        .get("reason")
        .and_then(|r| r.as_str())
        .unwrap_or("unknown error");
    let why = crate::update::restore::bound_reason(why);
    match record.get("kind").and_then(|k| k.as_str()) {
        Some("layout") => format!(
            "The window layout could not be saved when NekoTerm last closed ({why}), so window positions and panel sizes may be as they were before."
        ),
        Some("remove") => format!(
            "An older session file could not be removed when NekoTerm last closed ({why}); it may reopen old tabs."
        ),
        _ => format!(
            "The session could not be saved when NekoTerm last closed ({why}), so the tabs from then may not come back."
        ),
    }
}

/// Remove the record, but only while it still is `shown` (the one the start reported): a record
/// a quit wrote since stays. True when `extra` changed.
pub fn clear_write_failed(
    extra: &mut serde_json::Map<String, serde_json::Value>,
    shown: &serde_json::Value,
) -> bool {
    if extra.get(WRITE_FAILED_KEY) == Some(shown) {
        extra.remove(WRITE_FAILED_KEY);
        true
    } else {
        false
    }
}

pub fn remove_gen(dir: &Path, save_gen: u64) -> std::io::Result<()> {
    let mut guard = gen_lock().lock().unwrap_or_else(|e| e.into_inner());
    if guard.get(dir).is_some_and(|&last| save_gen <= last) {
        return Ok(());
    }
    let res = remove_locked(dir);
    if res.is_ok() {
        guard.insert(dir.to_path_buf(), save_gen);
    }
    res
}

pub fn sync_file_gen(
    dir: &Path,
    snap: Option<&SessionSnapshot>,
    save_gen: u64,
) -> std::io::Result<()> {
    let mut guard = gen_lock().lock().unwrap_or_else(|e| e.into_inner());
    if guard.get(dir).is_some_and(|&last| save_gen <= last) {
        return Ok(());
    }
    let res = match snap {
        Some(s) if !s.tabs.is_empty() => write_locked(dir, s),
        _ => remove_locked(dir),
    };
    // Only a snapshot that reached the disk counts as written, so the same number can be tried again.
    if res.is_ok() {
        guard.insert(dir.to_path_buf(), save_gen);
    }
    res
}

#[cfg(test)]
pub fn sync_file(dir: &Path, snap: Option<&SessionSnapshot>) -> std::io::Result<()> {
    sync_file_gen(dir, snap, next_save_gen())
}

/// Where the first window of the session that will be restored was, read before the first
/// window opens (it cannot be moved once open): only when "restore last session" is on.
pub fn startup_first_place() -> Option<MainWindowBounds> {
    let mode = nekoterm_store::settings::peek_extra_str(crate::layouts_ui::STARTUP_RESTORE_KEY)?;
    if mode != "last_session" {
        return None;
    }
    let dir = nekoterm_store::default_data_dir().ok()?;
    read(&dir)?.first_place()
}

pub fn read(dir: &Path) -> Option<SessionSnapshot> {
    read_counted(dir).0
}

/// [`read`], and what the read left out (also when no tab could be restored at all).
pub fn read_counted(dir: &Path) -> (Option<SessionSnapshot>, LeftOut) {
    let none = (None, LeftOut::default());
    let path = dir.join(FILE);
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return none;
    };
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return none;
    }
    let mut buf = Vec::new();
    let read =
        std::fs::File::open(&path).and_then(|f| f.take(MAX_FILE_BYTES + 1).read_to_end(&mut buf));
    if read.is_err() {
        return none;
    }
    parse_counted(&buf)
}

/// What startup should open after CLI requests and the one-time update restore have run.
#[derive(Debug, PartialEq)]
pub enum StartupAction {
    /// CLI args or `update-restore.json` already populated tabs (or temporary profile).
    AlreadyHandled,
    /// Open one fresh default local shell.
    DefaultLocal,
    /// Restore tabs from `session-restore.json`.
    RestoreSession(SessionSnapshot),
    /// Open the configured startup layout.
    OpenLayout(SavedLayout),
}

pub fn decide_startup(
    cli_asked: bool,
    update_restored: bool,
    temporary: bool,
    mode: StartupRestoreMode,
    session_snap: Option<SessionSnapshot>,
    startup_layout: Option<SavedLayout>,
) -> StartupAction {
    if cli_asked || update_restored || temporary {
        return StartupAction::AlreadyHandled;
    }
    match mode {
        StartupRestoreMode::Off => StartupAction::DefaultLocal,
        StartupRestoreMode::LastSession => match session_snap {
            Some(s) if !s.tabs.is_empty() => StartupAction::RestoreSession(s),
            _ => StartupAction::DefaultLocal,
        },
        StartupRestoreMode::Layout => match startup_layout {
            Some(l) if l.tree.validate().is_ok() => StartupAction::OpenLayout(l),
            _ => StartupAction::DefaultLocal,
        },
    }
}

/// Which file a start restores its tabs from (audit 4, B3). Decided in one place, from facts, by
/// [`plan_start`]; the window only carries the plan out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartSource {
    /// No update-restart tabs to place: the usual start rules apply (`decide_startup`).
    Startup,
    /// Only the update restart file's tabs, in this window (an update restart with "Restore last
    /// session" off, or with nothing usable in the session file).
    UpdateFile,
    /// The session file (every window, split and folder), and the update restart file adds only
    /// the tabs the session lacks ([`tabs_session_lacks`]).
    SessionPlusUpdate,
}

/// What a start knows when it picks its source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartFacts {
    pub mode: StartupRestoreMode,
    /// A link, `--bookmark`, `--connect`, `--dir` ... opened something: the session is not restored.
    pub cli_asked: bool,
    /// The window has no tab yet (a store that opened late finds its default tab there).
    pub window_empty: bool,
    /// The quit's session-file step failed: the file on disk is old or missing, not this quit's.
    pub session_write_failed: bool,
    /// The session file is not older than the update restart file of the same quit
    /// ([`session_file_is_current`]); true when there is nothing to compare.
    pub session_current: bool,
}

impl StartFacts {
    /// This start may restore the session file at all, before it is read: the one place that
    /// says so (the window reads the file only when it does).
    pub fn wants_session(&self) -> bool {
        self.mode == StartupRestoreMode::LastSession && !self.cli_asked && self.window_empty
    }
}

/// How much older (seconds) than the update restart file the session file may be and still be
/// from the same quit: the quit writes the session first, the restart file after the windows
/// have shut down (a few seconds at most).
pub const SESSION_FILE_SLACK_SECS: u64 = 120;

/// Is the session file (modified at `session_modified`) from the quit that wrote the update
/// restart file (created at `restart_created`)? An older one was left by an earlier quit: the
/// quit's own session step was skipped or failed without a record, so it must not be restored.
pub fn session_file_is_current(session_modified: u64, restart_created: u64) -> bool {
    session_modified.saturating_add(SESSION_FILE_SLACK_SECS) >= restart_created
}

/// When the session file in `dir` was last modified (seconds since the epoch), if it can be told.
pub fn file_modified_secs(dir: &Path) -> Option<u64> {
    std::fs::metadata(dir.join(FILE))
        .and_then(|m| m.modified())
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

/// What a start does about its tabs.
#[derive(Debug, PartialEq)]
pub struct StartPlan {
    pub source: StartSource,
    /// The session to restore (`SessionPlusUpdate` only).
    pub session: Option<SessionSnapshot>,
    /// Update-restart tabs to open after the session (all of them for `UpdateFile`).
    pub update_tabs: Vec<TabRecord>,
}

/// Whether the session file will be restored at this start: "Restore last session" is on, nothing
/// else was asked for or opened, this quit wrote the file (it did not fail and the file is not
/// older than the quit's restart file; a file time that cannot be read counts as current), and it
/// holds a tab.
pub fn session_will_restore(f: &StartFacts, session: Option<&SessionSnapshot>) -> bool {
    f.wants_session()
        && !f.session_write_failed
        && f.session_current
        && session.is_some_and(|s| !s.tabs.is_empty())
}

/// The source of a start with `update_tabs` (those of a usable update restart file; empty when
/// there is none or "Bring my tabs back after an update" is off) and the session file's content.
pub fn plan_start(
    f: &StartFacts,
    update_tabs: Vec<TabRecord>,
    session: Option<SessionSnapshot>,
) -> StartPlan {
    if update_tabs.is_empty() {
        return StartPlan {
            source: StartSource::Startup,
            session: None,
            update_tabs,
        };
    }
    if session_will_restore(f, session.as_ref())
        && let Some(s) = session
    {
        let extra = tabs_session_lacks(update_tabs, &s);
        return StartPlan {
            source: StartSource::SessionPlusUpdate,
            session: Some(s),
            update_tabs: extra,
        };
    }
    StartPlan {
        source: StartSource::UpdateFile,
        session: None,
        update_tabs,
    }
}

fn leaves_of<'a>(node: &'a RestoredNode, out: &mut Vec<Option<&'a RestoredPaneKind>>) {
    match node {
        RestoredNode::Leaf(k) => out.push(Some(k)),
        RestoredNode::Split { children, .. } => {
            children.iter().for_each(|c| leaves_of(&c.node, out));
        }
    }
}

/// Does the session pane `pane` stand for the update record `kind`? A local shell matches any
/// local shell (the update file keeps no folder); a bookmark by id, a quick connect by its text,
/// a container or host by its target.
fn same_tab(kind: &TabKind, pane: &RestoredPaneKind) -> bool {
    match (kind, pane) {
        (TabKind::Local, RestoredPaneKind::Local { .. }) => true,
        (TabKind::Bookmark { id }, RestoredPaneKind::Bookmark { id: other, .. }) => id == other,
        (TabKind::Quick { text }, RestoredPaneKind::Quick { text: other, .. }) => text == other,
        (TabKind::Target { target }, RestoredPaneKind::Target { target: other, .. }) => {
            target == other
        }
        _ => false,
    }
}

/// The update records the session does not already hold. The update file has one record per
/// pane, the session one leaf per pane, so they are matched one for one: a record that matches a
/// session pane no earlier record used is the same tab (skipped); otherwise it is one the
/// session lacks (kept, in order). Two records for the same bookmark need two session panes.
pub fn tabs_session_lacks(update: Vec<TabRecord>, session: &SessionSnapshot) -> Vec<TabRecord> {
    let mut leaves = Vec::new();
    session
        .tabs
        .iter()
        .chain(session.more_windows.iter().flat_map(|w| w.tabs.iter()))
        .for_each(|t| leaves_of(&t.tree, &mut leaves));
    update
        .into_iter()
        .filter(|rec| {
            let hit = leaves
                .iter()
                .position(|l| l.is_some_and(|pane| same_tab(&rec.kind, pane)));
            match hit {
                Some(i) => {
                    leaves[i] = None;
                    false
                }
                None => true,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::layouts::{LayoutNode, PaneTemplate};

    #[test]
    fn private_files_and_whats_new_panes_are_never_captured() {
        let p_local = PaneId::alloc();
        let p_priv = PaneId::alloc();
        let p_files = PaneId::alloc();
        let p_wn = PaneId::alloc();
        let p_ssh = PaneId::alloc();

        // Tab with only Private + Files -> None.
        let priv_only = Layout::Split {
            axis: Axis::Horizontal,
            children: vec![(Layout::Leaf(p_priv), 0.5), (Layout::Leaf(p_files), 0.5)],
        };
        assert!(
            capture_tab(&priv_only, "priv", None, &[], &|id| {
                if id == p_priv {
                    SessionLeafSource::Private
                } else {
                    SessionLeafSource::Files
                }
            })
            .is_none()
        );

        // Mixed tab -> keeps only Local + SshQuick, collapses inner split.
        let mixed = Layout::Split {
            axis: Axis::Horizontal,
            children: vec![
                (Layout::Leaf(p_local), 0.4),
                (
                    Layout::Split {
                        axis: Axis::Vertical,
                        children: vec![
                            (Layout::Leaf(p_priv), 0.3),
                            (Layout::Leaf(p_wn), 0.2),
                            (Layout::Leaf(p_ssh), 0.5),
                        ],
                    },
                    0.6,
                ),
            ],
        };
        let tab = capture_tab(&mixed, "work", Some("ops"), &[], &|id| {
            if id == p_local {
                SessionLeafSource::Local {
                    cwd: Some("/tmp".into()),
                }
            } else if id == p_priv {
                SessionLeafSource::Private
            } else if id == p_wn {
                SessionLeafSource::WhatsNew
            } else {
                SessionLeafSource::Quick {
                    text: "deploy@web.example:2222".into(),
                    label: "deploy@web.example".into(),
                }
            }
        })
        .expect("non-private panes kept");
        assert_eq!(tab.name.as_deref(), Some("ops"));
        let RestoredNode::Split { axis, children } = &tab.tree else {
            panic!("expected split");
        };
        assert_eq!(*axis, LayoutAxis::Horizontal);
        assert_eq!(children.len(), 2);
        assert!(matches!(
            &children[0].node,
            RestoredNode::Leaf(RestoredPaneKind::Local { cwd: Some(d) }) if d == "/tmp"
        ));
        assert!(matches!(
            &children[1].node,
            RestoredNode::Leaf(RestoredPaneKind::Quick { text, .. }) if text == "deploy@web.example:2222"
        ));
    }

    #[test]
    fn corrupt_oversized_and_password_bearing_files_are_ignored() {
        assert!(parse(b"").is_none());
        assert!(parse(b"not json").is_none());
        assert!(parse(br#"{"format":99,"tabs":[]}"#).is_none());
        let big = vec![b' '; MAX_FILE_BYTES as usize + 1];
        assert!(parse(&big).is_none());

        // Password in Quick text is dropped on parse.
        let bad_snap = SessionSnapshot::build(
            vec![RestoredTab {
                docked_names: Vec::new(),
                pinned: false,
                group: None,
                title: "bad".into(),
                name: None,
                tree: RestoredNode::Leaf(RestoredPaneKind::Quick {
                    text: "bob:hunter2@host.example".into(),
                    label: "host".into(),
                }),
            }],
            0,
        );
        assert!(parse(&bad_snap.to_bytes()).is_none());
    }

    #[test]
    fn round_trip_respects_tab_and_pane_caps_and_write_read() {
        let dir = tempfile::tempdir().unwrap();
        let tabs: Vec<RestoredTab> = (0..MAX_TABS + 5)
            .map(|i| RestoredTab {
                docked_names: Vec::new(),
                pinned: false,
                group: None,
                title: format!("tab-{i}"),
                name: None,
                tree: RestoredNode::Leaf(RestoredPaneKind::Bookmark {
                    id: format!("b{i}"),
                    label: format!("server-{i}"),
                }),
            })
            .collect();
        let snap = SessionSnapshot::build(tabs, 999);
        assert_eq!(snap.tabs.len(), MAX_TABS);
        assert_eq!(snap.active, MAX_TABS - 1);

        write(dir.path(), &snap).unwrap();
        let got = read(dir.path()).expect("readable");
        assert_eq!(got, snap);

        // Sync None removes it.
        sync_file(dir.path(), None).unwrap();
        assert!(!dir.path().join(FILE).exists());
        assert!(read(dir.path()).is_none());
    }

    #[test]
    fn update_restore_takes_precedence_over_startup_restore_and_missing_layout_falls_back() {
        let snap = SessionSnapshot::build(
            vec![RestoredTab {
                docked_names: Vec::new(),
                pinned: false,
                group: None,
                title: "t".into(),
                name: None,
                tree: RestoredNode::Leaf(RestoredPaneKind::Local { cwd: None }),
            }],
            0,
        );
        let layout = SavedLayout {
            id: "l1".into(),
            name: "work".into(),
            tree: LayoutNode::Leaf(PaneTemplate::local(None, None)),
            updated_at: 1,
            reviewed: true,
        };

        // Update restore ran -> startup restore does NOT run over it.
        assert_eq!(
            decide_startup(
                false,
                true,
                false,
                StartupRestoreMode::LastSession,
                Some(snap.clone()),
                Some(layout.clone())
            ),
            StartupAction::AlreadyHandled
        );

        // Off -> DefaultLocal even if session snapshot exists.
        assert_eq!(
            decide_startup(
                false,
                false,
                false,
                StartupRestoreMode::Off,
                Some(snap.clone()),
                None
            ),
            StartupAction::DefaultLocal
        );

        // LastSession -> RestoreSession.
        assert_eq!(
            decide_startup(
                false,
                false,
                false,
                StartupRestoreMode::LastSession,
                Some(snap),
                None
            ),
            StartupAction::RestoreSession(SessionSnapshot::build(
                vec![RestoredTab {
                    docked_names: Vec::new(),
                    pinned: false,
                    group: None,
                    title: "t".into(),
                    name: None,
                    tree: RestoredNode::Leaf(RestoredPaneKind::Local { cwd: None }),
                }],
                0
            ))
        );

        // Layout deleted -> falls back cleanly to DefaultLocal.
        assert_eq!(
            decide_startup(false, false, false, StartupRestoreMode::Layout, None, None),
            StartupAction::DefaultLocal
        );

        // Valid layout -> OpenLayout.
        assert_eq!(
            decide_startup(
                false,
                false,
                false,
                StartupRestoreMode::Layout,
                None,
                Some(layout.clone())
            ),
            StartupAction::OpenLayout(layout)
        );
    }

    #[test]
    fn validated_cwd_checks_directory_existence_and_rejects_unsafe_paths() {
        let dir = tempfile::tempdir().unwrap();
        let s = dir.path().to_string_lossy().into_owned();
        assert_eq!(validated_cwd(Some(&s)), Some(dir.path().to_path_buf()));
        assert_eq!(validated_cwd(Some("/nonexistent/nekoterm/path/xyz")), None);
        assert_eq!(validated_cwd(Some("/tmp\nrm")), None);
        assert_eq!(validated_cwd(None), None);
        for bad in [
            r"\\attacker\share",
            "//attacker/share",
            r"\\?\UNC\server\share",
            r"\\.\pipe\foo",
            "../etc",
            "relative/dir",
        ] {
            assert_eq!(validated_cwd(Some(bad)), None, "must reject {bad:?}");
        }
    }

    /// A saved folder that is gone is dropped and named, so the restore can say so; one that
    /// did not answer in time, or is there, is kept and nothing is said (audit 4 review).
    #[test]
    fn a_dropped_saved_folder_is_named_for_the_notice() {
        use nekoterm_core::DirCheck;
        let p = PathBuf::from("/saved/gone");
        let r = restore_decision(p.clone(), DirCheck::NotDir);
        assert_eq!((r.dir.clone(), r.dropped.clone()), (None, Some(p.clone())));
        assert!(r.notice().expect("notice").contains("/saved/gone"));
        for kept in [DirCheck::Dir, DirCheck::Hung, DirCheck::Unknown] {
            let r = restore_decision(p.clone(), kept);
            assert_eq!(r.dir, Some(p.clone()));
            assert!(r.dropped.is_none() && r.notice().is_none());
        }
        // Nothing saved, or an unsafe value: nothing to say.
        assert_eq!(restored_cwd(None), RestoredCwd::default());
        assert_eq!(restored_cwd(Some("/tmp\nrm")), RestoredCwd::default());
    }

    #[test]
    fn a_saved_folder_on_a_dead_mount_does_not_hold_up_the_restore_and_is_not_forgotten() {
        #[cfg(windows)]
        if q_drive_is_fixed() {
            eprintln!("skipped: Q: is a fixed drive here");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        // A fixed Windows drive gets a longer wait than a share, so on Windows the stand-in for a
        // dead mount is a drive that is not a fixed one.
        let dead = if cfg!(windows) {
            PathBuf::from(r"Q:\nekoterm-dead-mount\x")
        } else {
            dir.path().to_path_buf()
        };
        let s = dead.to_string_lossy().into_owned();
        let t = std::time::Instant::now();
        let got = validated_cwd_with(Some(&s), std::time::Duration::from_millis(100), |_| {
            std::thread::sleep(std::time::Duration::from_secs(2));
            true
        });
        assert_eq!(
            got,
            Some(dead),
            "a folder that does not answer in time is kept, not dropped from the saved session"
        );
        assert!(
            t.elapsed() < std::time::Duration::from_secs(1),
            "{:?}",
            t.elapsed()
        );
    }

    #[test]
    fn mixed_tab_with_private_origin_does_not_leak_tab_title() {
        let p_priv = PaneId::alloc();
        let p_local = PaneId::alloc();
        let layout = Layout::Split {
            axis: Axis::Horizontal,
            children: vec![(Layout::Leaf(p_priv), 0.5), (Layout::Leaf(p_local), 0.5)],
        };
        let tab = capture_tab(&layout, "secret@internal.corp", None, &[], &|id| {
            if id == p_priv {
                SessionLeafSource::Private
            } else {
                SessionLeafSource::Local {
                    cwd: Some("/tmp".into()),
                }
            }
        })
        .expect("local pane kept");
        assert!(
            !tab.title.contains("secret@internal.corp"),
            "private origin title leaked: {:?}",
            tab.title
        );
        assert_eq!(tab.title, "Local");
    }

    #[test]
    fn stale_generation_sync_after_remove_does_not_resurrect_file() {
        let dir = tempfile::tempdir().unwrap();
        let snap = SessionSnapshot::build(
            vec![RestoredTab {
                docked_names: Vec::new(),
                pinned: false,
                group: None,
                title: "t".into(),
                name: None,
                tree: RestoredNode::Leaf(RestoredPaneKind::Local { cwd: None }),
            }],
            0,
        );
        let g1 = next_save_gen();
        let g2 = next_save_gen();
        // Higher generation remove lands first, then stale lower generation sync runs.
        remove_gen(dir.path(), g2).unwrap();
        sync_file_gen(dir.path(), Some(&snap), g1).unwrap();
        assert!(!dir.path().join(FILE).exists());
        assert!(read(dir.path()).is_none());
    }

    #[test]
    fn failed_write_does_not_record_the_generation_so_the_same_one_retries() {
        let dir = tempfile::tempdir().unwrap();
        let snap = SessionSnapshot::build(vec![tab("t")], 0);
        let g = next_save_gen();
        // A directory where the file goes makes the final rename fail.
        std::fs::create_dir(dir.path().join(FILE)).unwrap();
        assert!(sync_file_gen(dir.path(), Some(&snap), g).is_err());
        std::fs::remove_dir(dir.path().join(FILE)).unwrap();
        // The failed attempt must not have marked `g` as written.
        sync_file_gen(dir.path(), Some(&snap), g).unwrap();
        assert!(
            read(dir.path()).is_some(),
            "the retry of a failed generation must write the file"
        );
    }

    fn tab(name: &str) -> RestoredTab {
        RestoredTab {
            docked_names: Vec::new(),
            pinned: false,
            group: None,
            title: name.into(),
            name: Some(name.into()),
            tree: RestoredNode::Leaf(RestoredPaneKind::Local { cwd: None }),
        }
    }

    fn win(names: &[&str], active: usize) -> SessionWindow {
        SessionWindow {
            active,
            tabs: names.iter().map(|n| tab(n)).collect(),
            bounds: None,
        }
    }

    /// A hand-edited file with huge counts must not panic or wrap.
    #[test]
    fn huge_dropped_counts_saturate() {
        let mut v: serde_json::Value = serde_json::from_slice(
            &SessionSnapshot::build_windows(vec![win(&["a"], 0)]).to_bytes(),
        )
        .expect("json");
        v["dropped_tabs"] = serde_json::json!(usize::MAX);
        v["dropped_window_tabs"] = serde_json::json!(usize::MAX);
        let (back, left) = parse_counted(&serde_json::to_vec(&v).expect("bytes"));
        assert!(back.is_some());
        assert_eq!(left.over_tab_limit, usize::MAX);
        assert_eq!(left.over_window_limit, usize::MAX);
        assert_eq!(left.total(), usize::MAX);
        assert!(left.message().is_some());
    }

    /// Quit-restore model: what `build_windows` cuts is said when the file is read.
    #[test]
    fn what_the_writer_cut_is_counted_when_the_file_is_read() {
        let many: Vec<&str> = (0..MAX_TABS + 3).map(|_| "t").collect();
        let mut wins = vec![win(&many, 0)];
        wins.extend((0..MAX_WINDOWS).map(|_| win(&["a", "b"], 0)));
        let snap = SessionSnapshot::build_windows(wins);
        let (back, left) = parse_counted(&snap.to_bytes());
        assert!(back.is_some());
        assert_eq!(left.over_tab_limit, 3);
        assert_eq!(left.over_window_limit, 2);
        let (_, again) = parse_counted(&back.expect("some").to_bytes());
        assert_eq!(again.total(), 0, "a read snapshot does not count twice");
    }

    fn names(w: &SessionWindow) -> Vec<String> {
        w.tabs.iter().map(|t| t.title.clone()).collect()
    }

    #[test]
    fn combined_snapshot_keeps_every_window() {
        let snap = SessionSnapshot::build_windows(vec![
            win(&["a1", "a2"], 1),
            win(&[], 0),
            win(&["b1"], 0),
        ]);
        let ws = snap.into_windows();
        assert_eq!(ws.len(), 2, "empty window dropped, both others kept");
        assert_eq!(names(&ws[0]), ["a1", "a2"]);
        assert_eq!(ws[0].active, 1);
        assert_eq!(names(&ws[1]), ["b1"]);
    }

    #[test]
    fn a_file_whose_tabs_are_all_unreadable_still_reports_them() {
        let bad = |t: &str| RestoredTab {
            docked_names: Vec::new(),
            pinned: false,
            group: None,
            title: t.into(),
            name: None,
            tree: RestoredNode::Leaf(RestoredPaneKind::Unknown),
        };
        let mut snap = SessionSnapshot::build(Vec::new(), 0);
        snap.tabs = vec![bad("a"), bad("b")];
        let (parsed, left) = parse_counted(&serde_json::to_vec(&snap).unwrap());
        assert!(parsed.is_none(), "nothing to restore");
        assert_eq!(left.unreadable, 2);
        assert!(left.message().expect("a message").starts_with("2 tabs"));
    }

    #[test]
    fn a_shell_list_tab_directory_is_cleaned_when_read() {
        let shell = |cwd: &str| RestoredTab {
            docked_names: Vec::new(),
            pinned: false,
            group: None,
            title: "s".into(),
            name: None,
            tree: RestoredNode::Leaf(RestoredPaneKind::Target {
                target: RestoreTarget::ShellProfile {
                    id: "pwsh".into(),
                    cwd: Some(cwd.into()),
                },
                label: "PowerShell".into(),
            }),
        };
        let mut snap = SessionSnapshot::build(Vec::new(), 0);
        snap.tabs = vec![shell("relative/../x"), shell("/tmp\nrm")];
        let back = parse(&serde_json::to_vec(&snap).unwrap()).expect("parses");
        for t in &back.tabs {
            let RestoredNode::Leaf(RestoredPaneKind::Target {
                target: RestoreTarget::ShellProfile { cwd, .. },
                ..
            }) = &t.tree
            else {
                panic!("a shell target")
            };
            assert_eq!(*cwd, None, "an unsafe directory is dropped");
        }
    }

    #[test]
    fn restore_reports_the_number_of_tabs_it_left_out() {
        // A first window with 33 good tabs and one unreadable, and 9 more windows.
        let mut first = win(&(0..MAX_TABS + 3).map(|_| "t").collect::<Vec<_>>(), 0);
        first.tabs.insert(
            0,
            RestoredTab {
                docked_names: Vec::new(),
                pinned: false,
                group: None,
                title: "bad".into(),
                name: None,
                tree: RestoredNode::Leaf(RestoredPaneKind::Unknown),
            },
        );
        let mut snap = SessionSnapshot::build(Vec::new(), 0);
        snap.tabs = first.tabs;
        snap.more_windows = (0..MAX_WINDOWS + 1).map(|_| win(&["w", "w"], 0)).collect();
        let back = parse(&serde_json::to_vec(&snap).unwrap()).expect("parses");
        assert_eq!(back.left_out.over_tab_limit, 3);
        assert_eq!(back.left_out.unreadable, 1);
        // The 9th of the more windows is never read; the first window plus 8 more make 9, and
        // the 9th of those is past the limit of 8.
        assert_eq!(back.left_out.over_window_limit, 4);
        let msg = back.left_out.message().expect("a message");
        assert!(
            msg.starts_with("8 tabs from the last session were not restored:"),
            "{msg}"
        );
        assert!(msg.contains("1 could not be read") && msg.contains("3 over the limit of 30"));
        // A clean file says nothing.
        let clean =
            parse(&SessionSnapshot::build_windows(vec![win(&["a"], 0)]).to_bytes()).unwrap();
        assert_eq!(clean.left_out.message(), None);
    }

    /// Audit 5 B3: the tab names panes remember from docked tabs are saved with the tab, by the
    /// leaf's place in the tree, and survive a read (a leaf dropped on the way moves the rest up).
    #[test]
    fn the_names_panes_remember_from_docked_tabs_are_saved_and_read_back() {
        let (a, b, c) = (PaneId::alloc(), PaneId::alloc(), PaneId::alloc());
        let layout = Layout::Split {
            axis: Axis::Horizontal,
            children: vec![
                (Layout::Leaf(a), 0.3),
                (Layout::Leaf(b), 0.3),
                (Layout::Leaf(c), 0.4),
            ],
        };
        let source = |id: PaneId| {
            if id == a {
                SessionLeafSource::Private
            } else {
                SessionLeafSource::Local { cwd: None }
            }
        };
        let docked = vec![(a, "Gone".to_string()), (c, "Build box".to_string())];
        let tab = capture_tab(&layout, "t", None, &docked, &source).expect("kept");
        // The private pane is not in the file, and neither is the name it remembered; c is the
        // second leaf of what was kept.
        assert_eq!(
            tab.docked_names,
            vec![DockedName {
                leaf: 1,
                name: "Build box".into()
            }]
        );
        // Through the file.
        let mut snap = SessionSnapshot::build(Vec::new(), 0);
        snap.tabs = vec![tab];
        let back = parse(&serde_json::to_vec(&snap).unwrap()).expect("parses");
        assert_eq!(back.tabs[0].docked_names.len(), 1);
        assert_eq!(back.tabs[0].docked_names[0].leaf, 1);
        assert_eq!(back.tabs[0].docked_names[0].name, "Build box");
    }

    #[test]
    fn a_read_moves_a_remembered_name_with_its_leaf_and_drops_what_cannot_stay() {
        let local = || RestoredNode::Leaf(RestoredPaneKind::Local { cwd: None });
        let child = |node| RestoredChild { node, ratio: 0.25 };
        let tab = RestoredTab {
            pinned: false,
            group: None,
            docked_names: vec![
                DockedName {
                    leaf: 0,
                    name: "on the unknown pane".into(),
                },
                DockedName {
                    leaf: 2,
                    name: "Build box".into(),
                },
                DockedName {
                    leaf: 9,
                    name: "no such leaf".into(),
                },
                DockedName {
                    leaf: 3,
                    name: "  ".into(),
                },
            ],
            title: "t".into(),
            name: None,
            tree: RestoredNode::Split {
                axis: LayoutAxis::Horizontal,
                children: vec![
                    child(RestoredNode::Leaf(RestoredPaneKind::Unknown)),
                    child(local()),
                    child(local()),
                    child(local()),
                ],
            },
        };
        let mut snap = SessionSnapshot::build(Vec::new(), 0);
        snap.tabs = vec![tab];
        let back = parse(&serde_json::to_vec(&snap).unwrap()).expect("parses");
        // The unknown pane is left out: leaf 2 is now leaf 1; the rest has no place or no text.
        assert_eq!(
            back.tabs[0].docked_names,
            vec![DockedName {
                leaf: 1,
                name: "Build box".into()
            }]
        );
    }

    #[test]
    fn left_out_message_names_the_dropped_tabs() {
        // One unreadable tab, then MAX_TABS + 12 good ones with distinct titles: the first
        // MAX_LEFT_OUT_TITLES left-out tabs are named, the rest is "and N more".
        let mut first = win(&[], 0);
        first.tabs.push(RestoredTab {
            docked_names: Vec::new(),
            pinned: false,
            group: None,
            title: "broken".into(),
            name: None,
            tree: RestoredNode::Leaf(RestoredPaneKind::Unknown),
        });
        for i in 0..MAX_TABS + 12 {
            first.tabs.push(RestoredTab {
                docked_names: Vec::new(),
                pinned: false,
                group: None,
                title: format!("tab{i}"),
                name: (i == MAX_TABS).then(|| "my name".to_string()),
                tree: RestoredNode::Leaf(RestoredPaneKind::Local { cwd: None }),
            });
        }
        let mut snap = SessionSnapshot::build(Vec::new(), 0);
        snap.tabs = first.tabs;
        let back = parse(&serde_json::to_vec(&snap).unwrap()).expect("parses");
        assert_eq!(back.left_out.total(), 13);
        assert_eq!(back.left_out.titles.len(), MAX_LEFT_OUT_TITLES);
        assert_eq!(back.left_out.titles[0], "broken");
        assert_eq!(back.left_out.titles[1], "my name", "the user's name wins");
        let msg = back.left_out.message().expect("a message");
        assert!(msg.contains("\"broken\""), "{msg}");
        assert!(msg.contains("and 3 more"), "{msg}");
        // Pure rules.
        assert_eq!(left_out_title(None, ""), "(untitled)");
        assert_eq!(
            left_out_title(None, "a\"b\" c"),
            "a'b' c",
            "no quote ends the list's quoting"
        );
        assert_eq!(left_out_title(Some("n"), "t"), "n");
        let two = vec!["a".to_string(), "b".to_string()];
        assert_eq!(
            left_out_titles_clause(&two, 2).as_deref(),
            Some("Left out: \"a\", \"b\".")
        );
        assert_eq!(
            left_out_titles_clause(&two, 5).as_deref(),
            Some("Left out: \"a\", \"b\" and 3 more.")
        );
        assert_eq!(left_out_titles_clause(&[], 5), None, "no title known");
    }

    #[test]
    fn combined_snapshot_caps_tabs_per_window_and_windows() {
        let many: Vec<String> = (0..MAX_TABS).map(|i| format!("t{i}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        let snap = SessionSnapshot::build_windows(vec![win(&many, 5), win(&["x"], 0)]);
        let ws = snap.into_windows();
        assert_eq!(ws.len(), 2, "the tab cap is per window");
        assert_eq!(ws[0].tabs.len(), MAX_TABS);
        let over: Vec<&str> = (0..MAX_TABS + 5).map(|_| "o").collect();
        let snap = SessionSnapshot::build_windows(vec![win(&over, 0)]);
        assert_eq!(snap.tabs.len(), MAX_TABS);

        let snap = SessionSnapshot::build_windows(vec![win(&["a", "b"], 9), win(&["c"], 0)]);
        assert_eq!(snap.active, 1, "active clamped");
        let wins: Vec<SessionWindow> = (0..MAX_WINDOWS + 3).map(|_| win(&["w"], 0)).collect();
        let snap = SessionSnapshot::build_windows(wins);
        assert_eq!(snap.into_windows().len(), MAX_WINDOWS);
    }

    #[test]
    fn multi_window_snapshot_round_trips_and_old_format_reads_as_one_window() {
        let snap = SessionSnapshot::build_windows(vec![win(&["a1"], 0), win(&["b1", "b2"], 1)]);
        let back = parse(&snap.to_bytes()).expect("parses");
        assert_eq!(back, snap);
        let ws = back.into_windows();
        assert_eq!(ws.len(), 2);
        assert_eq!(names(&ws[1]), ["b1", "b2"]);
        assert_eq!(ws[1].active, 1);

        // A file written before multi-window support has no `more_windows`.
        let old = br#"{"format":1,"active":0,"tabs":[{"title":"t","tree":{"node":"leaf","type":"local"}}]}"#;
        let ws = parse(old).expect("old parses").into_windows();
        assert_eq!(ws.len(), 1);
        assert_eq!(ws[0].tabs.len(), 1);

        // One window writes no `more_windows` key (older builds read it unchanged).
        let one = SessionSnapshot::build_windows(vec![win(&["a"], 0)]).to_bytes();
        assert!(!String::from_utf8(one).unwrap().contains("more_windows"));
    }

    /// J1: each window's bounds are in that window's part of the snapshot, so a restored
    /// two-window session puts each window's tabs at that window's place. Written and read back
    /// through the file's bytes; a snapshot written before bounds were kept still loads.
    #[test]
    fn a_two_window_snapshot_keeps_each_windows_own_bounds() {
        let mut one = serde_json::to_value(win(&["a"], 0)).unwrap();
        one["bounds"] = "10,20,900,700".into();
        let mut two = serde_json::to_value(win(&["b"], 0)).unwrap();
        two["bounds"] = "1200,40,800,600,maximized".into();
        let raw = serde_json::json!({
            "format": FORMAT,
            "active": 0,
            "tabs": one["tabs"],
            "bounds": one["bounds"],
            "more_windows": [two],
        });
        let back = parse(&serde_json::to_vec(&raw).unwrap()).expect("parses");
        let text = String::from_utf8(back.to_bytes()).unwrap();
        assert!(text.contains("10,20,900,700"), "{text}");
        assert!(text.contains("1200,40,800,600,maximized"), "{text}");
        let again = parse(text.as_bytes()).expect("parses again");
        assert_eq!(again, back);
        let places: Vec<Option<String>> = again
            .into_windows()
            .iter()
            .map(|w| w.place().map(MainWindowBounds::to_text))
            .collect();
        assert_eq!(
            places,
            [
                Some("10,20,900,700".to_string()),
                Some("1200,40,800,600,maximized".to_string())
            ]
        );
        // A place that does not read is dropped (the window opens as a new one does).
        let mut bad = raw.clone();
        bad["bounds"] = "10,20,nope,700".into();
        let bad = parse(&serde_json::to_vec(&bad).unwrap()).expect("parses");
        assert_eq!(bad.bounds, None);
        assert!(bad.more_windows[0].place().is_some());
        // Written before bounds were kept: loads, both windows, no bounds.
        let old = serde_json::json!({
            "format": FORMAT,
            "active": 0,
            "tabs": serde_json::to_value(win(&["a"], 0)).unwrap()["tabs"],
            "more_windows": [serde_json::to_value(win(&["b"], 0)).unwrap()],
        });
        let old = parse(&serde_json::to_vec(&old).unwrap()).expect("an old snapshot loads");
        let old = old.into_windows();
        assert_eq!(old.len(), 2);
        assert!(old.iter().all(|w| w.place().is_none()));
    }

    #[test]
    fn an_old_format_session_file_still_loads() {
        let old = br#"{"format":1,"active":1,"tabs":[
            {"title":"a","tree":{"node":"leaf","type":"local","cwd":"/tmp"}},
            {"title":"b","tree":{"node":"leaf","type":"bookmark","id":"bm-1","label":"db"}},
            {"title":"c","tree":{"node":"leaf","type":"quick","text":"user@host"}}]}"#;
        let snap = parse(old).expect("old file parses");
        assert_eq!(snap.tabs.len(), 3);
        assert_eq!(snap.active, 1);
    }

    #[test]
    fn a_target_kind_from_a_newer_build_does_not_fail_the_file() {
        let newer = br#"{"format":1,"active":0,"tabs":[
            {"title":"a","tree":{"node":"leaf","type":"local","cwd":"/tmp"}},
            {"title":"b","tree":{"node":"leaf","type":"target","label":"x","target":{"kind":"podman","name":"web"}}}]}"#;
        let snap = parse(newer).expect("the file still loads");
        assert_eq!(snap.tabs.len(), 2);
        assert_eq!(
            snap.tabs[1].tree,
            RestoredNode::Leaf(RestoredPaneKind::Target {
                target: RestoreTarget::Unknown,
                label: "x".into()
            })
        );
    }

    #[test]
    fn a_pane_type_from_a_newer_build_is_left_out_not_the_whole_file() {
        let newer = br#"{"format":1,"active":0,"tabs":[
            {"title":"a","tree":{"node":"leaf","type":"local","cwd":"/tmp"}},
            {"title":"b","tree":{"node":"leaf","type":"hologram","what":1}}]}"#;
        let snap = parse(newer).expect("the file still loads");
        assert_eq!(snap.tabs.len(), 1);
        assert_eq!(snap.tabs[0].title, "a");
    }

    #[test]
    fn a_target_pane_round_trips_as_a_target() {
        let tree = capture_tab(&Layout::Leaf(PaneId::alloc()), "t", None, &[], &|_| {
            SessionLeafSource::Target {
                target: RestoreTarget::Docker {
                    context: None,
                    name: "web".into(),
                    shell: "/bin/sh".into(),
                },
                label: "docker: web".into(),
            }
        })
        .expect("kept");
        let snap = SessionSnapshot::build(vec![tree], 0);
        let back = parse(&snap.to_bytes()).expect("parses");
        assert_eq!(
            back.tabs[0].tree,
            RestoredNode::Leaf(RestoredPaneKind::Target {
                target: RestoreTarget::Docker {
                    context: None,
                    name: "web".into(),
                    shell: "/bin/sh".into(),
                },
                label: "docker: web".into()
            })
        );
    }

    #[test]
    fn parse_caps_tabs_per_window() {
        let mut snap = SessionSnapshot::build(vec![tab("a")], 0);
        snap.more_windows = (0..3)
            .map(|_| win(&(0..20).map(|_| "z").collect::<Vec<_>>(), 0))
            .collect();
        let back = parse(&serde_json::to_vec(&snap).unwrap()).expect("parses");
        let counts: Vec<usize> = back.into_windows().iter().map(|w| w.tabs.len()).collect();
        assert_eq!(counts, [1, 20, 20, 20]);
        let mut big = SessionSnapshot::build(vec![tab("a")], 0);
        big.more_windows = vec![win(&(0..MAX_TABS + 9).map(|_| "z").collect::<Vec<_>>(), 0)];
        let back = parse(&serde_json::to_vec(&big).unwrap()).expect("parses");
        assert_eq!(back.more_windows[0].tabs.len(), MAX_TABS);
    }

    #[test]
    fn plan_save_decides_write_remove_or_skip() {
        let some = || Some(vec![win(&["a"], 0)]);
        // Debounced save while the setting is off: never rewrites the file.
        assert_eq!(plan_save(false, some(), false), SaveAction::Skip);
        // App quit with the setting off: remove the file.
        assert_eq!(plan_save(false, some(), true), SaveAction::Remove);
        // No window is ready (still starting, temporary profile): leave the file alone.
        assert_eq!(plan_save(true, None, true), SaveAction::Skip);
        assert_eq!(plan_save(false, None, true), SaveAction::Skip);
        // Ready windows but no tabs: a debounced save leaves the file; quit removes it.
        let empty = || Some(vec![win(&[], 0)]);
        assert_eq!(plan_save(true, empty(), false), SaveAction::Skip);
        assert_eq!(plan_save(true, empty(), true), SaveAction::Remove);
        // Normal case.
        let expect = SessionSnapshot::build_windows(vec![win(&["a"], 0)]);
        assert_eq!(plan_save(true, some(), false), SaveAction::Write(expect));
    }

    #[test]
    fn a_failed_session_write_at_quit_is_reported_next_start() {
        use SessionStep::Write;
        let mut extra = serde_json::Map::new();
        // Nothing recorded: nothing to say.
        assert_eq!(write_failed_record(&extra), None);
        // The quit's write failed: the record names the reason, and the next start words it.
        assert!(record_write_result(&mut extra, Write, Err("disk full")));
        let rec = write_failed_record(&extra).unwrap();
        let msg = write_failed_notice(&rec);
        assert!(
            msg.contains("disk full") && msg.contains("could not be saved"),
            "{msg}"
        );
        // The same failure again changes nothing stored.
        assert!(!record_write_result(&mut extra, Write, Err("disk full")));
        // The reason is one bounded line.
        record_write_result(&mut extra, Write, Err(&format!("a\n{}", "x".repeat(400))));
        let msg = write_failed_notice(&write_failed_record(&extra).unwrap());
        assert!(!msg.contains('\n') && msg.chars().count() < 320, "{msg}");
        // A later quit whose write worked clears the record; clearing twice changes nothing.
        assert!(record_write_result(&mut extra, Write, Ok(())));
        assert_eq!(write_failed_record(&extra), None);
        assert!(!record_write_result(&mut extra, Write, Ok(())));
    }

    #[test]
    fn a_failed_session_file_removal_is_worded_as_a_removal() {
        let mut extra = serde_json::Map::new();
        record_write_result(&mut extra, SessionStep::Remove, Err("in use"));
        let msg = write_failed_notice(&write_failed_record(&extra).unwrap());
        assert!(
            msg.contains("could not be removed") && msg.contains("in use"),
            "{msg}"
        );
        assert!(!msg.contains("could not be saved"), "{msg}");
        // A record from the first version (no kind) is a write failure.
        let old = serde_json::json!({ "reason": "x" });
        assert!(write_failed_notice(&old).contains("could not be saved"));
    }

    #[test]
    fn a_layout_failure_at_quit_uses_the_same_record_and_never_hides_a_session_one() {
        let mut extra = serde_json::Map::new();
        // Nothing recorded: the failed layout write is.
        assert!(record_write_result(
            &mut extra,
            SessionStep::Layout,
            Err("locked")
        ));
        let msg = write_failed_notice(&write_failed_record(&extra).unwrap());
        assert!(
            msg.contains("window layout")
                && msg.contains("locked")
                && !msg.contains("session could not"),
            "{msg}"
        );
        // A layout write that worked does not clear any record (only the session steps do).
        assert!(!record_write_result(
            &mut extra,
            SessionStep::Layout,
            Ok(())
        ));
        assert!(write_failed_record(&extra).is_some());
        // A session-file failure replaces a layout one, and a layout failure does not replace it.
        assert!(record_write_result(
            &mut extra,
            SessionStep::Write,
            Err("disk full")
        ));
        assert!(!record_write_result(
            &mut extra,
            SessionStep::Layout,
            Err("locked")
        ));
        let msg = write_failed_notice(&write_failed_record(&extra).unwrap());
        assert!(msg.contains("disk full"), "{msg}");
    }

    #[test]
    fn a_layout_record_does_not_stop_the_session_from_being_restored() {
        let mut extra = serde_json::Map::new();
        record_write_result(&mut extra, SessionStep::Layout, Err("locked"));
        let on = StartFacts {
            mode: StartupRestoreMode::LastSession,
            cli_asked: false,
            window_empty: true,
            session_write_failed: record_blocks_restore(&write_failed_record(&extra).unwrap()),
            session_current: true,
        };
        assert!(!on.session_write_failed);
        assert!(session_will_restore(&on, Some(&two_window_session())));
        // A session-file failure still does.
        record_write_result(&mut extra, SessionStep::Write, Err("disk full"));
        let blocked = StartFacts {
            session_write_failed: record_blocks_restore(&write_failed_record(&extra).unwrap()),
            ..on
        };
        assert!(!session_will_restore(&blocked, Some(&two_window_session())));
        let old = serde_json::json!({ "reason": "x" });
        assert!(record_blocks_restore(&old));
    }

    #[test]
    fn the_start_clears_only_the_record_it_showed() {
        let mut extra = serde_json::Map::new();
        record_write_result(&mut extra, SessionStep::Write, Err("first"));
        let shown = write_failed_record(&extra).unwrap();
        // A quick quit wrote a newer record before the start's clear ran: it stays.
        record_write_result(&mut extra, SessionStep::Write, Err("second"));
        assert!(!clear_write_failed(&mut extra, &shown));
        assert!(write_failed_record(&extra).is_some());
        let shown = write_failed_record(&extra).unwrap();
        assert!(clear_write_failed(&mut extra, &shown));
        assert_eq!(write_failed_record(&extra), None);
    }

    // ---- B3: which file a start restores from

    fn facts(mode: StartupRestoreMode) -> StartFacts {
        StartFacts {
            mode,
            cli_asked: false,
            window_empty: true,
            session_write_failed: false,
            session_current: true,
        }
    }

    fn rec(kind: TabKind) -> TabRecord {
        TabRecord::new(kind, "t").expect("record")
    }

    fn bookmark(id: &str) -> TabRecord {
        rec(TabKind::Bookmark { id: id.into() })
    }

    fn leaf(kind: RestoredPaneKind) -> RestoredNode {
        RestoredNode::Leaf(kind)
    }

    fn bm_leaf(id: &str) -> RestoredNode {
        leaf(RestoredPaneKind::Bookmark {
            id: id.into(),
            label: String::new(),
        })
    }

    fn tab_of(tree: RestoredNode) -> RestoredTab {
        RestoredTab {
            docked_names: Vec::new(),
            pinned: false,
            group: None,
            title: "t".into(),
            name: None,
            tree,
        }
    }

    /// Two windows, the first with one tab split in two (a local shell and bookmark `a`), the
    /// second with bookmark `b`.
    fn two_window_session() -> SessionSnapshot {
        let split = RestoredNode::Split {
            axis: LayoutAxis::Horizontal,
            children: vec![
                RestoredChild {
                    node: leaf(RestoredPaneKind::Local {
                        cwd: Some("/work".into()),
                    }),
                    ratio: 0.5,
                },
                RestoredChild {
                    node: bm_leaf("a"),
                    ratio: 0.5,
                },
            ],
        };
        SessionSnapshot::build_windows(vec![
            SessionWindow {
                active: 0,
                tabs: vec![tab_of(split)],
                bounds: None,
            },
            SessionWindow {
                active: 0,
                tabs: vec![tab_of(bm_leaf("b"))],
                bounds: None,
            },
        ])
    }

    #[test]
    fn update_restart_with_last_session_on_restores_the_session_windows_and_splits() {
        let session = two_window_session();
        // The update file lists every pane of both windows, plus one tab the session lacks.
        let update = vec![
            rec(TabKind::Local),
            bookmark("a"),
            bookmark("b"),
            bookmark("late"),
        ];
        let plan = plan_start(
            &facts(StartupRestoreMode::LastSession),
            update,
            Some(session.clone()),
        );
        assert_eq!(plan.source, StartSource::SessionPlusUpdate);
        // The session is restored whole: two windows, the split and the folder kept.
        let windows = plan.session.expect("the session").into_windows();
        assert_eq!(windows.len(), 2, "both windows come back");
        match &windows[0].tabs[0].tree {
            RestoredNode::Split { children, .. } => assert_eq!(children.len(), 2),
            other => panic!("the split must survive, got {other:?}"),
        }
        assert_eq!(
            windows,
            session.into_windows(),
            "the session is restored as it is"
        );
        // Only the tab the session lacks is added.
        assert_eq!(plan.update_tabs, vec![bookmark("late")]);
    }

    #[test]
    fn the_source_is_the_update_file_when_last_session_is_off_or_cannot_restore() {
        let update = || vec![bookmark("a")];
        let s = || Some(two_window_session());
        let plan =
            |f: StartFacts, session: Option<SessionSnapshot>| plan_start(&f, update(), session);
        // Off and Layout: today's update restart.
        for mode in [StartupRestoreMode::Off, StartupRestoreMode::Layout] {
            let p = plan(facts(mode), s());
            assert_eq!(p.source, StartSource::UpdateFile, "{mode:?}");
            assert_eq!(p.update_tabs, update());
            assert!(p.session.is_none());
        }
        let on = facts(StartupRestoreMode::LastSession);
        // No session file, or one with no tab.
        assert_eq!(plan(on, None).source, StartSource::UpdateFile);
        let empty = SessionSnapshot::build_windows(Vec::new());
        assert_eq!(plan(on, Some(empty)).source, StartSource::UpdateFile);
        // A request on the command line, a window that already has a tab, a session file this
        // quit failed to write (it is old): the update file is all there is.
        for f in [
            StartFacts {
                cli_asked: true,
                ..on
            },
            StartFacts {
                window_empty: false,
                ..on
            },
            StartFacts {
                session_write_failed: true,
                ..on
            },
            StartFacts {
                session_current: false,
                ..on
            },
        ] {
            let p = plan(f, s());
            assert_eq!(p.source, StartSource::UpdateFile, "{f:?}");
            assert_eq!(p.update_tabs, update());
        }
    }

    #[test]
    fn without_update_tabs_the_usual_start_rules_apply() {
        for mode in [
            StartupRestoreMode::Off,
            StartupRestoreMode::LastSession,
            StartupRestoreMode::Layout,
        ] {
            let p = plan_start(&facts(mode), Vec::new(), Some(two_window_session()));
            assert_eq!(p.source, StartSource::Startup, "{mode:?}");
            assert!(p.session.is_none() && p.update_tabs.is_empty());
        }
    }

    #[test]
    fn an_older_session_file_than_the_quits_restart_file_is_not_current() {
        // Written in the same quit: the session first, the restart file a few seconds later.
        assert!(session_file_is_current(1_000, 1_000));
        assert!(session_file_is_current(1_000, 1_000 + 5));
        assert!(session_file_is_current(2_000, 1_000));
        assert!(session_file_is_current(
            1_000,
            1_000 + SESSION_FILE_SLACK_SECS
        ));
        // An earlier quit's file (the quit's own session step was skipped or failed unrecorded).
        assert!(!session_file_is_current(
            1_000,
            1_000 + SESSION_FILE_SLACK_SECS + 1
        ));
        assert!(!session_file_is_current(0, u64::MAX));
    }

    #[test]
    fn quick_and_target_records_match_by_their_own_text_and_target() {
        let target = RestoreTarget::Wsl { name: "web".into() };
        let other = RestoreTarget::Wsl { name: "db".into() };
        let tree = RestoredNode::Split {
            axis: LayoutAxis::Horizontal,
            children: vec![
                RestoredChild {
                    node: leaf(RestoredPaneKind::Quick {
                        text: "user@host".into(),
                        label: String::new(),
                    }),
                    ratio: 0.5,
                },
                RestoredChild {
                    node: leaf(RestoredPaneKind::Target {
                        target: target.clone(),
                        label: String::new(),
                    }),
                    ratio: 0.5,
                },
            ],
        };
        let session = SessionSnapshot::build(vec![tab_of(tree)], 0);
        let q = |t: &str| rec(TabKind::Quick { text: t.into() });
        let t = |t: &RestoreTarget| rec(TabKind::Target { target: t.clone() });
        let update = vec![q("user@host"), t(&target), q("other@host"), t(&other)];
        assert_eq!(
            tabs_session_lacks(update, &session),
            vec![q("other@host"), t(&other)]
        );
    }

    #[test]
    fn a_session_with_an_update_file_that_has_no_tabs_gets_no_extras() {
        let plan = plan_start(
            &facts(StartupRestoreMode::LastSession),
            Vec::new(),
            Some(two_window_session()),
        );
        assert!(plan.update_tabs.is_empty());
        assert!(plan.session.is_none(), "the usual startup restore does it");
        // And with a session that holds every update tab: restored whole, nothing added.
        let all = vec![rec(TabKind::Local), bookmark("a"), bookmark("b")];
        let plan = plan_start(
            &facts(StartupRestoreMode::LastSession),
            all,
            Some(two_window_session()),
        );
        assert_eq!(plan.source, StartSource::SessionPlusUpdate);
        assert!(plan.session.is_some() && plan.update_tabs.is_empty());
    }

    #[test]
    fn a_tab_in_both_files_is_opened_once() {
        let session = two_window_session();
        // Every pane of the session is in the update file too: nothing is added.
        let same = vec![bookmark("b"), rec(TabKind::Local), bookmark("a")];
        assert!(tabs_session_lacks(same, &session).is_empty());
        // A record counts against one session pane only: a second `a` is a tab the session lacks.
        let twice = vec![bookmark("a"), bookmark("a"), bookmark("b")];
        assert_eq!(tabs_session_lacks(twice, &session), vec![bookmark("a")]);
        // Kinds do not mix: a quick connect with the text of a bookmark's id is another tab.
        let quick = rec(TabKind::Quick { text: "a".into() });
        assert_eq!(
            tabs_session_lacks(vec![quick.clone()], &session),
            vec![quick]
        );
        // Order of the kept records is the update file's.
        let mixed = vec![bookmark("x"), bookmark("a"), bookmark("y")];
        assert_eq!(
            tabs_session_lacks(mixed, &session),
            vec![bookmark("x"), bookmark("y")]
        );
        // A second local shell is lacking when the session has one.
        let locals = vec![rec(TabKind::Local), rec(TabKind::Local)];
        assert_eq!(
            tabs_session_lacks(locals, &session),
            vec![rec(TabKind::Local)]
        );
    }

    #[test]
    fn pinned_and_tab_group_round_trip_sanitize_and_scrub_private_tabs() {
        let p_pub = PaneId::alloc();
        let p_priv = PaneId::alloc();
        let group = RestoredTabGroup {
            name: "  Staging\u{202e}  ".into(),
            color_index: 999,
            collapsed: true,
        };
        let captured = capture_tab_with_meta(
            &Layout::Leaf(p_pub),
            "app",
            None,
            &[],
            true,
            Some(group.clone()),
            &|_| SessionLeafSource::Local { cwd: None },
        )
        .expect("captured");
        assert!(captured.pinned);
        let g = captured.group.as_ref().expect("group kept");
        assert_eq!(g.name, "Staging");
        assert_eq!(g.color_index, 999 % crate::ui::panes::TAB_GROUP_COLOR_COUNT);
        assert!(g.collapsed);

        // Round-trip through JSON keeps format = 1 and restores pinned & group cleanly.
        let snap = SessionSnapshot::build(vec![captured], 0);
        let bytes = snap.to_bytes();
        let parsed = parse(&bytes).expect("parsed");
        assert_eq!(parsed.format, FORMAT);
        assert!(parsed.tabs[0].pinned);
        assert_eq!(parsed.tabs[0].group, snap.tabs[0].group);

        // Mixed tab with a Private pane scrubs group metadata so private labels never leak.
        let mixed = Layout::Split {
            axis: Axis::Horizontal,
            children: vec![(Layout::Leaf(p_pub), 0.5), (Layout::Leaf(p_priv), 0.5)],
        };
        let captured_mixed = capture_tab_with_meta(
            &mixed,
            "secret-host",
            None,
            &[],
            false,
            Some(group),
            &|id| {
                if id == p_priv {
                    SessionLeafSource::Private
                } else {
                    SessionLeafSource::Local { cwd: None }
                }
            },
        )
        .expect("kept local pane");
        assert!(
            captured_mixed.group.is_none(),
            "group metadata must be scrubbed when a tab contained a Private pane"
        );
    }
}
