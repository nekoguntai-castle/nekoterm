//! The bookmark sidebar: search box, a virtualised tree of groups and bookmarks, a
//! "Recent" section, a context menu, drag and drop, and the small dialogs that go with
//! them. Every store call runs on a background thread (`app::with_store`); the UI thread
//! only flattens an already loaded tree.
//!
#![allow(clippy::type_complexity, clippy::too_many_arguments)]

use crate::app::{
    AppRequest, ConfirmSpec, DialogKind, EditTarget, PromptSpec, Services, describe_store_error,
    extra_strings, services, settings, ui_keys, with_store,
};
use crate::left_panel::SidebarPart;
use crate::recent::{self, BookmarkUse};
use crate::ui::list::{scroll_to, virtual_list};
use crate::ui::menu::{ContextMenu, MenuEvent, MenuItem};
use crate::ui::modal::{ModalKey, dialog_footer, dialog_key, modal_frame};
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::scale::{R_CONTROL, T_BODY, T_CAPTION, T_HEADING, T_SMALL};
use crate::ui::select::{Select, SelectOption};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::toast::ToastLevel;
use crate::ui::tooltip::with_tooltip;
use crate::ui::tree::{
    DropTarget, Expansion, FlatRow, RowKind, TreeAction, TreeNode, drop_target, tree_key,
};
use crate::ui::widgets::{ButtonKind, button};
use gpui::{
    AnyElement, AppContext, Bounds, ClickEvent, Context, DragMoveEvent, Entity, EventEmitter,
    FocusHandle, Focusable, InteractiveElement, IntoElement, KeyDownEvent, MouseButton,
    ParentElement, Pixels, Point, Render, SharedString, StatefulInteractiveElement, Styled,
    Subscription, UniformListScrollHandle, Window, canvas, div, px,
};
use nekoterm_store::layouts::SavedLayout;
use nekoterm_store::model::{GroupNode, Tree};
use nekoterm_store::{BookmarkSummary, DeleteMode, Error as StoreError};
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

const ROW_HEIGHT: f32 = 26.0;
const RECENT_ROW_HEIGHT: f32 = 38.0;
const RECENT_SECTION_MAX_H: f32 = 260.0;
const SECTION_HEADER_HEIGHT: f32 = 26.0;
const SSH_ROW_HEIGHT: f32 = 24.0;
/// Search result cap (the store caps by `limit`).
const SEARCH_LIMIT: usize = 500;
const EXPANDED_SAVE_DELAY: Duration = Duration::from_millis(400);

fn recent_list_height(count: usize) -> f32 {
    (count as f32 * RECENT_ROW_HEIGHT).min(RECENT_SECTION_MAX_H - SECTION_HEADER_HEIGHT)
}

fn ssh_list_height(count: usize, welcome: bool) -> f32 {
    (count as f32 * SSH_ROW_HEIGHT)
        .min((ssh_config_max_h(welcome) - SECTION_HEADER_HEIGHT).max(SSH_ROW_HEIGHT))
}

// ====================================================================== pure logic

/// What a tree key stands for.
#[derive(Clone, Debug, PartialEq)]
pub enum NodeInfo {
    Group {
        name: String,
        parent: Option<String>,
        color: Option<String>,
        /// The folder's own environment label.
        env_label: Option<String>,
    },
    Bookmark(BookmarkSummary),
}

/// Filter `~/.ssh/config` hosts against the loaded sidebar index so hosts already saved as
/// SSH bookmarks are omitted from the discovery section.
pub fn unbookmarked_from_index(
    hosts: &[nekoterm_core::ssh::HostSummary],
    index: &HashMap<String, NodeInfo>,
) -> Vec<nekoterm_core::ssh::HostSummary> {
    let existing: Vec<BookmarkSummary> = index
        .values()
        .filter_map(|n| match n {
            NodeInfo::Bookmark(b) => Some(b.clone()),
            NodeInfo::Group { .. } => None,
        })
        .collect();
    crate::ssh_import::unbookmarked_hosts(hosts, &existing)
}

/// What the sidebar knows about a bookmark's environment: its own label, its colour tag and the
/// labels of its folders (nearest first). Read again at every draw, so an edit shows at once.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BookmarkEnv {
    pub label: Option<String>,
    pub color: Option<String>,
    pub folders: Vec<Option<String>>,
    /// The label of the profile the bookmark uses (the tab's third level). The root works it out
    /// from the tab's resolved settings; the sidebar's dot uses `profile_label_for`.
    pub profile_label: Option<String>,
    /// The tab colour the profile (else the global setting `ui.tab_tint`) gives, as typed. The
    /// root reads it from the tab's resolved settings; the sidebar's dot uses `profile_tint_for`.
    /// The dot and the tab pick their colour with the same function (`tab_tint::pick`).
    pub profile_tint: Option<String>,
}

/// The labels of a folder and its ancestors, nearest first.
pub fn folder_labels(
    index: &HashMap<String, NodeInfo>,
    group: Option<&str>,
) -> Vec<Option<String>> {
    nekoterm_store::env_label::folder_chain(group, |id| match index.get(id) {
        Some(NodeInfo::Group {
            parent, env_label, ..
        }) => Some((parent.clone(), env_label.clone())),
        _ => None,
    })
}

/// The environment of a bookmark in the loaded tree; `None` when it is not there.
pub fn bookmark_env(index: &HashMap<String, NodeInfo>, id: &str) -> Option<BookmarkEnv> {
    match index.get(id)? {
        NodeInfo::Bookmark(b) => Some(BookmarkEnv {
            label: b.env_label.clone(),
            color: b.color.clone(),
            folders: folder_labels(index, b.group_id.as_deref()),
            profile_label: None,
            profile_tint: None,
        }),
        NodeInfo::Group { .. } => None,
    }
}

/// The colour of the small dot beside a bookmark: the colour of its tab's bar (the label that
/// applies, else the user's colour for it, else the colour derived from its id). None for a local
/// shell without a label, which has no bar either. `labels` is every known label.
#[cfg(test)]
pub fn dot_color(
    labels: &[nekoterm_store::env_label::EnvLabel],
    env: &BookmarkEnv,
    id: &str,
    kind: &str,
    p: &Palette,
) -> Option<nekoterm_store::Color> {
    use crate::tab_mark::{Source, labelled_for, tab_mark_labelled};
    let labelled = labelled_for(
        labels,
        env.label.as_deref(),
        &env.folders,
        env.profile_label.as_deref(),
    );
    // The same pick the tab makes (`tab_tint::for_resolved`): the bookmark's colour, else the
    // profile's or the global `ui.tab_tint`.
    let own = crate::tab_tint::pick(env.color.as_deref(), env.profile_tint.as_deref());
    let source = if kind == "local" {
        Source::Local
    } else {
        Source::Bookmark(id)
    };
    let m = tab_mark_labelled(source, labelled, own, false, p);
    m.is_shown().then_some(m.color)
}

/// Both the environment label and the tab colour a profile (else the global setting) gives,
/// resolved with a single `pick_profile` scan and returned as borrowed slices.
pub fn profile_env_for<'a>(
    s: &'a nekoterm_store::settings::AppSettings,
    profiles: &'a [nekoterm_store::profiles::Profile],
    bookmark_profile: Option<&str>,
) -> (Option<&'a str>, Option<&'a str>) {
    use nekoterm_store::env_label::{PROFILE_KEY, valid_ref};
    let ok = |v: Option<&'a serde_json::Value>| v.and_then(|v| v.as_str()).filter(|t| valid_ref(t));
    let profile = crate::appearance::pick_profile(
        profiles,
        bookmark_profile,
        s.default_profile_id.as_deref(),
    );
    let label = profile
        .and_then(|p| ok(p.values.get(PROFILE_KEY)))
        .or_else(|| ok(s.extra.get(PROFILE_KEY)));
    // A profile that sets the key (even to "none") decides; otherwise the global value.
    let tint = match profile.and_then(|p| p.values.get(crate::tab_tint::KEY)) {
        Some(v) => v.as_str(),
        None => s.extra.get(crate::tab_tint::KEY).and_then(|v| v.as_str()),
    };
    (label, tint)
}

/// The environment label a profile gives: the profile the bookmark names, else the default
/// profile, with the global value under it; a value that is not a well-formed id is skipped, as
/// the settings resolver skips it. (Whether the id is defined is the label list's business.)
#[cfg_attr(not(test), allow(dead_code))]
pub fn profile_label_for(
    s: &nekoterm_store::settings::AppSettings,
    profiles: &[nekoterm_store::profiles::Profile],
    bookmark_profile: Option<&str>,
) -> Option<String> {
    profile_env_for(s, profiles, bookmark_profile)
        .0
        .map(str::to_string)
}

/// The tab colour a profile gives (the profile the bookmark names, else the default profile),
/// else the global setting `ui.tab_tint`: the same two levels the tab resolves, as typed (the
/// colour is read by `tab_tint::pick`, as for the tab).
#[cfg_attr(not(test), allow(dead_code))]
pub fn profile_tint_for(
    s: &nekoterm_store::settings::AppSettings,
    profiles: &[nekoterm_store::profiles::Profile],
    bookmark_profile: Option<&str>,
) -> Option<String> {
    profile_env_for(s, profiles, bookmark_profile)
        .1
        .map(str::to_string)
}

/// Zero-allocation dot colour for a bookmark row: resolves bookmark label -> ancestor folder
/// labels in `index` -> `profile_label` without cloning `BookmarkEnv` or `Vec<Option<String>>`.
fn dot_color_for_bookmark(
    b: &BookmarkSummary,
    index: &HashMap<String, NodeInfo>,
    labels: &[nekoterm_store::env_label::EnvLabel],
    profile_label: Option<&str>,
    profile_tint: Option<&str>,
    p: &Palette,
) -> Option<nekoterm_store::Color> {
    use crate::tab_mark::{Labelled, Source, tab_mark_labelled};
    use nekoterm_store::env_label::find;

    let mut resolved = b.env_label.as_deref().and_then(|id| find(labels, id));
    let mut any_named = b
        .env_label
        .as_deref()
        .is_some_and(|id| !id.trim().is_empty());

    if resolved.is_none() {
        let mut cur = b.group_id.as_deref();
        let mut steps = 0usize;
        while let Some(gid) = cur
            && steps < 256
        {
            steps += 1;
            let Some(NodeInfo::Group {
                parent, env_label, ..
            }) = index.get(gid)
            else {
                break;
            };
            if let Some(id) = env_label.as_deref() {
                if !id.trim().is_empty() {
                    any_named = true;
                }
                if let Some(found) = find(labels, id) {
                    resolved = Some(found);
                    break;
                }
            }
            cur = parent.as_deref();
        }
    }
    if resolved.is_none()
        && let Some(id) = profile_label.filter(|id| !id.is_empty())
    {
        if !id.trim().is_empty() {
            any_named = true;
        }
        resolved = find(labels, id);
    }
    let labelled = match resolved {
        Some(l) => Labelled::Known(l),
        None if any_named => Labelled::Unknown,
        None => Labelled::None,
    };
    let own = crate::tab_tint::pick(b.color.as_deref(), profile_tint);
    let source = if b.kind == "local" {
        Source::Local
    } else {
        Source::Bookmark(&b.id)
    };
    let m = tab_mark_labelled(source, labelled, own, false, p);
    m.is_shown().then_some(m.color)
}

/// The dot of a row: a bookmark's (`dot_color`), or a folder's own colour, else the colour of its
/// label.
pub fn row_dot<'r>(
    info: Option<&NodeInfo>,
    index: &HashMap<String, NodeInfo>,
    labels: &[nekoterm_store::env_label::EnvLabel],
    profile_env: &dyn Fn(Option<&str>) -> (Option<&'r str>, Option<&'r str>),
    p: &Palette,
) -> Option<nekoterm_store::Color> {
    match info? {
        NodeInfo::Bookmark(b) => {
            let (profile_label, profile_tint) = profile_env(b.profile_id.as_deref());
            dot_color_for_bookmark(b, index, labels, profile_label, profile_tint, p)
        }
        NodeInfo::Group {
            color, env_label, ..
        } => color
            .as_deref()
            .and_then(|c| nekoterm_store::Color::parse(c).ok())
            .or_else(|| {
                nekoterm_store::env_label::resolve(labels, [env_label.as_deref()])
                    .map(|l| crate::tab_mark::visible(l.color, p))
            }),
    }
}
/// What the bookmark part of the sidebar shows (the Recent section below it is its own).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyKind {
    /// The first-run welcome: no bookmarks at all.
    Welcome,
    /// A search, or a list that is filtered down to nothing.
    NoRows,
    List,
}

/// `nodes_empty`: the store has no bookmarks or groups. Recent entries (a quick connect leaves
/// one) do not make the bookmark part any less empty. A search that found nothing is not the
/// welcome either.
pub fn body_kind(nodes_empty: bool, rows_empty: bool, query_empty: bool) -> BodyKind {
    if rows_empty {
        if nodes_empty && query_empty {
            BodyKind::Welcome
        } else {
            BodyKind::NoRows
        }
    } else {
        BodyKind::List
    }
}

/// Kinds the app can open. Any other kind is an `Unknown` session: listed, read-only, never opened.
pub fn kind_available(kind: &str) -> bool {
    matches!(kind, "ssh" | "local" | "telnet" | "serial" | "rdp" | "vnc")
}

/// The tooltip of the number on a folder row. The number counts what is directly inside the
/// folder (subfolders count as one each, what is inside them does not); while a search or
/// filter is on it counts only the matches directly inside.
pub fn folder_count_tip(count: usize, filtered: bool) -> String {
    let what = if filtered { "matching" } else { "" };
    let noun = if count == 1 { "item" } else { "items" };
    let what = if what.is_empty() {
        noun.to_string()
    } else {
        format!("{what} {noun}")
    };
    format!("{count} {what} directly in this folder (not counting what is inside its subfolders)")
}

pub fn kind_glyph(kind: &str) -> &'static str {
    match kind {
        "ssh" => "@",
        "local" => "$",
        "telnet" => ">",
        "serial" => "#",
        "rdp" => "R",
        "vnc" => "V",
        _ => "?",
    }
}

/// Protocol filter in the sidebar header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProtocolFilter {
    #[default]
    All,
    Ssh,
    Telnet,
    Serial,
    Local,
}

impl ProtocolFilter {
    pub const ALL: [ProtocolFilter; 5] = [
        ProtocolFilter::All,
        ProtocolFilter::Ssh,
        ProtocolFilter::Telnet,
        ProtocolFilter::Serial,
        ProtocolFilter::Local,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ProtocolFilter::All => "All",
            ProtocolFilter::Ssh => "SSH",
            ProtocolFilter::Telnet => "Telnet",
            ProtocolFilter::Serial => "Serial",
            ProtocolFilter::Local => "Local",
        }
    }

    pub fn matches_kind(self, kind: &str) -> bool {
        match self {
            ProtocolFilter::All => true,
            ProtocolFilter::Ssh => kind == "ssh",
            ProtocolFilter::Telnet => kind == "telnet",
            ProtocolFilter::Serial => kind == "serial",
            ProtocolFilter::Local => kind == "local",
        }
    }
}

/// Sidebar display sort order (purely visual; never mutates stored `sort_order`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortMode {
    #[default]
    Manual,
    Name,
    Recent,
}

impl SortMode {
    pub const ALL: [SortMode; 3] = [SortMode::Manual, SortMode::Name, SortMode::Recent];

    pub fn label(self) -> &'static str {
        match self {
            SortMode::Manual => "Manual",
            SortMode::Name => "Name",
            SortMode::Recent => "Recent",
        }
    }
}

/// Maximum number of tag chips shown inline on a single sidebar row.
pub const MAX_ROW_TAGS: usize = 2;

/// Sanitized, deduplicated tag `(canonical_key, display_label)` pairs (`<= MAX_ROW_TAGS`) and
/// hidden overflow count for a row.
pub fn row_tags(tags: &[String]) -> (Vec<(String, String)>, usize) {
    let mut clean: Vec<(String, String)> = Vec::new();
    for raw in tags {
        let trimmed = raw.trim();
        let canonical = trimmed.to_lowercase();
        let label = crate::ui::display::display_text(trimmed, 20);
        if !canonical.is_empty() && !label.is_empty() && !clean.iter().any(|(k, _)| k == &canonical)
        {
            clean.push((canonical, label));
        }
    }
    if clean.len() > MAX_ROW_TAGS {
        let extra = clean.len() - MAX_ROW_TAGS;
        clean.truncate(MAX_ROW_TAGS);
        (clean, extra)
    } else {
        (clean, 0)
    }
}

/// Whether `b` passes the active protocol and optional tag filters.
pub fn bookmark_matches(b: &BookmarkSummary, protocol: ProtocolFilter, tag: Option<&str>) -> bool {
    if !protocol.matches_kind(&b.kind) {
        return false;
    }
    if let Some(want) = tag {
        let want_lower = want.trim().to_lowercase();
        if !b.tags.iter().any(|t| t.trim().to_lowercase() == want_lower) {
            return false;
        }
    }
    true
}

/// Combine optional text-search bookmark IDs with protocol and tag filters. Returns `None` when
/// no filter is active so empty groups remain visible.
/// What the tree's filter is, for telling one filter from another (the search text a result
/// answers and the other filters).
pub fn filter_id(query: Option<&str>, protocol: ProtocolFilter, tag: Option<&str>) -> String {
    format!("{query:?}\u{1f}{protocol:?}\u{1f}{tag:?}")
}

pub fn combined_filter(
    index: &HashMap<String, NodeInfo>,
    text_hits: Option<&HashSet<String>>,
    protocol: ProtocolFilter,
    tag: Option<&str>,
) -> Option<HashSet<String>> {
    if text_hits.is_none() && protocol == ProtocolFilter::All && tag.is_none() {
        return None;
    }
    let mut out = HashSet::new();
    for (id, info) in index {
        let NodeInfo::Bookmark(b) = info else {
            continue;
        };
        if text_hits.is_some_and(|hits| !hits.contains(id)) {
            continue;
        }
        if bookmark_matches(b, protocol, tag) {
            out.insert(id.clone());
        }
    }
    Some(out)
}

/// Visually sort `nodes` recursively according to `mode` without mutating stored `sort_order`.
/// Keeps groups before bookmarks at each level.
pub fn sort_tree_nodes(
    nodes: &[TreeNode],
    index: &HashMap<String, NodeInfo>,
    mode: SortMode,
) -> Vec<TreeNode> {
    if mode == SortMode::Manual {
        return nodes.to_vec();
    }
    let mut groups: Vec<TreeNode> = Vec::new();
    let mut items: Vec<TreeNode> = Vec::new();
    for n in nodes {
        if n.is_group {
            let mut g = n.clone();
            g.children = sort_tree_nodes(&n.children, index, mode);
            groups.push(g);
        } else {
            items.push(n.clone());
        }
    }
    match mode {
        SortMode::Manual => {}
        SortMode::Name => {
            groups.sort_by_key(|g| match index.get(&g.key) {
                Some(NodeInfo::Group { name, .. }) => (name.to_lowercase(), g.key.clone()),
                _ => (String::new(), g.key.clone()),
            });
            items.sort_by_key(|it| match index.get(&it.key) {
                Some(NodeInfo::Bookmark(b)) => (b.title.to_lowercase(), b.id.clone()),
                _ => (String::new(), it.key.clone()),
            });
        }
        SortMode::Recent => {
            items.sort_by_key(|it| match index.get(&it.key) {
                Some(NodeInfo::Bookmark(b)) => (
                    std::cmp::Reverse(b.last_used_at),
                    b.title.to_lowercase(),
                    b.id.clone(),
                ),
                _ => (std::cmp::Reverse(None), String::new(), it.key.clone()),
            });
        }
    }
    groups.extend(items);
    groups
}

/// Turn the store's tree into tree-widget nodes plus a key -> info index, consuming the tree
/// by value so summaries are moved instead of cloned. Groups come first, then bookmarks,
/// matching what the store sorted.
pub fn build_nodes(tree: Tree) -> (Vec<TreeNode>, HashMap<String, NodeInfo>) {
    let mut index = HashMap::with_capacity(tree.groups.len() + tree.bookmarks.len());
    fn group(g: GroupNode, index: &mut HashMap<String, NodeInfo>) -> TreeNode {
        let env_label = g.group.env_label().map(str::to_string);
        let id = g.group.id;
        index.insert(
            id.clone(),
            NodeInfo::Group {
                name: g.group.name,
                parent: g.group.parent_id,
                color: g.group.color,
                env_label,
            },
        );
        let mut children: Vec<TreeNode> = g.groups.into_iter().map(|c| group(c, index)).collect();
        children.reserve(g.bookmarks.len());
        for b in g.bookmarks {
            let bid = b.id.clone();
            index.insert(bid.clone(), NodeInfo::Bookmark(b));
            children.push(TreeNode {
                key: bid,
                is_group: false,
                children: Vec::new(),
            });
        }
        TreeNode {
            key: id,
            is_group: true,
            children,
        }
    }
    let mut nodes: Vec<TreeNode> = tree
        .groups
        .into_iter()
        .map(|g| group(g, &mut index))
        .collect();
    nodes.reserve(tree.bookmarks.len());
    for b in tree.bookmarks {
        let bid = b.id.clone();
        index.insert(bid.clone(), NodeInfo::Bookmark(b));
        nodes.push(TreeNode {
            key: bid,
            is_group: false,
            children: Vec::new(),
        });
    }
    (nodes, index)
}

/// What the Recent section is made from: nothing, and no section, while history is off;
/// otherwise the newest quick connects (as many as the history limit keeps) and the newest used
/// bookmarks, each at most as many as the section shows.
pub fn recents_for<E>(
    history_enabled: bool,
    history_max_quick_connect: u32,
    fetch_quick: impl FnOnce(usize) -> Result<Vec<nekoterm_store::history::QuickConnectEntry>, E>,
    fetch_bookmarks: impl FnOnce(usize) -> Result<Vec<BookmarkUse>, E>,
) -> Result<
    (
        Vec<nekoterm_store::history::QuickConnectEntry>,
        Vec<BookmarkUse>,
        bool,
    ),
    E,
> {
    if !history_enabled {
        return Ok((Vec::new(), Vec::new(), false));
    }
    let n = recent::LIMIT.min(history_max_quick_connect as usize);
    Ok((fetch_quick(n)?, fetch_bookmarks(recent::LIMIT)?, true))
}

/// Write folder changes onto the set the settings hold, in one settings update.
/// Write folder changes `ops` (write `batch`) onto the set the settings hold, in one update, if
/// no later write of this window was committed (`commit`: the quit's write is never overwritten
/// by an older one still in flight).
fn write_folder_ops(
    svc: &crate::app::Services,
    commit: &std::sync::Mutex<u64>,
    batch: u64,
    ops: &[(String, bool)],
) -> Result<(), String> {
    crate::main_bounds::commit_if_newer(commit, batch, || {
        svc.store()
            .update_settings(|st| {
                let now = extra_strings(st, ui_keys::EXPANDED_GROUPS);
                let next = crate::folder_open::apply_ops(now, ops);
                st.extra.insert(
                    ui_keys::EXPANDED_GROUPS.to_string(),
                    serde_json::json!(next),
                );
            })
            .map(|_| ())
    })
    .map(|_| ())
    .map_err(|e| describe_store_error(&e))
}

/// The open folders the settings hold (None: the key is absent, none open).
fn stored_folders(s: &nekoterm_store::settings::AppSettings) -> Option<Vec<String>> {
    s.extra
        .contains_key(ui_keys::EXPANDED_GROUPS)
        .then(|| extra_strings(s, ui_keys::EXPANDED_GROUPS))
}

pub fn filter_set(ids: &[String]) -> HashSet<String> {
    ids.iter().cloned().collect()
}

/// Flatten the tree into the visible rows (the sidebar itself goes through `Expansion::rows`).
#[cfg(test)]
pub fn rebuild_rows(
    nodes: &[TreeNode],
    expanded: &HashSet<String>,
    filter: Option<&HashSet<String>>,
) -> Vec<FlatRow> {
    crate::ui::tree::flatten(nodes, expanded, filter)
}

/// The selected key after the rows changed. A row the user chose stays selected while it is
/// shown and is dropped (not replaced) when it is not. An automatic pick (`auto`: the keyboard
/// moved from the search box into the list) follows [`auto_pick_key`], so a search that answers
/// after the move still leaves its first result selected.
pub fn selection_after_rebuild(
    rows: &[FlatRow],
    selected: Option<&str>,
    auto: bool,
) -> Option<String> {
    if auto {
        return auto_pick_key(rows);
    }
    restore_selection(rows, selected).map(|i| rows[i].key.clone())
}

/// The row picked for the user when the keyboard moves into the list: the first bookmark, so
/// Enter opens it (on a search-forced folder it would collapse the folder); the first row when
/// no bookmark is shown.
pub fn auto_pick_key(rows: &[FlatRow]) -> Option<String> {
    rows.iter()
        .find(|r| !r.is_group())
        .or(rows.first())
        .map(|r| r.key.clone())
}

/// Index of the previously selected key after rows changed.
pub fn restore_selection(rows: &[FlatRow], key: Option<&str>) -> Option<usize> {
    let k = key?;
    rows.iter().position(|r| r.key == k)
}

/// (group id, label indented by depth) in tree order; `exclude` removes a group and its subtree.
pub fn group_labels(
    nodes: &[TreeNode],
    index: &HashMap<String, NodeInfo>,
    exclude: Option<&str>,
) -> Vec<(String, String)> {
    fn walk(
        nodes: &[TreeNode],
        index: &HashMap<String, NodeInfo>,
        depth: usize,
        exclude: Option<&str>,
        out: &mut Vec<(String, String)>,
    ) {
        for n in nodes {
            if !n.is_group || Some(n.key.as_str()) == exclude {
                continue;
            }
            let Some(NodeInfo::Group { name, .. }) = index.get(&n.key) else {
                continue;
            };
            out.push((
                n.key.clone(),
                format!("{}{}", "\u{00a0}\u{00a0}".repeat(depth), name),
            ));
            walk(&n.children, index, depth + 1, exclude, out);
        }
    }
    let mut out = Vec::new();
    walk(nodes, index, 0, exclude, &mut out);
    out
}

fn find_group_node<'a>(nodes: &'a [TreeNode], id: &str) -> Option<&'a TreeNode> {
    for n in nodes {
        if !n.is_group {
            continue;
        }
        if n.key == id {
            return Some(n);
        }
        if let Some(f) = find_group_node(&n.children, id) {
            return Some(f);
        }
    }
    None
}

/// Ids of the sibling groups (`group == true`) or bookmarks under `parent`, in display order.
pub fn sibling_order(nodes: &[TreeNode], parent: Option<&str>, group: bool) -> Vec<String> {
    let slice = match parent {
        None => nodes,
        Some(p) => match find_group_node(nodes, p) {
            Some(g) => &g.children,
            None => return Vec::new(),
        },
    };
    slice
        .iter()
        .filter(|n| n.is_group == group)
        .map(|n| n.key.clone())
        .collect()
}

/// `order` with `id` moved by `delta` places; `None` when it cannot move that way.
pub fn move_in_order(order: &[String], id: &str, delta: isize) -> Option<Vec<String>> {
    let i = order.iter().position(|x| x == id)? as isize;
    let j = i + delta;
    if j < 0 || j >= order.len() as isize {
        return None;
    }
    let mut v = order.to_vec();
    v.swap(i as usize, j as usize);
    Some(v)
}

/// Why Move up / Move down are off: the rows shown are not the stored manual order, so a move
/// would reorder rows the person cannot see (audit 5 C1).
const MOVE_OFF_REASON: &str = "off while sorted, filtered or searching";

/// The "Move up" / "Move down" menu items; off, with the reason in the label, while the list is
/// sorted, filtered or searched (`Sidebar::reordering_disabled`: dragging is refused then too).
/// The right-click menu of a bookmark. "New separate connection" (SSH only) sits just above
/// Delete, so the rows people use most keep their places and the one that removes something
/// stays last.
pub(crate) fn bookmark_menu_items(
    kind: &str,
    reordering_disabled: bool,
    ended_here: bool,
) -> Vec<MenuItem> {
    let ok = kind_available(kind);
    let [up, down] = move_items(reordering_disabled);
    // "Connect" opens a new tab, except where this bookmark's own tab is the active one and it has
    // ended: then it replaces that tab, and "Connect in new tab" is the way to keep it (B4-5).
    let mut items = vec![
        MenuItem::new(
            "connect",
            if ended_here {
                "Connect (replaces the ended tab)"
            } else {
                "Connect"
            },
        )
        .enabled(ok),
    ];
    if ended_here {
        items.push(MenuItem::new("connect_tab", "Connect in new tab").enabled(ok));
    }
    items.extend([
        // The Server view of the left panel; the Files pane of a tab is the "Open files as a pane"
        // action (B4-3).
        MenuItem::new("open_files", "Open files").enabled(kind == "ssh"),
        MenuItem::new("edit", "Edit...").separator(),
        MenuItem::new("env_label", "Environment label..."),
        MenuItem::new("duplicate", "Duplicate"),
        MenuItem::new("move_to", "Move to group..."),
        up,
        down,
    ]);
    if kind == "ssh" {
        items.push(MenuItem::new("connect_fresh", "New separate connection").separator());
    }
    items.push(MenuItem::new("delete", "Delete...").danger().separator());
    items
}

pub fn move_items(reordering_disabled: bool) -> [MenuItem; 2] {
    let item = |id: &str, label: &str| {
        if reordering_disabled {
            MenuItem::new(id, format!("{label} ({MOVE_OFF_REASON})")).disabled()
        } else {
            MenuItem::new(id, label)
        }
    };
    [item("up", "Move up"), item("down", "Move down")]
}

/// The right-click menu of a group row (`Sidebar::open_menu_for`).
pub(crate) fn group_menu_items(reordering_disabled: bool) -> Vec<MenuItem> {
    let [up, down] = move_items(reordering_disabled);
    vec![
        MenuItem::new("new_bookmark", "New bookmark here..."),
        MenuItem::new("new_group", "New subgroup..."),
        MenuItem::new("rename", "Rename..."),
        MenuItem::new("env_label", "Environment label...").separator(),
        MenuItem::new("move_to", "Move to group..."),
        up,
        down,
        MenuItem::new("delete", "Delete...").danger().separator(),
    ]
}

/// Does a click on a row of the SSH Config list connect? Only the first click of a run does: the
/// second click of a double-click (the way a bookmark opens) is the same activation, so it must not
/// open a second connection (scrub 3 B1-2).
pub(crate) fn ssh_row_click_connects(click_count: usize) -> bool {
    click_count <= 1
}

/// The right-click menu of a host from the SSH config list (`Sidebar::open_ssh_menu`).
pub(crate) fn ssh_config_menu_items() -> Vec<MenuItem> {
    vec![
        MenuItem::new("ssh_connect", "Connect"),
        MenuItem::new("ssh_import_one", "Import as bookmark..."),
    ]
}
/// What a search leaves on screen besides its rows (audit 5 C3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchNote {
    /// The store could not answer: no hits, and the list says so instead of "No matches".
    Failed,
    /// The store stopped at the limit: more rows match than are shown.
    Capped,
}

/// The state a finished search leaves: the hits for the query (empty when it failed, so the
/// previous query's hits are never shown under this one) and the note to draw.
pub fn search_state<E>(
    asked: &str,
    r: Result<Vec<String>, E>,
    limit: usize,
) -> ((String, HashSet<String>), Option<SearchNote>) {
    let (ids, note) = match r {
        Ok(ids) => {
            // The store was asked for one more than limit: that one only proves there are more.
            let capped = ids.len() > limit;
            let mut ids = ids;
            ids.truncate(limit);
            (ids, capped.then_some(SearchNote::Capped))
        }
        Err(_) => (Vec::new(), Some(SearchNote::Failed)),
    };
    ((asked.to_string(), filter_set(&ids)), note)
}

/// The line above the rows for `note`.
pub fn search_note_text(note: SearchNote, limit: usize) -> String {
    match note {
        SearchNote::Failed => "The search failed".to_string(),
        SearchNote::Capped => format!("Search stopped at {limit} matches"),
    }
}

/// What a Recent edit (remove one, clear all) does when its write finished: toast the error, and
/// tell the other windows (their Recent lists read the same store) whenever the write ran, also
/// when it failed half way (audit 5 C2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecentWriteEffects {
    pub toast_error: bool,
    pub tell_other_windows: bool,
}

pub fn recent_write_effects<E>(r: &Option<Result<(), E>>) -> RecentWriteEffects {
    RecentWriteEffects {
        toast_error: matches!(r, Some(Err(_))),
        tell_other_windows: r.is_some(),
    }
}

/// Closing the filter bar puts the view back to the stored order: whether anything was set
/// (a protocol or tag filter, or a sort) that the close has to reset (audit 5 C8).
pub fn closing_filter_bar_resets(
    protocol: ProtocolFilter,
    tag: Option<&str>,
    sort: SortMode,
) -> bool {
    protocol != ProtocolFilter::All || tag.is_some() || sort != SortMode::Manual
}

/// What reading `~/.ssh/config` gave: its hosts, and the reason when it could not be read (the
/// section shows the reason, not nothing: audit 5 C4).
pub fn ssh_config_read<T, E: std::fmt::Display>(r: Result<Vec<T>, E>) -> (Vec<T>, Option<String>) {
    match r {
        Ok(hosts) => (hosts, None),
        Err(e) => (Vec::new(), Some(e.to_string())),
    }
}

/// The line the SSH Config section shows when the file could not be read: the system's own reason
/// (the text after the last ": "), so a long path does not push it out of the row. The whole
/// reason is the row's tooltip.
pub fn ssh_config_error_text(why: &str) -> String {
    let reason = why.rsplit_once(": ").map_or(why, |(_, r)| r);
    format!("SSH Config could not be read: {reason}")
}

/// The group a "new bookmark" should land in, given the selected row.
pub fn new_item_group(info: Option<&NodeInfo>, key: Option<&str>) -> Option<String> {
    match info {
        Some(NodeInfo::Group { .. }) => key.map(str::to_string),
        Some(NodeInfo::Bookmark(b)) => b.group_id.clone(),
        None => None,
    }
}

/// Where the header's "+ > New bookmark" puts the new bookmark: the folder of the selected row
/// (which may be scrolled away or a search pick), or the top level. Decided once, when the menu
/// opens, by [`new_bookmark_place`]; the menu's label ([`add_menu_items`]) and the action both
/// read this value, so what the menu says is where the bookmark goes (audit 2 J8).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NewBookmarkPlace {
    /// The folder's id; None: the top level.
    pub group_id: Option<String>,
    /// The folder's name as the sidebar shows it (None at the top level).
    pub group_name: Option<String>,
}

/// The one rule for [`NewBookmarkPlace`]: the selected row's folder ([`new_item_group`]) with its
/// name. A selection whose row is gone, or a folder the index no longer has, is the top level.
pub fn new_bookmark_place<'a>(
    selected: Option<&str>,
    info: impl Fn(&str) -> Option<&'a NodeInfo>,
) -> NewBookmarkPlace {
    let group_id = new_item_group(selected.and_then(&info), selected);
    let group_name = group_id.as_deref().and_then(|g| match info(g) {
        Some(NodeInfo::Group { name, .. }) => Some(name.clone()),
        _ => None,
    });
    match group_name {
        Some(name) => NewBookmarkPlace {
            group_id,
            group_name: Some(name),
        },
        None => NewBookmarkPlace::default(),
    }
}

/// Does `place` still say what is there: its folder exists, under the name the menu shows (the
/// top level always does)? A menu naming a place that does not is closed on reload, and the
/// action drops a folder that is gone (audit 2 J8 review).
pub fn place_still_holds<'a>(
    place: &NewBookmarkPlace,
    info: impl Fn(&str) -> Option<&'a NodeInfo>,
) -> bool {
    match place.group_id.as_deref() {
        None => true,
        Some(g) => matches!(
            info(g),
            Some(NodeInfo::Group { name, .. }) if Some(name) == place.group_name.as_ref()
        ),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dragged {
    Bookmark(String),
    Group(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DropPlan {
    Bookmark {
        id: String,
        parent: Option<String>,
        order: Vec<String>,
        needs_move: bool,
    },
    Group {
        id: String,
        parent: Option<String>,
        position: Option<usize>,
    },
}

/// What to write to the store for a drop. A bookmark dropped before a *group* row (or a
/// group before a bookmark) just goes to the end of its kind in the target parent.
pub fn plan_drop(
    nodes: &[TreeNode],
    dragged: &Dragged,
    target: &DropTarget,
    current_parent: Option<&str>,
) -> DropPlan {
    let parent = target.parent.as_deref();
    match dragged {
        Dragged::Bookmark(id) => {
            let mut order: Vec<String> = sibling_order(nodes, parent, false)
                .into_iter()
                .filter(|b| b != id)
                .collect();
            let at = target
                .before
                .as_ref()
                .and_then(|b| order.iter().position(|x| x == b));
            match at {
                Some(i) => order.insert(i, id.clone()),
                None => order.push(id.clone()),
            }
            DropPlan::Bookmark {
                id: id.clone(),
                parent: target.parent.clone(),
                order,
                needs_move: current_parent != parent,
            }
        }
        Dragged::Group(id) => {
            let siblings: Vec<String> = sibling_order(nodes, parent, true)
                .into_iter()
                .filter(|g| g != id)
                .collect();
            let position = target
                .before
                .as_ref()
                .and_then(|b| siblings.iter().position(|x| x == b));
            DropPlan::Group {
                id: id.clone(),
                parent: target.parent.clone(),
                position,
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Zone {
    Before,
    After,
    Inside,
}

/// The visual zone matching `tree::drop_target`'s rules.
pub fn zone_for(y_fraction: f32, is_group: bool) -> Zone {
    let y = y_fraction.clamp(0.0, 1.0);
    if y < 0.25 || (!is_group && y < 0.5) {
        Zone::Before
    } else if y > 0.75 || !is_group {
        Zone::After
    } else {
        Zone::Inside
    }
}

/// Row index and fraction inside the row for a pointer y, given the list top and scroll offset.
pub fn row_at(
    pointer_y: f32,
    list_top: f32,
    scroll_offset_y: f32,
    row_height: f32,
    rows: usize,
) -> Option<(usize, f32)> {
    let rel = pointer_y - list_top - scroll_offset_y;
    if rel < 0.0 {
        return None;
    }
    let ix = (rel / row_height) as usize;
    if ix >= rows {
        return None;
    }
    Some((ix, (rel / row_height).fract()))
}

pub fn duplicate_title(title: &str) -> String {
    format!("{title} (copy)")
}

// ==================================================================== the view

struct Loaded {
    nodes: Arc<Vec<TreeNode>>,
    index: Arc<HashMap<String, NodeInfo>>,
    /// Merged Recent items computed once at reload time (raw `when_ms` is formatted per draw);
    /// empty when history is off.
    merged_recents: Arc<Vec<recent::Item>>,
    history_on: bool,
    layouts: Vec<SavedLayout>,
    /// Discovered `~/.ssh/config` hosts not yet saved as bookmarks.
    ssh_hosts: Arc<Vec<nekoterm_core::ssh::HostSummary>>,
    /// Why `~/.ssh/config` could not be read (a missing file is not an error): the section then
    /// says so instead of vanishing (audit 5 C4).
    ssh_config_error: Option<String>,
}

#[derive(Clone)]
enum MenuTarget {
    /// The header's "+": a new bookmark in the place the menu names (fixed when it opened), or
    /// a new top-level group.
    Add(NewBookmarkPlace),
    Bookmark(String),
    Group(String),
    SshConfig(nekoterm_core::ssh::HostSummary),
}

#[derive(Clone)]
struct DragPayload {
    key: String,
    label: String,
}

struct DragGhost {
    label: String,
    palette: Palette,
}

impl Render for DragGhost {
    fn render(&mut self, _w: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(8.0))
            .py(px(3.0))
            .rounded(px(R_CONTROL))
            .bg(hsla(self.palette.accent))
            .text_color(hsla(self.palette.accent_text))
            .text_size(px(T_SMALL))
            .child(self.label.clone())
    }
}

#[derive(Clone, Debug, PartialEq)]
struct DropHint {
    index: usize,
    zone: Zone,
    target: DropTarget,
}

pub struct Sidebar {
    focus: FocusHandle,
    search: Entity<TextField>,
    _search_sub: Subscription,
    loaded: Option<Loaded>,
    /// Counts the trees applied, so what is worked out from the tree can tell it changed.
    tree_gen: u64,
    load_gen: u64,
    /// The folders' expansion as shown: the user's own (`Expansion::user`, always set from
    /// `folders.shown()`, never changed on its own) and the search's forced view of it.
    expansion: Expansion,
    /// Which folders are open, app-wide, and this window's changes on top: the one owner of the
    /// open set (`folder_open::FolderOpen`: written as per-folder changes, never the whole set).
    folders: crate::folder_open::FolderOpen,
    /// Numbers the writes of folder changes.
    folders_batch: u64,
    /// The last folder write committed (`write_folder_ops`).
    folders_commit: Arc<std::sync::Mutex<u64>>,
    expanded_initialised: bool,
    expanded_save_gen: u64,
    query: String,
    search_gen: u64,
    /// The search whose result is applied (`search_gen` while none is running).
    search_done_gen: u64,
    /// This window's chrome and ground opacity (sidebar_palette), set by its root.
    see_through: Option<(f32, f32)>,
    /// The applied search result: the query it answers and its matches.
    search_hits: Option<(String, HashSet<String>)>,
    /// What the applied search says besides its rows (it failed; it stopped at the limit).
    search_note: Option<SearchNote>,
    /// The row picked for the user when the keyboard moved from the search box into the list.
    /// While `selected_key` still equals it and a search is running, the pick follows the first
    /// row; the search's result moves it to the first result and makes it an ordinary selection.
    /// A row the user chooses clears it.
    auto_pick: Option<String>,
    /// Enter was pressed on the automatic pick while search `n` was still running: open the
    /// first result when that search answers, if the list still has the keyboard. Dropped by
    /// any other key, a click, a query change, Esc in the search box and focus leaving the list.
    enter_after_search: Option<u64>,
    /// The window the sidebar is in (to check, when a search answers, that the list still has
    /// the keyboard).
    window: gpui::AnyWindowHandle,
    _blur_sub: Subscription,
    filter_bar_open: bool,
    protocol_filter: ProtocolFilter,
    tag_filter: Option<String>,
    sort_mode: SortMode,
    rows: Arc<Vec<FlatRow>>,
    selected_key: Option<String>,
    scroll: UniformListScrollHandle,
    recent_scroll: UniformListScrollHandle,
    ssh_scroll: UniformListScrollHandle,
    list_bounds: Rc<Cell<Bounds<Pixels>>>,
    menu: Option<(Entity<ContextMenu>, MenuTarget, Subscription)>,
    /// When and where a click outside last closed the "+" menu: a click on "+" itself closes it,
    /// and must not open it again straight away.
    add_menu_dismissed: Option<(std::time::Instant, Point<Pixels>)>,
    /// Where the header's "+" was last painted: the menu opens under it.
    add_btn_bounds: Rc<Cell<Bounds<Pixels>>>,
    hint: Option<DropHint>,
    /// The Recent connections section is expanded.
    recent_open: bool,
    /// Boundary-scheduled redraw timer for relative timestamps in Recent.
    recent_timer: Option<gpui::Task<()>>,
    /// The saved Layouts section is expanded.
    layouts_open: bool,
    /// The discovered SSH Config section is expanded (collapsed by default).
    /// The user's own choice for the SSH Config list; `None`: the default (open on the first-run
    /// screen, closed otherwise; `ssh_config_list_open`).
    ssh_config_open: Option<bool>,
    /// Shown above the Files view (Show = Both): the welcome is one line, not a page.
    compact: bool,
    /// Why "+ Save" (save the current tab as a layout) is off: the active tab cannot be saved
    /// (`root::tab_menu::tmux_window_copy_refusal`). Set by the window before each draw.
    save_layout_refusal: Option<&'static str>,
    /// The bookmark whose tab is the active one and has ended or failed: its "Connect" replaces
    /// that tab, so its menu also offers "Connect in new tab" (B4-5). Pushed by the root.
    ended_active_bookmark: Option<String>,
    /// Which parts are drawn: all, the bookmark list without Recent, or Recent alone (the left
    /// panel's rail shows Bookmarks and Recent as views of their own).
    part: crate::left_panel::SidebarPart,
    /// Cached parsed environment labels keyed by the `AppSettings` Arc so `virtual_list`
    /// never re-parses JSON per draw.
    label_cache: Option<(
        Arc<nekoterm_store::settings::AppSettings>,
        Arc<Vec<nekoterm_store::env_label::EnvLabel>>,
    )>,
}

impl EventEmitter<AppRequest> for Sidebar {}

impl Focusable for Sidebar {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Sidebar {
    /// The palette this sidebar draws with (see sidebar_palette).
    fn pal(&self, cx: &gpui::App) -> Palette {
        sidebar_palette(self.see_through, palette::current(cx))
    }

    /// The root of this sidebar's window says how see-through the window is. Redraws on a change.
    pub fn set_see_through(&mut self, chrome: f32, ground: f32, cx: &mut Context<Self>) {
        if self.see_through != Some((chrome, ground)) {
            self.see_through = Some((chrome, ground));
            cx.notify();
        }
    }

    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Sidebar {
        let search = cx.new(|cx| {
            TextField::new("sidebar-search", cx)
                .placeholder("Search bookmarks")
                // Room on the right for the filter button drawn inside the box.
                .with_padding(6.0, 26.0)
        });
        let sub = cx.subscribe_in(
            &search,
            window,
            |this, _f, ev: &FieldEvent, window, cx| match ev {
                FieldEvent::Changed => this.query_changed(cx),
                FieldEvent::Cancel => {
                    this.enter_after_search = None;
                    this.search.update(cx, |f, cx| f.clear(cx));
                    this.query_changed(cx);
                    window.focus(&this.focus);
                }
                FieldEvent::Submit => this.focus_list_first(window, cx),
            },
        );
        let focus = cx.focus_handle().tab_stop(true);
        let blur_sub = cx.on_focus_out(&focus, window, |this, _ev, _window, _cx| {
            this.enter_after_search = None;
        });
        let mut s = Sidebar {
            focus,
            window: window.window_handle(),
            _blur_sub: blur_sub,
            search,
            _search_sub: sub,
            loaded: None,
            tree_gen: 0,
            load_gen: 0,
            expansion: Expansion::default(),
            folders: Default::default(),
            folders_batch: 0,
            folders_commit: Default::default(),
            expanded_initialised: false,
            expanded_save_gen: 0,
            query: String::new(),
            search_gen: 0,
            search_done_gen: 0,
            see_through: None,
            search_hits: None,
            search_note: None,
            auto_pick: None,
            enter_after_search: None,
            filter_bar_open: false,
            protocol_filter: ProtocolFilter::All,
            tag_filter: None,
            sort_mode: SortMode::Manual,
            rows: Arc::new(Vec::new()),
            selected_key: None,
            scroll: UniformListScrollHandle::new(),
            recent_scroll: UniformListScrollHandle::new(),
            ssh_scroll: UniformListScrollHandle::new(),
            list_bounds: Rc::new(Cell::new(Bounds::default())),
            menu: None,
            add_menu_dismissed: None,
            add_btn_bounds: Rc::new(Cell::new(Bounds::default())),
            hint: None,
            recent_open: true,
            recent_timer: None,
            layouts_open: true,
            ssh_config_open: None,
            compact: false,
            save_layout_refusal: None,
            ended_active_bookmark: None,
            part: crate::left_panel::SidebarPart::Full,
            label_cache: None,
        };
        if services(cx).is_some() {
            s.reload(cx);
        }
        s
    }

    pub fn menu_open(&self) -> bool {
        self.menu.is_some()
    }

    /// Close an open context menu without taking an action (called by `Root` when the sidebar
    /// hides or an overlay opens above it).
    pub fn dismiss_menu(&mut self) -> bool {
        self.menu.take().is_some()
    }

    pub fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.enter_after_search = None;
        self.search.update(cx, |f, cx| {
            f.select_all(cx);
            f.focus(window);
        });
    }

    /// The keyboard is inside the sidebar (the list or the search box).
    pub fn has_focus(&self, window: &Window, cx: &gpui::App) -> bool {
        self.focus.contains_focused(window, cx)
            || self
                .search
                .read(cx)
                .focus_handle(cx)
                .contains_focused(window, cx)
    }

    fn focus_list_first(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // While a search runs the rows are the previous results: a row selected among them is
        // not what the new query is looking for, so the pick starts over (and follows the
        // first row until the answer).
        if self.selected_key.is_none() || self.selection_is_auto() || self.search_pending() {
            self.selected_key = auto_pick_key(&self.rows);
            self.auto_pick = self.selected_key.clone();
        }
        window.focus(&self.focus);
        cx.notify();
    }

    // ------------------------------------------------------------------ loading

    /// Reload groups and bookmarks (background), keeping selection and scroll.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        crate::stats::trace("sidebar-reload-start");
        self.load_gen += 1;
        let g = self.load_gen;
        let app_settings = settings(cx);
        let history_enabled = app_settings.history_enabled;
        let history_max_quick_connect = app_settings.history_max_quick_connect;
        with_store(
            cx,
            move |svc| -> Result<_, StoreError> {
                let tree = svc.store().tree()?;
                let (nodes, index) = build_nodes(tree);
                let (recents, used, history_on) = recents_for(
                    history_enabled,
                    history_max_quick_connect,
                    |n| svc.store().recent_quick_connects(n),
                    |n| {
                        let summaries = svc.store().recent_bookmarks(n)?;
                        let ids: Vec<String> = summaries.iter().map(|s| s.id.clone()).collect();
                        let by_id = svc.store().get_bookmarks(&ids)?;
                        let mut out = Vec::with_capacity(summaries.len());
                        for summary in summaries {
                            // Deleted since the list was read: not listed.
                            if let Some(b) = by_id.get(&summary.id) {
                                out.push(BookmarkUse {
                                    dest: recent::destination_of_bookmark(b),
                                    summary,
                                });
                            }
                        }
                        Ok(out)
                    },
                )?;
                let merged_recents = if history_on {
                    recent::merge(&used, &recents, 0, recent::LIMIT, |id| {
                        index.contains_key(id)
                    })
                } else {
                    Vec::new()
                };
                let layouts = svc.store().list_layouts()?;
                let (raw_ssh_hosts, ssh_config_error) = ssh_config_read(
                    nekoterm_core::ssh::SshConfig::load_default_cached().map(|c| c.list_hosts()),
                );
                let ssh_hosts = unbookmarked_from_index(&raw_ssh_hosts, &index);
                Ok((
                    nodes,
                    index,
                    merged_recents,
                    history_on,
                    layouts,
                    (ssh_hosts, ssh_config_error),
                ))
            },
            move |this, r, cx| {
                if g != this.load_gen {
                    return;
                }
                match r {
                    Some(Ok((
                        nodes,
                        index,
                        merged_recents,
                        history_on,
                        layouts,
                        (ssh_hosts, ssh_config_error),
                    ))) => {
                        if !this.expanded_initialised {
                            this.expanded_initialised = true;
                            let s = settings(cx);
                            this.folders.on_read(stored_folders(&s), None);
                            this.expansion.set_user(this.folders.shown());
                        }
                        this.tree_gen += 1;
                        this.loaded = Some(Loaded {
                            nodes: Arc::new(nodes),
                            index: Arc::new(index),
                            merged_recents: Arc::new(merged_recents),
                            history_on,
                            layouts,
                            ssh_hosts: Arc::new(ssh_hosts),
                            ssh_config_error,
                        });
                        this.rebuild(cx);
                        // An open "+" menu naming a folder that is gone or renamed is closed:
                        // its label and its action must still agree with the folders there are.
                        if let Some((_, MenuTarget::Add(place), _)) = &this.menu
                            && !place_still_holds(place, |k| this.info(k))
                        {
                            this.menu = None;
                            cx.notify();
                        }
                        this.schedule_recent_tick(cx);
                        if !this.query.is_empty() {
                            this.run_search(cx);
                        }
                    }
                    Some(Err(e)) => cx.emit(AppRequest::Toast(
                        ToastLevel::Error,
                        describe_store_error(&e),
                    )),
                    None => {}
                }
            },
        );
    }

    fn has_active_filter(&self) -> bool {
        self.protocol_filter != ProtocolFilter::All || self.tag_filter.is_some()
    }

    fn reordering_disabled(&self) -> bool {
        self.search_hits.is_some() || self.has_active_filter() || self.sort_mode != SortMode::Manual
    }

    /// The note of the applied search, while it is the answer to what is typed (a search that
    /// is running now has not answered yet: the note of the one before is not drawn).
    fn shown_search_note(&self) -> Option<SearchNote> {
        if self.search_pending() {
            None
        } else {
            self.search_note
        }
    }

    fn show_filter_bar(&self) -> bool {
        self.filter_bar_open || self.has_active_filter()
    }

    fn toggle_filter_bar(&mut self, cx: &mut Context<Self>) {
        if self.show_filter_bar() {
            // Closing the bar puts the list back to the stored order: the sort chips are in the
            // bar, so a sort left on would be invisible (audit 5 C8).
            self.filter_bar_open = false;
            if closing_filter_bar_resets(
                self.protocol_filter,
                self.tag_filter.as_deref(),
                self.sort_mode,
            ) {
                self.protocol_filter = ProtocolFilter::All;
                self.tag_filter = None;
                self.sort_mode = SortMode::Manual;
                self.rebuild(cx);
                return;
            }
        } else {
            self.filter_bar_open = true;
        }
        cx.notify();
    }

    fn set_protocol_filter(&mut self, filter: ProtocolFilter, cx: &mut Context<Self>) {
        if self.protocol_filter != filter {
            self.protocol_filter = filter;
            self.rebuild(cx);
        }
    }

    fn toggle_tag_filter(&mut self, tag: String, cx: &mut Context<Self>) {
        let key = tag.trim().to_lowercase();
        if key.is_empty()
            || self
                .tag_filter
                .as_deref()
                .is_some_and(|cur| cur.trim().to_lowercase() == key)
        {
            self.tag_filter = None;
        } else {
            self.tag_filter = Some(key);
        }
        self.rebuild(cx);
    }

    fn set_sort_mode(&mut self, mode: SortMode, cx: &mut Context<Self>) {
        if self.sort_mode != mode {
            self.sort_mode = mode;
            self.rebuild(cx);
        }
    }

    fn clear_filters(&mut self, cx: &mut Context<Self>) {
        self.protocol_filter = ProtocolFilter::All;
        self.tag_filter = None;
        self.sort_mode = SortMode::Manual;
        self.rebuild(cx);
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        self.rebuild_with(false, cx);
    }

    /// Rebuild the rows; `search_result`: a search's result is being applied.
    fn rebuild_with(&mut self, search_result: bool, cx: &mut Context<Self>) {
        self.hint = None;
        let Some(l) = &self.loaded else { return };
        let nodes = sort_tree_nodes(&l.nodes, &l.index, self.sort_mode);
        let eff_filter = combined_filter(
            &l.index,
            self.search_hits.as_ref().map(|(_, h)| h),
            self.protocol_filter,
            self.tag_filter.as_deref(),
        );
        let id = filter_id(
            self.search_hits.as_ref().map(|(q, _)| q.as_str()),
            self.protocol_filter,
            self.tag_filter.as_deref(),
        );
        let rows = self
            .expansion
            .rows(&nodes, eff_filter.as_ref().map(|f| (id.as_str(), f)));
        // The automatic pick follows the first row only while a search is replacing the rows it
        // was picked from; once the result is applied (or with no search running: a reload, a
        // sort or filter change) it is an ordinary selection.
        let follow = self.selection_is_auto() && (search_result || self.search_pending());
        self.selected_key = selection_after_rebuild(&rows, self.selected_key.as_deref(), follow);
        self.auto_pick = if follow && !search_result {
            self.selected_key.clone()
        } else {
            None
        };
        crate::stats::trace(&format!("sidebar-rows-ready {}", rows.len()));
        self.rows = Arc::new(rows);
        cx.notify();
    }

    fn query_changed(&mut self, cx: &mut Context<Self>) {
        let q = self.search.read(cx).text().trim().to_string();
        if q == self.query {
            return;
        }
        self.enter_after_search = None;
        self.query = q;
        if self.query.is_empty() {
            self.search_gen += 1;
            self.search_hits = None;
            self.search_note = None;
            self.rebuild(cx);
        } else {
            self.run_search(cx);
        }
    }

    fn run_search(&mut self, cx: &mut Context<Self>) {
        crate::stats::trace(&format!("search-start {}", self.query));
        self.search_gen += 1;
        let g = self.search_gen;
        // A waiting Enter is always for the current query (a query change drops it), so a
        // re-run of the same search (a reload) carries it over.
        if self.enter_after_search.is_some() {
            self.enter_after_search = Some(g);
        }
        let q = self.query.clone();
        let asked = q.clone();
        with_store(
            cx,
            move |svc| svc.store().search_bookmark_ids(&q, Some(SEARCH_LIMIT + 1)),
            move |this, r, cx| {
                if g != this.search_gen {
                    return;
                }
                this.search_done_gen = g;
                let enter = this.enter_after_search.take() == Some(g);
                if let Some(r) = r {
                    let failed = r.as_ref().err().map(describe_store_error);
                    let (hits, note) = search_state(&asked, r, SEARCH_LIMIT);
                    this.search_hits = Some(hits);
                    this.search_note = note;
                    // A failed search shows no rows (not the previous query's) and says
                    // so in the list; the toast keeps the reason.
                    if let Some(msg) = failed {
                        cx.emit(AppRequest::Toast(ToastLevel::Error, msg));
                    }
                    this.rebuild_with(true, cx);
                    // The automatic pick is now the first result; a row the user chose is
                    // still selected only if the results show it.
                    if enter
                        && this.list_has_keyboard(cx)
                        && let Some(k) = this.selected_key.clone()
                    {
                        this.activate(&k, true, cx);
                    }
                } else {
                    // No answer (the store is gone): the rows of the query before must not stay
                    // under this one.
                    let (hits, note) = search_state::<()>(&asked, Err(()), SEARCH_LIMIT);
                    this.search_hits = Some(hits);
                    this.search_note = note;
                    this.rebuild_with(true, cx);
                }
            },
        );
    }

    /// The user opens or closes folder `key` here, as shown. When that changes the user's own
    /// expansion, it is a change of that folder (`folder_open::FolderOpen`), written by
    /// `save_expanded_later` onto what the settings hold; closing a folder only a search opened
    /// changes nothing saved (`Expansion::set` false) and sends nothing, so it can never close
    /// the folder on disk that another window opened. True when there is a change to write.
    fn set_folder_open(&mut self, key: &str, open: bool) -> bool {
        let changed = self.expansion.set(key, open);
        if changed {
            self.folders.set(key, open);
        }
        self.expansion.set_user(self.folders.shown());
        changed
    }

    /// The settings were read again (`read_gen`: the generation the read started at): the open
    /// folders follow what they hold (another window's changes), with this window's changes the
    /// read does not carry yet kept on top.
    pub fn on_settings(
        &mut self,
        s: &nekoterm_store::settings::AppSettings,
        read_gen: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        if !self.expanded_initialised {
            return;
        }
        if self.folders.on_read(stored_folders(s), read_gen) {
            self.expansion.set_user(self.folders.shown());
            self.rebuild(cx);
        }
    }

    /// Write this window's folder changes (never its whole set: each change is applied to the
    /// set the settings hold in the same update, so other windows' changes stay).
    fn save_expanded_later(&mut self, cx: &mut Context<Self>) {
        self.expanded_save_gen += 1;
        let g = self.expanded_save_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(EXPANDED_SAVE_DELAY).await;
            let _ = this.update(cx, |this, cx| {
                if g != this.expanded_save_gen {
                    return;
                }
                this.folders_batch += 1;
                let batch = this.folders_batch;
                let ops = this.folders.take_batch(batch);
                if ops.is_empty() {
                    return;
                }
                let commit = this.folders_commit.clone();
                with_store(
                    cx,
                    move |svc| write_folder_ops(svc, &commit, batch, &ops),
                    move |this: &mut Sidebar, r, cx| {
                        let res = r.unwrap_or_else(|| Err("no store".to_string()));
                        // The first read that carries the write: the one asked for now.
                        let fresh = if res.is_ok() {
                            crate::window_hub::reload_after_write(cx)
                        } else {
                            0
                        };
                        let ok_now = res.is_ok();
                        let failures = this.folders.landed(batch, ok_now, fresh);
                        if let Err(why) = res {
                            eprintln!("nekoterm: could not save the open folders: {why}");
                            if failures == crate::folder_open::WRITE_TRIES {
                                this.toast(
                                    cx,
                                    ToastLevel::Warning,
                                    format!(
                                        "Which folders are open could not be saved: {why} It is tried again."
                                    ),
                                );
                            }
                        }
                        // Changes made while it was in flight go now; a failed write is sent again
                        // by itself (and at quit).
                        if ok_now && this.folders.waiting() {
                            this.save_expanded_later(cx);
                        } else if let Some(wait) = this.folders.retry_delay() {
                            cx.spawn(async move |this, cx| {
                                cx.background_executor().timer(wait).await;
                                let _ = this.update(cx, |this, cx| this.save_expanded_later(cx));
                            })
                            .detach();
                        }
                    },
                );
            });
        })
        .detach();
    }

    /// At quit: this window's folder changes not on disk yet are written now (one settings
    /// update, the changes applied to what the settings hold).
    pub fn flush_folders_now(&mut self, cx: &gpui::App) {
        let Some(svc) = crate::app::services(cx) else {
            return;
        };
        self.folders_batch += 1;
        let batch = self.folders_batch;
        let ops = self.folders.take_for_quit(batch);
        if ops.is_empty() {
            return;
        }
        if let Err(why) = write_folder_ops(&svc, &self.folders_commit, batch, &ops) {
            eprintln!("nekoterm: could not save the open folders at quit: {why}");
        }
    }

    // ------------------------------------------------------------- helpers

    /// Which tree is loaded (0: none yet); it changes whenever a tree is applied.
    pub fn tree_gen(&self) -> u64 {
        self.tree_gen
    }

    /// The environment of a bookmark from the loaded tree (`None` before the tree is loaded or
    /// when the bookmark is gone).
    pub fn env_of(&self, bookmark_id: &str) -> Option<BookmarkEnv> {
        bookmark_env(&self.loaded.as_ref()?.index, bookmark_id)
    }

    /// The labels of a folder and its ancestors, nearest first; `None` before the tree is loaded.
    pub fn folder_labels_of(&self, group: Option<&str>) -> Option<Vec<Option<String>>> {
        Some(folder_labels(&self.loaded.as_ref()?.index, group))
    }

    fn info(&self, key: &str) -> Option<&NodeInfo> {
        self.loaded.as_ref()?.index.get(key)
    }

    fn selected_index(&self) -> Option<usize> {
        restore_selection(&self.rows, self.selected_key.as_deref())
    }

    /// The selection is the automatic pick, not a row the user chose.
    fn selection_is_auto(&self) -> bool {
        self.auto_pick.is_some() && self.auto_pick == self.selected_key
    }

    /// The list has the keyboard now (false when the window cannot be read, e.g. mid-update).
    fn list_has_keyboard(&self, cx: &mut Context<Self>) -> bool {
        let focus = self.focus.clone();
        cx.update_window(self.window, |_, window, _| focus.is_focused(window))
            .unwrap_or(false)
    }

    /// A search was started for the current query and has not answered yet.
    fn search_pending(&self) -> bool {
        !self.query.is_empty() && self.search_done_gen != self.search_gen
    }

    fn select_index(&mut self, i: usize, cx: &mut Context<Self>) {
        if let Some(r) = self.rows.get(i) {
            self.auto_pick = None;
            self.selected_key = Some(r.key.clone());
            scroll_to(&self.scroll, i);
            cx.notify();
        }
    }

    fn toggle(&mut self, key: &str, open: Option<bool>, cx: &mut Context<Self>) {
        crate::stats::trace("sidebar-toggle");
        // As shown (a folder only a search opened counts as open): closing it changes nothing
        // saved, so nothing is written (`set_folder_open`).
        let want = open.unwrap_or_else(|| !self.expansion.open(key).is_open());
        let changed = self.set_folder_open(key, want);
        self.rebuild(cx);
        // Closing a search-forced folder changes nothing saved: no write of this window's copy.
        if changed {
            self.save_expanded_later(cx);
        }
    }

    fn toast(&self, cx: &mut Context<Self>, level: ToastLevel, msg: impl Into<String>) {
        cx.emit(AppRequest::Toast(level, msg.into()));
    }

    /// Run a store job; errors become toasts, success calls `ok`.
    fn store_op<T: Send + 'static>(
        &mut self,
        cx: &mut Context<Self>,
        work: impl FnOnce(&Services) -> Result<T, StoreError> + Send + 'static,
        ok: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) {
        with_store(cx, work, move |this, r, cx| match r {
            Some(Ok(v)) => ok(this, v, cx),
            Some(Err(e)) => cx.emit(AppRequest::Toast(
                ToastLevel::Error,
                describe_store_error(&e),
            )),
            None => {}
        });
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        cx.emit(AppRequest::BookmarksChanged);
        self.reload(cx);
    }

    // --------------------------------------------------------------- activation

    fn activate(&mut self, key: &str, new_tab: bool, cx: &mut Context<Self>) {
        match self.info(key).cloned() {
            Some(NodeInfo::Bookmark(b)) => {
                if kind_available(&b.kind) {
                    cx.emit(AppRequest::Connect {
                        bookmark_id: b.id,
                        new_tab,
                    });
                } else {
                    self.toast(
                        cx,
                        ToastLevel::Info,
                        format!("{} sessions are not supported by this version.", b.kind),
                    );
                }
            }
            Some(NodeInfo::Group { .. }) => self.toggle(key, None, cx),
            None => {}
        }
    }

    fn row_clicked(
        &mut self,
        key: String,
        clicks: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus);
        self.auto_pick = None;
        self.enter_after_search = None;
        self.selected_key = Some(key.clone());
        let is_group = self
            .rows
            .iter()
            .find(|r| r.key == key)
            .is_some_and(FlatRow::is_group);
        if is_group {
            if clicks == 1 {
                self.toggle(&key, None, cx);
            }
        } else if clicks >= 2 {
            self.activate(&key, true, cx);
        }
        cx.notify();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let m = ks.modifiers;
        self.enter_after_search = None;
        if m.control && !m.shift && !m.alt || m.platform {
            return;
        }
        let key = ks.key.as_str();
        if (m.shift && key == "f10") || key == "menu" {
            if let Some(i) = self.selected_index() {
                let p = self.keyboard_anchor(i);
                self.open_menu_for(i, p, window, cx);
            }
            cx.stop_propagation();
            return;
        }
        let sel = self.selected_key.clone();
        let stop = match key {
            "f2" => {
                if let Some(NodeInfo::Group { .. }) = sel.as_deref().and_then(|k| self.info(k)) {
                    self.rename_group_prompt(sel.clone().unwrap_or_default(), cx);
                }
                true
            }
            "delete" => {
                if let Some(k) = sel.clone() {
                    self.delete_prompt(&k, cx);
                }
                true
            }
            "escape" if !self.query.is_empty() => {
                self.search.update(cx, |f, cx| f.clear(cx));
                self.query_changed(cx);
                true
            }
            "/" => {
                self.focus_search(window, cx);
                true
            }
            // Enter on the automatic pick before the search answered: the pick is a row of the
            // previous results, so wait and open the first new result instead.
            "enter" if self.search_pending() => {
                self.enter_after_search = Some(self.search_gen);
                true
            }
            _ => {
                let k = if ks.key_char.as_deref() == Some("*") {
                    "*"
                } else {
                    key
                };
                let action = tree_key(&self.rows, self.selected_index(), k);
                match action {
                    TreeAction::None => false,
                    TreeAction::Select(i) => {
                        self.select_index(i, cx);
                        true
                    }
                    TreeAction::Expand(k) => {
                        self.toggle(&k, Some(true), cx);
                        true
                    }
                    TreeAction::Collapse(k) => {
                        self.toggle(&k, Some(false), cx);
                        true
                    }
                    TreeAction::Toggle(k) => {
                        self.toggle(&k, None, cx);
                        true
                    }
                    TreeAction::Activate(k) => {
                        self.activate(&k, true, cx);
                        true
                    }
                }
            }
        };
        if stop {
            cx.stop_propagation();
        }
    }

    // --------------------------------------------------------------- context menu

    fn keyboard_anchor(&self, row: usize) -> Point<Pixels> {
        let b = self.list_bounds.get();
        let off = f32::from(self.scroll.0.borrow().base_handle.offset().y);
        let y = f32::from(b.origin.y) + row as f32 * ROW_HEIGHT + off + ROW_HEIGHT;
        gpui::point(b.origin.x + px(24.0), px(y))
    }

    fn open_menu_for(
        &mut self,
        row: usize,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !crate::ui::focus::terminal_accepts_click(window, cx) {
            return;
        }
        window.focus(&self.focus);
        let Some(r) = self.rows.get(row) else { return };
        let key = r.key.clone();
        self.auto_pick = None;
        self.selected_key = Some(key.clone());
        let (items, target) = match self.info(&key).cloned() {
            Some(NodeInfo::Bookmark(b)) => {
                let items = bookmark_menu_items(
                    &b.kind,
                    self.reordering_disabled(),
                    self.ended_active_bookmark.as_deref() == Some(b.id.as_str()),
                );
                (items, MenuTarget::Bookmark(b.id))
            }
            Some(NodeInfo::Group { .. }) => (
                group_menu_items(self.reordering_disabled()),
                MenuTarget::Group(key),
            ),
            None => return,
        };
        let p = self.pal(cx);
        let menu = cx.new(|cx| ContextMenu::new(items, at, p, cx));
        let sub = cx.subscribe_in(&menu, window, move |this, m, ev: &MenuEvent, window, cx| {
            let target = this.menu.as_ref().map(|m| m.1.clone());
            this.menu = None;
            let restore = match ev {
                MenuEvent::Chosen(_) => true,
                MenuEvent::Dismissed => {
                    crate::ui::focus::restore_after_dismiss(window.focused(cx), m.focus_handle(cx))
                }
            };
            if restore {
                window.focus(&this.focus);
            }
            if let (MenuEvent::Chosen(id), Some(t)) = (ev, target) {
                this.menu_chosen(id, t, window, cx);
            }
            cx.notify();
        });
        self.menu = Some((menu, target, sub));
        cx.notify();
    }

    fn open_ssh_menu(
        &mut self,
        host: nekoterm_core::ssh::HostSummary,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let items = ssh_config_menu_items();
        let p = self.pal(cx);
        let menu = cx.new(|cx| ContextMenu::new(items, at, p, cx));
        let sub = cx.subscribe_in(
            &menu,
            window,
            move |this, _m, ev: &MenuEvent, window, cx| {
                let target = this.menu.as_ref().map(|m| m.1.clone());
                this.menu = None;
                window.focus(&this.focus);
                if let (MenuEvent::Chosen(id), Some(t)) = (ev, target) {
                    this.menu_chosen(id, t, window, cx);
                }
                cx.notify();
            },
        );
        self.menu = Some((menu, MenuTarget::SshConfig(host), sub));
        cx.notify();
    }

    /// The header's "+" menu: New bookmark and New group (in the selected group, as the old
    /// header buttons did). Quick connect and finding hosts are in the tab bar's "+" menu.
    fn open_add_menu(&mut self, click: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let button = self.add_btn_bounds.get();
        // The click that closed the open menu (a mouse-down on "+", outside the menu) opens
        // nothing: the second click on "+" closes it.
        if let Some((when, pos)) = self.add_menu_dismissed.take()
            && crate::ui::menu::toggle_click_closed_menu(when.elapsed(), pos, click, button)
        {
            return;
        }
        if matches!(self.menu, Some((_, MenuTarget::Add(_), _))) {
            self.menu = None;
            window.focus(&self.focus);
            cx.notify();
            return;
        }
        let at = crate::ui::menu::menu_anchor_under(button, click);
        // Where "New bookmark" goes is fixed now and named in the menu; choosing it uses this
        // value, not the selection at the time of the click.
        let place = self.new_bookmark_place();
        let items = add_menu_items(&place);
        let p = self.pal(cx);
        let menu = cx.new(|cx| ContextMenu::new(items, at, p, cx));
        let sub = cx.subscribe_in(&menu, window, move |this, m, ev: &MenuEvent, window, cx| {
            let target = this.menu.as_ref().map(|m| m.1.clone());
            this.menu = None;
            let restore = match ev {
                MenuEvent::Chosen(_) => true,
                MenuEvent::Dismissed => {
                    if let Some(pos) = m.read(cx).dismissed_outside_at() {
                        this.add_menu_dismissed = Some((std::time::Instant::now(), pos));
                    }
                    crate::ui::focus::restore_after_dismiss(window.focused(cx), m.focus_handle(cx))
                }
            };
            if restore {
                window.focus(&this.focus);
            }
            if let (MenuEvent::Chosen(id), Some(t)) = (ev, target) {
                this.menu_chosen(id, t, window, cx);
            }
            cx.notify();
        });
        self.menu = Some((menu, MenuTarget::Add(place), sub));
        cx.notify();
    }

    fn menu_chosen(
        &mut self,
        id: &str,
        target: MenuTarget,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match (id, target) {
            ("connect", MenuTarget::Bookmark(b)) => cx.emit(AppRequest::Connect {
                bookmark_id: b,
                new_tab: false,
            }),
            ("connect_tab", MenuTarget::Bookmark(b)) => cx.emit(AppRequest::Connect {
                bookmark_id: b,
                new_tab: true,
            }),
            ("connect_fresh", MenuTarget::Bookmark(b)) => {
                cx.emit(AppRequest::ConnectFresh { bookmark_id: b })
            }
            ("open_files", MenuTarget::Bookmark(b)) => {
                cx.emit(AppRequest::OpenFiles { bookmark_id: b })
            }
            ("edit", MenuTarget::Bookmark(b)) => cx.emit(AppRequest::Open(DialogKind::Editor(
                EditTarget::Existing(b),
            ))),
            ("duplicate", MenuTarget::Bookmark(b)) => self.duplicate(b, cx),
            ("new_bookmark", MenuTarget::Group(g)) => {
                cx.emit(AppRequest::Open(DialogKind::Editor(EditTarget::New {
                    group_id: Some(g),
                    prefill: None,
                })));
            }
            ("new_group", MenuTarget::Group(g)) => self.new_group_prompt(Some(g), cx),
            ("rename", MenuTarget::Group(g)) => self.rename_group_prompt(g, cx),
            ("env_label", t @ (MenuTarget::Group(_) | MenuTarget::Bookmark(_))) => {
                self.env_label_dialog(t, cx)
            }
            ("move_to", t) => self.move_to_dialog(t, cx),
            ("up", t) => self.move_step(t, -1, cx),
            ("down", t) => self.move_step(t, 1, cx),
            ("delete", MenuTarget::Bookmark(b)) => self.delete_prompt(&b, cx),
            ("delete", MenuTarget::Group(g)) => self.delete_prompt(&g, cx),
            ("add_bookmark", MenuTarget::Add(place)) => self.new_bookmark_in(place, cx),
            ("add_group", MenuTarget::Add(_)) => self.new_group_prompt(None, cx),
            ("import_bookmarks", MenuTarget::Add(_)) => {
                cx.emit(AppRequest::Open(DialogKind::ImportBookmarks))
            }
            ("ssh_connect", MenuTarget::SshConfig(h)) => {
                cx.emit(AppRequest::ConnectQuick(h.alias));
            }
            ("ssh_import_one", MenuTarget::SshConfig(h)) => {
                cx.emit(AppRequest::Open(DialogKind::SshConfigImport {
                    preselect: Some(h.alias),
                }));
            }
            _ => {}
        }
    }

    // --------------------------------------------------------------- operations

    /// Where a new bookmark made from the selection goes ([`new_bookmark_place`]).
    fn new_bookmark_place(&self) -> NewBookmarkPlace {
        new_bookmark_place(self.selected_key.as_deref(), |k| self.info(k))
    }

    pub fn new_bookmark_in_selection(&mut self, cx: &mut Context<Self>) {
        let place = self.new_bookmark_place();
        self.new_bookmark_in(place, cx);
    }

    fn new_bookmark_in(&mut self, place: NewBookmarkPlace, cx: &mut Context<Self>) {
        // A folder deleted since the place was fixed is not offered to the editor.
        let group_id = place
            .group_id
            .filter(|g| matches!(self.info(g), Some(NodeInfo::Group { .. })));
        cx.emit(AppRequest::Open(DialogKind::Editor(EditTarget::New {
            group_id,
            prefill: None,
        })));
    }

    /// Ask for a name and create a group (under `parent`, or the selected group).
    pub fn new_group_prompt(&mut self, parent: Option<String>, cx: &mut Context<Self>) {
        let me = cx.entity();
        let spec = PromptSpec {
            title: if parent.is_some() {
                "New subgroup".into()
            } else {
                "New group".into()
            },
            label: "Group name".into(),
            initial: String::new(),
            allow_empty: false,
            confirm_label: "Create".into(),
            then: Rc::new(move |name, _w, cx| {
                let parent = parent.clone();
                me.update(cx, |s, cx| {
                    let p2 = parent.clone();
                    s.store_op(
                        cx,
                        move |svc| svc.store().create_group(&name, p2.as_deref()),
                        move |s, _g, cx| {
                            if let Some(p) = parent
                                && s.set_folder_open(&p, true)
                            {
                                s.save_expanded_later(cx);
                            }
                            s.changed(cx);
                        },
                    );
                });
            }),
        };
        cx.emit(AppRequest::Open(DialogKind::Prompt(spec)));
    }

    fn rename_group_prompt(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(NodeInfo::Group { name, .. }) = self.info(&id).cloned() else {
            return;
        };
        let me = cx.entity();
        let spec = PromptSpec {
            title: "Rename group".into(),
            label: "Group name".into(),
            initial: name,
            allow_empty: false,
            confirm_label: "Rename".into(),
            then: Rc::new(move |new_name, _w, cx| {
                let id = id.clone();
                me.update(cx, |s, cx| {
                    s.store_op(
                        cx,
                        move |svc| svc.store().rename_group(&id, &new_name),
                        |s, _, cx| s.changed(cx),
                    );
                });
            }),
        };
        cx.emit(AppRequest::Open(DialogKind::Prompt(spec)));
    }

    fn duplicate(&mut self, id: String, cx: &mut Context<Self>) {
        self.store_op(
            cx,
            move |svc| {
                let mut b = svc.store().get_bookmark(&id)?;
                b.id = nekoterm_store::util::new_id();
                b.title = duplicate_title(&b.title);
                b.use_count = 0;
                b.last_used_at = None;
                let now = nekoterm_store::util::now_ms();
                b.created_at = now;
                b.updated_at = now;
                svc.store().create_bookmark(b)
            },
            |s, b, cx| {
                s.auto_pick = None;
                s.selected_key = Some(b.id.clone());
                s.toast(
                    cx,
                    ToastLevel::Info,
                    format!(
                        "Duplicated as \"{}\". Saved passwords are not copied.",
                        b.title
                    ),
                );
                s.changed(cx);
            },
        );
    }

    fn delete_prompt(&mut self, key: &str, cx: &mut Context<Self>) {
        let me = cx.entity();
        match self.info(key).cloned() {
            Some(NodeInfo::Bookmark(b)) => {
                let id = b.id.clone();
                let spec = ConfirmSpec {
                    title: "Delete bookmark".into(),
                    message: format!(
                        "Delete \"{}\" and its saved passwords? This cannot be undone.",
                        b.title
                    ),
                    confirm_label: "Delete".into(),
                    cancel_label: None,
                    danger: true,
                    starts_on_confirm: true,
                    unattended: false,
                    quiet_period: false,
                    alt: None,
                    details: Vec::new(),
                    require_phrase: None,
                    then: Rc::new(move |_w, cx| {
                        let id = id.clone();
                        me.update(cx, |s, cx| s.delete_bookmark(id, cx));
                    }),
                };
                cx.emit(AppRequest::Open(DialogKind::Confirm(spec)));
            }
            Some(NodeInfo::Group { name, .. }) => {
                let id = key.to_string();
                let on_choice: Rc<dyn Fn(DeleteModeChoice, &mut Window, &mut gpui::App)> =
                    Rc::new(move |mode, _w, cx| {
                        let id = id.clone();
                        me.update(cx, |s, cx| s.delete_group(id, mode, cx));
                    });
                let p = self.pal(cx);
                let owner = cx.entity().downgrade();
                let dlg = cx.new(|cx| GroupDeleteDialog {
                    name,
                    on_choice,
                    focus: cx.focus_handle(),
                    palette: p,
                    owner,
                });
                let focus = dlg.read(cx).focus.clone();
                cx.emit(AppRequest::Open(DialogKind::Custom {
                    view: dlg.into(),
                    focus,
                }));
            }
            None => {}
        }
    }

    fn delete_bookmark(&mut self, id: String, cx: &mut Context<Self>) {
        self.store_op(
            cx,
            move |svc| {
                let report = svc.store().delete_bookmark(&id)?;
                let warn = purge_keychain(svc, &report.secret_keys, &report.proven_secret_keys);
                Ok((report.dangling.len(), warn))
            },
            |s, (dangling, warn), cx| {
                if dangling > 0 {
                    s.toast(cx, ToastLevel::Warning, format!("{dangling} bookmark(s) used it as a jump host and now point at a missing bookmark."));
                }
                if let Some(w) = warn {
                    s.toast(cx, ToastLevel::Warning, w);
                }
                s.changed(cx);
            },
        );
    }

    fn delete_group(&mut self, id: String, mode: DeleteModeChoice, cx: &mut Context<Self>) {
        let m = match mode {
            DeleteModeChoice::Everything => DeleteMode::DeleteChildren,
            DeleteModeChoice::KeepContents => DeleteMode::Reparent,
        };
        self.store_op(
            cx,
            move |svc| {
                let report = svc.store().delete_group(&id, m)?;
                let warn = purge_keychain(svc, &report.secret_keys, &report.proven_secret_keys);
                Ok((report.dangling.len(), warn))
            },
            |s, (dangling, warn), cx| {
                if dangling > 0 {
                    s.toast(
                        cx,
                        ToastLevel::Warning,
                        format!("{dangling} bookmark(s) used a deleted bookmark as a jump host."),
                    );
                }
                if let Some(w) = warn {
                    s.toast(cx, ToastLevel::Warning, w);
                }
                s.changed(cx);
            },
        );
    }

    /// Move a bookmark or group one place up (-1) or down (+1) among its siblings.
    fn move_step(&mut self, t: MenuTarget, delta: isize, cx: &mut Context<Self>) {
        // The menu shows Move off then; a menu opened before a sort or filter was set can still
        // choose it, and the rows shown are not the stored order.
        if self.reordering_disabled() {
            self.toast(
                cx,
                ToastLevel::Info,
                "Moving is off while the list is sorted, filtered or searched.",
            );
            return;
        }
        let Some(l) = &self.loaded else { return };
        match t {
            MenuTarget::Bookmark(id) => {
                let parent = match l.index.get(&id) {
                    Some(NodeInfo::Bookmark(b)) => b.group_id.clone(),
                    _ => return,
                };
                let order = sibling_order(&l.nodes, parent.as_deref(), false);
                match move_in_order(&order, &id, delta) {
                    Some(new) => self.store_op(
                        cx,
                        move |svc| svc.store().reorder_bookmarks(parent.as_deref(), &new),
                        |s, _, cx| s.changed(cx),
                    ),
                    None => self.toast(
                        cx,
                        ToastLevel::Info,
                        "It is already at the end of its group.",
                    ),
                }
            }
            MenuTarget::Group(id) => {
                let parent = match l.index.get(&id) {
                    Some(NodeInfo::Group { parent, .. }) => parent.clone(),
                    _ => return,
                };
                let order = sibling_order(&l.nodes, parent.as_deref(), true);
                match move_in_order(&order, &id, delta) {
                    Some(new) => self.store_op(
                        cx,
                        move |svc| svc.store().reorder_groups(parent.as_deref(), &new),
                        |s, _, cx| s.changed(cx),
                    ),
                    None => self.toast(
                        cx,
                        ToastLevel::Info,
                        "It is already at the end of its level.",
                    ),
                }
            }
            MenuTarget::SshConfig(_) | MenuTarget::Add(_) => {}
        }
    }

    /// "Environment label..." on a folder: the label every bookmark in it (and in its subfolders)
    /// gets unless it or a nearer folder sets its own.
    fn env_label_dialog(&mut self, target: MenuTarget, cx: &mut Context<Self>) {
        let Some(l) = &self.loaded else { return };
        let (title, env_label) = match &target {
            MenuTarget::Group(g) => match l.index.get(g) {
                Some(NodeInfo::Group {
                    name, env_label, ..
                }) => (format!("Label of group \"{name}\""), env_label.clone()),
                _ => return,
            },
            MenuTarget::Bookmark(id) => match l.index.get(id) {
                Some(NodeInfo::Bookmark(b)) => {
                    (format!("Label of \"{}\"", b.title), b.env_label.clone())
                }
                _ => return,
            },
            MenuTarget::SshConfig(_) | MenuTarget::Add(_) => return,
        };
        let all = nekoterm_store::env_label::labels(
            crate::app::settings(cx)
                .extra
                .get(nekoterm_store::env_label::SETTING_KEY),
        );
        let for_group = !matches!(target, MenuTarget::Bookmark(_));
        let mut options = vec![SelectOption::new("", "None")];
        options.extend(
            all.iter()
                .map(|l| SelectOption::new(l.id.clone(), l.name.clone())),
        );
        let current = env_label
            .filter(|id| all.iter().any(|l| &l.id == id))
            .unwrap_or_default();
        let me = cx.entity();
        let on_pick: Rc<dyn Fn(Option<String>, &mut Window, &mut gpui::App)> =
            Rc::new(move |label, _w, cx| {
                let target = target.clone();
                me.update(cx, |s, cx| match target {
                    MenuTarget::Group(group) => s.store_op(
                        cx,
                        move |svc| svc.store().set_group_env_label(&group, label.as_deref()),
                        |s, _, cx| s.changed(cx),
                    ),
                    MenuTarget::Bookmark(id) => s.store_op(
                        cx,
                        move |svc| {
                            svc.store()
                                .update_bookmark_merged(&id, |old, _| {
                                    let mut b = old.clone();
                                    b.set_env_label(label.as_deref());
                                    Ok::<_, ()>(b)
                                })
                                .map(|_| ())
                        },
                        |s, _, cx| s.changed(cx),
                    ),
                    MenuTarget::SshConfig(_) | MenuTarget::Add(_) => {}
                });
            });
        let p = self.pal(cx);
        let owner = cx.entity().downgrade();
        let dlg = cx.new(|cx| {
            let select = cx.new(|cx| Select::new(options, Some(current), p, cx));
            MoveDialog {
                title,
                heading: if for_group {
                    "Environment label for this group's bookmarks (a bookmark's own label wins)"
                } else {
                    "Environment label"
                }
                .into(),
                ok_label: "Save".into(),
                select,
                on_pick,
                focus: cx.focus_handle(),
                palette: p,
                owner,
            }
        });
        let focus = dlg.read(cx).focus.clone();
        cx.emit(AppRequest::Open(DialogKind::Custom {
            view: dlg.into(),
            focus,
        }));
    }

    fn move_to_dialog(&mut self, t: MenuTarget, cx: &mut Context<Self>) {
        let Some(l) = &self.loaded else { return };
        let (exclude, current, title) = match &t {
            MenuTarget::Bookmark(id) => match l.index.get(id) {
                Some(NodeInfo::Bookmark(b)) => {
                    (None, b.group_id.clone(), format!("Move \"{}\"", b.title))
                }
                _ => return,
            },
            MenuTarget::Group(id) => match l.index.get(id) {
                Some(NodeInfo::Group { name, parent, .. }) => (
                    Some(id.clone()),
                    parent.clone(),
                    format!("Move group \"{name}\""),
                ),
                _ => return,
            },
            MenuTarget::SshConfig(_) | MenuTarget::Add(_) => return,
        };
        let mut options = vec![SelectOption::new("", "(top level)")];
        options.extend(
            group_labels(&l.nodes, &l.index, exclude.as_deref())
                .into_iter()
                .map(|(id, label)| SelectOption::new(id, label)),
        );
        let me = cx.entity();
        let on_pick: Rc<dyn Fn(Option<String>, &mut Window, &mut gpui::App)> =
            Rc::new(move |group, _w, cx| {
                let t = t.clone();
                me.update(cx, |s, cx| match t {
                    MenuTarget::Bookmark(id) => {
                        s.store_op(
                            cx,
                            move |svc| svc.store().bulk_move(&[id], group.as_deref()),
                            |s, _, cx| s.changed(cx),
                        );
                    }
                    MenuTarget::Group(id) => {
                        s.store_op(
                            cx,
                            move |svc| svc.store().move_group(&id, group.as_deref(), None),
                            |s, _, cx| s.changed(cx),
                        );
                    }
                    MenuTarget::SshConfig(_) | MenuTarget::Add(_) => {}
                });
            });
        let p = self.pal(cx);
        let sel = current.unwrap_or_default();
        let owner = cx.entity().downgrade();
        let dlg = cx.new(|cx| {
            let select = cx.new(|cx| Select::new(options, Some(sel), p, cx));
            MoveDialog {
                title,
                heading: "Move to group".into(),
                ok_label: "Move".into(),
                select,
                on_pick,
                focus: cx.focus_handle(),
                palette: p,
                owner,
            }
        });
        let focus = dlg.read(cx).focus.clone();
        cx.emit(AppRequest::Open(DialogKind::Custom {
            view: dlg.into(),
            focus,
        }));
    }

    // --------------------------------------------------------------- drag and drop

    fn drag_moved(&mut self, pointer: Point<Pixels>, dragged_key: &str, cx: &mut Context<Self>) {
        let b = self.list_bounds.get();
        let off = f32::from(self.scroll.0.borrow().base_handle.offset().y);
        let hit = row_at(
            f32::from(pointer.y),
            f32::from(b.origin.y),
            off,
            ROW_HEIGHT,
            self.rows.len(),
        );
        let new = hit.and_then(|(ix, frac)| {
            let row = self.rows.get(ix)?;
            if self.reordering_disabled() {
                return None;
            }
            let target = drop_target(&self.rows, ix, frac, dragged_key)?;
            Some(DropHint {
                index: ix,
                zone: zone_for(frac, row.is_group()),
                target,
            })
        });
        if new != self.hint {
            self.hint = new;
            cx.notify();
        }
    }

    fn dropped(&mut self, payload: &DragPayload, cx: &mut Context<Self>) {
        if self.reordering_disabled() {
            if self.hint.take().is_some() {
                cx.notify();
            }
            return;
        }
        let Some(hint) = self.hint.take() else { return };
        cx.notify();
        let Some(l) = &self.loaded else { return };
        let dragged = match l.index.get(&payload.key) {
            Some(NodeInfo::Bookmark(_)) => Dragged::Bookmark(payload.key.clone()),
            Some(NodeInfo::Group { .. }) => Dragged::Group(payload.key.clone()),
            None => return,
        };
        let current_parent = match l.index.get(&payload.key) {
            Some(NodeInfo::Bookmark(b)) => b.group_id.clone(),
            Some(NodeInfo::Group { parent, .. }) => parent.clone(),
            None => None,
        };
        let plan = plan_drop(&l.nodes, &dragged, &hint.target, current_parent.as_deref());
        if let Some(p) = &hint.target.parent
            && self.set_folder_open(p, true)
        {
            self.save_expanded_later(cx);
        }
        self.store_op(
            cx,
            move |svc| match plan {
                DropPlan::Bookmark {
                    id,
                    parent,
                    order,
                    needs_move,
                } => {
                    if needs_move {
                        svc.store()
                            .bulk_move(std::slice::from_ref(&id), parent.as_deref())?;
                    }
                    svc.store().reorder_bookmarks(parent.as_deref(), &order)
                }
                DropPlan::Group {
                    id,
                    parent,
                    position,
                } => svc.store().move_group(&id, parent.as_deref(), position),
            },
            |s, _, cx| s.changed(cx),
        );
    }
}

/// Keychain secrets are not removed by the store (it cannot enumerate them): delete the
/// keys the report names. Returns a warning when that failed.
fn purge_keychain(
    svc: &Services,
    keys: &[nekoterm_store::SecretKey],
    proven: &[nekoterm_store::SecretKey],
) -> Option<String> {
    // The keychain is asked directly (not through the current store, which is the vault after a
    // switch) whenever this profile may have copies there. A keychain that is not running or not
    // answering is not a warning on every delete: the keys wait on the pending list, which
    // Settings shows once, and are retried here at the next delete.
    let keys = svc.store().keychain_keys_of_deleted(keys, proven);
    match svc.store().purge_keychain_keys(&keys) {
        Ok(()) => None,
        Err(e) => Some(format!(
            "Deleted, but saved passwords could not be removed from the keychain: {}",
            describe_store_error(&e)
        )),
    }
}

// ====================================================================== rendering

impl Sidebar {
    #[allow(clippy::too_many_arguments)]
    fn row_element(
        ix: usize,
        row: &FlatRow,
        info: Option<&NodeInfo>,
        selected: bool,
        list_focused: bool,
        hint: Option<&DropHint>,
        dragging: bool,
        reorderable: bool,
        dot: Option<nekoterm_store::Color>,
        active_tag: Option<&str>,
        filtered: bool,
        p: Palette,
        me: &Entity<Sidebar>,
    ) -> AnyElement {
        let key = row.key.clone();
        let (label, sub, glyph, _color, available, kind, tags, extra_tags) =
            match (row.key.as_str(), info) {
                (_, Some(NodeInfo::Group { name, color, .. })) => (
                    name.clone(),
                    String::new(),
                    "",
                    color.clone(),
                    true,
                    String::new(),
                    Vec::new(),
                    0usize,
                ),
                (_, Some(NodeInfo::Bookmark(b))) => {
                    let sub = match (b.username.is_empty(), b.host.is_empty()) {
                        (true, true) => String::new(),
                        (true, false) => b.host.clone(),
                        (false, _) => format!("{}@{}", b.username, b.host),
                    };
                    let (tags, extra) = row_tags(&b.tags);
                    (
                        b.title.clone(),
                        sub,
                        kind_glyph(&b.kind),
                        b.color.clone(),
                        kind_available(&b.kind),
                        b.kind.clone(),
                        tags,
                        extra,
                    )
                }
                _ => (
                    row.key.clone(),
                    String::new(),
                    "?",
                    None,
                    true,
                    String::new(),
                    Vec::new(),
                    0usize,
                ),
            };
        // Titles, group names, hosts and users can come from an imported file: sanitised and capped.
        let label = crate::ui::display::title_text(&label, "(untitled)");
        let sub = crate::ui::display::display_text(&sub, 100);
        let bg = if selected {
            if list_focused {
                hsla(p.selected)
            } else {
                hsla(p.hover)
            }
        } else {
            gpui::transparent_black()
        };
        let text_color = if selected && list_focused {
            p.selected_text
        } else if available {
            p.text
        } else {
            p.text_dim
        };
        let mut el = div()
            .id(("sb-row", ix))
            .h(px(ROW_HEIGHT))
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.0))
            .pl(px(6.0 + f32::from(row.depth) * 14.0))
            .pr(px(6.0))
            .bg(bg)
            .text_size(px(T_BODY))
            .text_color(hsla(text_color))
            .cursor_pointer()
            .hover(move |s| if selected { s } else { s.bg(hsla(p.hover)) });
        // Drag-and-drop feedback.
        if let (true, Some(h)) = (dragging, hint)
            && h.index == ix
        {
            el = match h.zone {
                Zone::Before => el.border_t_2().border_color(hsla(p.accent)),
                Zone::After => el.border_b_2().border_color(hsla(p.accent)),
                Zone::Inside => el.bg(hsla(p.accent).opacity(0.3)),
            };
        }
        match row.kind {
            RowKind::Group {
                expanded,
                child_count,
            } => {
                let chev = if child_count == 0 {
                    "\u{00b7}"
                } else if expanded {
                    "\u{25be}"
                } else {
                    "\u{25b8}"
                };
                el = el.child(div().w(px(12.0)).text_color(hsla(p.text_dim)).child(chev));
                if let Some(c) = dot {
                    el = el.child(div().size(px(8.0)).rounded_full().bg(hsla(c)));
                }
                el = el.child(div().flex_1().truncate().child(label.clone()));
                if child_count > 0 {
                    el = el.child(
                        div()
                            .id(SharedString::from(format!("sb-count-{key}")))
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .child(format!("{child_count}"))
                            .tooltip(crate::ui::tooltip::chrome_tooltip(
                                folder_count_tip(child_count, filtered),
                                p,
                            )),
                    );
                }
            }
            RowKind::Item => {
                el = el.child(
                    div()
                        .w(px(12.0))
                        .text_color(hsla(if available { p.accent_fg } else { p.text_dim }))
                        .child(glyph),
                );
                if let Some(c) = dot {
                    el = el.child(div().size(px(8.0)).rounded_full().bg(hsla(c)));
                }
                el = el.child(
                    div()
                        .flex_none()
                        .max_w(px(140.0))
                        .truncate()
                        .child(label.clone()),
                );
                let dim_color = if selected && list_focused {
                    p.selected_text
                } else {
                    p.text_dim
                };
                if !sub.is_empty() {
                    el = el.child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(dim_color))
                            .child(sub),
                    );
                } else if !tags.is_empty() {
                    el = el.child(div().flex_1().min_w(px(0.0)));
                }
                for (ti, (tag_key, tag_label)) in tags.into_iter().enumerate() {
                    let is_active =
                        active_tag.is_some_and(|cur| cur.trim().to_lowercase() == tag_key);
                    let (chip_bg, chip_fg, chip_border) = if is_active {
                        (p.accent, p.accent_text, p.accent)
                    } else if selected && list_focused {
                        (p.selected, p.selected_text, p.selected_text)
                    } else {
                        (p.raised, p.text_dim, p.border)
                    };
                    let m_tag = me.clone();
                    let tag_val = tag_key;
                    el = el.child(
                        div()
                            .id(("sb-tag", ix * 8 + ti))
                            .flex_none()
                            .max_w(px(64.0))
                            .px(px(4.0))
                            .rounded(px(R_CONTROL))
                            .border_1()
                            .border_color(hsla(chip_border))
                            .bg(hsla(chip_bg))
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(chip_fg))
                            .truncate()
                            .cursor_pointer()
                            .hover(move |s| {
                                if is_active {
                                    s
                                } else {
                                    s.bg(hsla(p.hover)).text_color(hsla(p.text))
                                }
                            })
                            .child(tag_label)
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_e, _w, cx| {
                                cx.stop_propagation();
                                m_tag.update(cx, |s, cx| s.toggle_tag_filter(tag_val.clone(), cx));
                            }),
                    );
                }
                if extra_tags > 0 {
                    el = el.child(
                        div()
                            .flex_none()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(dim_color))
                            .child(format!("+{extra_tags}")),
                    );
                }
            }
        }
        let m1 = me.clone();
        let k1 = key.clone();
        let mut el = el.on_click(move |ev, window, cx| {
            let (k, n) = (k1.clone(), ev.click_count());
            m1.update(cx, |s, cx| s.row_clicked(k, n, window, cx));
        });
        let m2 = me.clone();
        el = el.on_mouse_down(MouseButton::Right, move |ev, window, cx| {
            let pos = ev.position;
            m2.update(cx, |s, cx| {
                s.open_menu_for(ix, pos, window, cx);
            });
            cx.stop_propagation();
        });
        if reorderable {
            let m3 = me.clone();
            let payload = DragPayload {
                key: key.clone(),
                label: label.clone(),
            };
            el = el.on_drag(payload, move |pl, _pos, _w, cx| {
                m3.update(cx, |s, _| s.hint = None);
                let (label, pal) = (pl.label.clone(), p);
                cx.new(|_| DragGhost {
                    label,
                    palette: pal,
                })
            });
        }
        let el: AnyElement = if available || kind.is_empty() {
            el.into_any_element()
        } else {
            with_tooltip(
                el,
                format!("{kind} sessions are not supported by this version"),
                p,
            )
            .into_any_element()
        };
        el
    }

    /// Take one row out of the Recent list: its own entry and every entry folded into it (a quick
    /// connect's history entry, a bookmark's "last used" mark), so none comes back as a row of its
    /// own. The bookmark itself stays.
    fn remove_recent(&mut self, sources: Vec<recent::Source>, cx: &mut Context<Self>) {
        with_store(
            cx,
            move |svc| {
                for source in &sources {
                    match source {
                        recent::Source::Quick(text) => svc.store().remove_quick_connect(text)?,
                        recent::Source::Bookmark(id) => svc.store().forget_bookmark_use(id)?,
                    }
                }
                Ok::<(), StoreError>(())
            },
            |this, r, cx| {
                let effects = recent_write_effects(&r);
                if effects.toast_error
                    && let Some(Err(e)) = &r
                {
                    cx.emit(AppRequest::Toast(
                        ToastLevel::Error,
                        describe_store_error(e),
                    ));
                }
                this.reload(cx);
                if effects.tell_other_windows {
                    cx.emit(AppRequest::RecentChanged);
                }
            },
        );
    }

    /// "Clear" in the section header: empty the Recent list (history only: no bookmark is deleted).
    fn clear_recents(&mut self, cx: &mut Context<Self>) {
        with_store(
            cx,
            |svc| svc.store().clear_recent_lists(),
            |this, r, cx| {
                let effects = recent_write_effects(&r);
                if effects.toast_error
                    && let Some(Err(e)) = &r
                {
                    cx.emit(AppRequest::Toast(
                        ToastLevel::Error,
                        describe_store_error(e),
                    ));
                }
                this.reload(cx);
                if effects.tell_other_windows {
                    cx.emit(AppRequest::RecentChanged);
                }
            },
        );
    }

    /// A click on a Recent row: connect. A bookmark deleted since the list was drawn is a message,
    /// not a broken connect, and the list is read again.
    fn connect_recent_row(&mut self, source: recent::Source, cx: &mut Context<Self>) {
        match source {
            recent::Source::Quick(text) => cx.emit(AppRequest::ConnectQuick(text)),
            recent::Source::Bookmark(id) => match self.info(&id).cloned() {
                Some(NodeInfo::Bookmark(b)) if kind_available(&b.kind) => {
                    cx.emit(AppRequest::Connect {
                        bookmark_id: id,
                        new_tab: true,
                    })
                }
                Some(NodeInfo::Bookmark(b)) => self.toast(
                    cx,
                    ToastLevel::Info,
                    format!("{} sessions are not supported by this version.", b.kind),
                ),
                _ => {
                    self.toast(cx, ToastLevel::Info, "That bookmark no longer exists.");
                    self.reload(cx);
                }
            },
        }
    }

    /// The one Recent section under the bookmarks: what was connected to lately, newest first,
    /// as quiet history rows (smaller than bookmark rows, with how long ago and a mark that says
    /// "Bookmark" or "Quick connect"). A quick connect also has Save as bookmark; every row has
    /// Remove. Nothing becomes a bookmark by itself. Not shown while history is off.
    /// Shown above the Files view (Show = Both): the welcome becomes one line.
    pub fn set_compact(&mut self, on: bool) {
        self.compact = on;
    }

    /// The bookmark of the active tab when that tab has ended (the window sets it before each draw).
    pub fn set_ended_active_bookmark(&mut self, id: Option<String>) {
        self.ended_active_bookmark = id;
    }

    /// Why saving the current tab as a layout is off, if it is (the window sets it before each
    /// draw from the active tab).
    pub fn set_save_layout_refusal(&mut self, why: Option<&'static str>) {
        self.save_layout_refusal = why;
    }

    /// Which parts to draw (the window sets it before each draw from what the panel shows).
    pub fn set_part(&mut self, part: crate::left_panel::SidebarPart) {
        self.part = part;
    }

    pub fn recent_section_height(history_on: bool, recent_open: bool, count: usize) -> f32 {
        if !history_on {
            return 0.0;
        }
        let list = if !recent_open {
            0.0
        } else if count == 0 {
            44.0
        } else {
            count as f32 * 38.0
        };
        (26.0 + list).min(260.0)
    }

    /// About how high everything the list has to show is (search row, rows or welcome, the
    /// Recent section): the bookmark half of the panel never gets more than this.
    pub fn content_height(&self) -> f32 {
        if self.part == crate::left_panel::SidebarPart::Recent {
            return match &self.loaded {
                Some(l) => Self::recent_section_height(
                    l.history_on,
                    self.recent_open,
                    l.merged_recents.len(),
                ),
                None => 0.0,
            };
        }
        let head = if self.show_filter_bar() { 78.0 } else { 40.0 };
        let body = match &self.loaded {
            None => 40.0,
            Some(l)
                if body_kind(
                    l.nodes.is_empty(),
                    self.rows.is_empty(),
                    self.query.is_empty() && !self.has_active_filter(),
                ) == BodyKind::Welcome =>
            {
                if self.compact {
                    34.0
                } else {
                    340.0
                }
            }
            Some(_) if self.rows.is_empty() => 48.0,
            Some(_) => self.rows.len() as f32 * ROW_HEIGHT + 4.0,
        };
        let layouts_h = match &self.loaded {
            Some(l) => {
                if !self.layouts_open || l.layouts.is_empty() {
                    26.0
                } else {
                    26.0 + (l.layouts.len() as f32 * 24.0 + 4.0).min(156.0)
                }
            }
            None => 0.0,
        };
        let recent = match &self.loaded {
            Some(l) if self.part == crate::left_panel::SidebarPart::Full => {
                Self::recent_section_height(l.history_on, self.recent_open, l.merged_recents.len())
            }
            _ => 0.0,
        };
        let ssh_cfg = match &self.loaded {
            Some(l) if l.ssh_config_error.is_some() && l.ssh_hosts.is_empty() => 26.0,
            Some(l) if !l.ssh_hosts.is_empty() => {
                if self.ssh_config_shown_open() {
                    (26.0 + l.ssh_hosts.len() as f32 * 24.0)
                        .min(ssh_config_max_h(self.welcome_shown()))
                } else {
                    26.0
                }
            }
            _ => 0.0,
        };
        head + body + layouts_h + recent + ssh_cfg
    }

    fn ask_delete_layout(&self, id: String, name: String, cx: &mut Context<Self>) {
        let sb = cx.entity().downgrade();
        let display = crate::ui::display::display_text(&name, 60);
        cx.emit(AppRequest::Open(DialogKind::Confirm(ConfirmSpec {
            title: "Delete saved layout?".into(),
            message: format!("Delete \"{display}\"? This cannot be undone."),
            confirm_label: "Delete".into(),
            cancel_label: None,
            danger: true,
            starts_on_confirm: true,
            unattended: false,
            quiet_period: false,
            alt: None,
            details: Vec::new(),
            require_phrase: None,
            then: Rc::new(move |_w, cx| {
                let _ = sb.update(cx, |s, cx| {
                    s.perform_delete_layout(id.clone(), display.clone(), cx)
                });
            }),
        })));
    }

    fn perform_delete_layout(&mut self, id: String, display: String, cx: &mut Context<Self>) {
        with_store(
            cx,
            move |svc| svc.store().delete_layout(&id),
            move |this, r, cx| match r {
                Some(Ok(_)) => {
                    cx.emit(AppRequest::LayoutsChanged);
                    cx.emit(AppRequest::Toast(
                        ToastLevel::Info,
                        format!("Deleted layout \"{display}\"."),
                    ));
                    this.reload(cx);
                }
                Some(Err(e)) => cx.emit(AppRequest::Toast(
                    ToastLevel::Error,
                    describe_store_error(&e),
                )),
                None => {}
            },
        );
    }

    fn render_layouts(&self, p: Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let l = self.loaded.as_ref()?;
        let open = self.layouts_open;
        let has_rows = !l.layouts.is_empty();
        let header = div()
            .id("sb-layouts-header")
            .flex()
            .flex_row()
            .items_center()
            .overflow_hidden()
            .gap(px(6.0))
            .px(px(8.0))
            .py(px(4.0))
            .cursor_pointer()
            .text_size(px(T_SMALL))
            .text_color(hsla(p.text_dim))
            .on_click(cx.listener(|s, _e, _w, cx| {
                s.layouts_open = !s.layouts_open;
                cx.notify();
            }))
            .child(if has_rows && open {
                "\u{25be}"
            } else {
                "\u{25b8}"
            })
            .child(div().flex_1().min_w(px(0.0)).truncate().child("Layouts"))
            .child(match self.save_layout_refusal {
                // Off: the reason is the tooltip, and a click does nothing.
                Some(why) => div()
                    .id("sb-layouts-save")
                    .flex_none()
                    .whitespace_nowrap()
                    .px(px(5.0))
                    .rounded(px(R_CONTROL))
                    .opacity(0.45)
                    .child(crate::layouts_ui::SAVE_LAYOUT_LABEL)
                    .tooltip(crate::ui::tooltip::chrome_tooltip(why, p))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(|_, _, cx| cx.stop_propagation()),
                None => div()
                    .id("sb-layouts-save")
                    .flex_none()
                    .whitespace_nowrap()
                    .px(px(5.0))
                    .rounded(px(R_CONTROL))
                    .hover(move |s| s.bg(hsla(p.hover)).text_color(hsla(p.text)))
                    .child(crate::layouts_ui::SAVE_LAYOUT_LABEL)
                    .tooltip(crate::ui::tooltip::chrome_tooltip(
                        "Save current tab as a layout",
                        p,
                    ))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|_s, _e, _w, cx| {
                        cx.stop_propagation();
                        cx.emit(AppRequest::Run(crate::actions::Action::SaveLayout));
                    })),
            });
        let mut col = div()
            .id("sb-layouts")
            .flex()
            .flex_col()
            .flex_none()
            .max_h(px(184.0))
            .border_t_1()
            .border_color(hsla(p.border))
            .child(header);
        if open && has_rows {
            let mut list = div()
                .id("sb-layouts-list")
                .flex()
                .flex_col()
                .overflow_y_scroll();
            for (i, layout) in l.layouts.iter().enumerate() {
                let open_id = layout.id.clone();
                let del_id = layout.id.clone();
                let del_name = layout.name.clone();
                let panes = layout.tree.leaf_count();
                let pane_label = if panes == 1 {
                    "1 pane".to_string()
                } else {
                    format!("{panes} panes")
                };
                let row = div()
                    .id(("sb-layout-row", i))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .px(px(10.0))
                    .py(px(3.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hsla(p.hover)))
                    .on_click(cx.listener(move |_s, _e, _w, cx| {
                        cx.emit(AppRequest::Run(crate::actions::Action::OpenLayout {
                            id: open_id.clone(),
                        }));
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .text_size(px(T_SMALL))
                            .text_color(hsla(p.text))
                            .child(crate::ui::display::title_text(&layout.name, "(untitled)")),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .child(pane_label),
                    )
                    .child(
                        div()
                            .id(("sb-layout-del", i))
                            .flex_none()
                            .px(px(5.0))
                            .rounded(px(R_CONTROL))
                            .text_size(px(11.0))
                            .text_color(hsla(p.text_dim))
                            .hover(move |s| s.bg(hsla(p.hover)).text_color(hsla(p.text)))
                            .child("\u{d7}")
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |s, _e, _w, cx| {
                                cx.stop_propagation();
                                s.ask_delete_layout(del_id.clone(), del_name.clone(), cx);
                            })),
                    );
                list = list.child(row);
            }
            col = col.child(list);
        }
        Some(col.into_any_element())
    }

    fn now_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64)
    }

    fn displayed_recents(&self) -> &[recent::Item] {
        let Some(l) = self.loaded.as_ref() else {
            return &[];
        };
        if !l.history_on || !self.recent_open {
            return &[];
        }
        &l.merged_recents
    }

    /// Arm a timer for the exact millisecond boundary when any displayed recent item's relative
    /// time string changes. Stops completely when there are no items or Recent is collapsed.
    fn schedule_recent_tick(&mut self, cx: &mut Context<Self>) {
        self.recent_timer = None;
        let now = Self::now_ms();
        let items = self.displayed_recents();
        let Some(mut delay) = next_age_tick(now, items.iter().map(|i| i.when_ms)) else {
            return;
        };
        let mut last_labels: Vec<String> = items
            .iter()
            .map(|i| recent::relative_time(now, i.when_ms))
            .collect();
        self.recent_timer = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(delay + Duration::from_millis(50))
                    .await;
                let next = this.update(cx, |s, cx| -> Option<Duration> {
                    if !s.recent_open {
                        return None;
                    }
                    let now = Self::now_ms();
                    let items = s.displayed_recents();
                    let labels: Vec<String> = items
                        .iter()
                        .map(|i| recent::relative_time(now, i.when_ms))
                        .collect();
                    if labels != last_labels {
                        last_labels = labels;
                        cx.notify();
                    }
                    next_age_tick(now, items.iter().map(|i| i.when_ms))
                });
                match next {
                    Ok(Some(d)) => delay = d,
                    _ => return,
                }
            }
        }));
    }

    fn render_recents(&self, p: Palette, fill: bool, cx: &mut Context<Self>) -> Option<AnyElement> {
        let l = self.loaded.as_ref()?;
        if !l.history_on {
            return None;
        }
        let now = Self::now_ms();
        let rows = &l.merged_recents;
        let open = self.recent_open;
        let mut header = div()
            .id("sb-recent-header")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .px(px(8.0))
            .py(px(4.0))
            .cursor_pointer()
            .text_size(px(T_SMALL))
            .text_color(hsla(p.text_dim))
            .on_click(cx.listener(|s, _e, _w, cx| {
                s.recent_open = !s.recent_open;
                s.schedule_recent_tick(cx);
                cx.notify();
            }))
            .child(if open { "\u{25be}" } else { "\u{25b8}" })
            .child(div().flex_1().child("Recent"));
        if !rows.is_empty() {
            header = header.child(
                div()
                    .id("sb-recent-clear")
                    .px(px(4.0))
                    .rounded(px(R_CONTROL))
                    .hover(move |s| s.bg(hsla(p.hover)).text_color(hsla(p.text)))
                    .child("Clear")
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|s, _e, _w, cx| {
                        cx.stop_propagation();
                        s.clear_recents(cx);
                    })),
            );
        }
        let col = div()
            .id("sb-recent")
            .debug_selector(|| "sb-recent".to_string())
            .flex()
            .flex_col()
            .border_color(hsla(p.border))
            .child(header);
        // Under the bookmarks it is a section of its own height; as a view of its own it fills the
        // panel and its list scrolls.
        let mut col = if fill {
            col.flex_1().min_h(px(0.0)).overflow_hidden()
        } else {
            col.flex_none().max_h(px(RECENT_SECTION_MAX_H)).border_t_1()
        };
        if open {
            if rows.is_empty() {
                let quick_key = cx
                    .try_global::<crate::app::KeymapGlobal>()
                    .and_then(|k| k.0.label(&crate::actions::Action::QuickConnect));
                let mut list = div()
                    .id("sb-recent-list")
                    .flex()
                    .flex_col()
                    .overflow_y_scroll();
                if fill {
                    list = list.flex_1().min_h(px(0.0));
                }
                list = list.child(
                    div()
                        .px(px(10.0))
                        .py(px(6.0))
                        .text_size(px(T_SMALL))
                        .text_color(hsla(p.text_dim))
                        .child(quick_connect_recent_empty_text(quick_key.as_deref())),
                );
                col = col.child(list);
            } else {
                let count = rows.len();
                let rows_arc = l.merged_recents.clone();
                let me = cx.entity();
                let vlist = virtual_list(
                    "sb-recent-list",
                    count,
                    &self.recent_scroll,
                    &p,
                    move |range, _w, _cx| {
                        range
                            .filter_map(|i| {
                                let r = rows_arc.get(i)?;
                                let is_quick = matches!(&r.source, recent::Source::Quick(_));
                                let small =
                                    move |id: (&'static str, usize), label: &'static str| {
                                        div()
                                            .id(id)
                                            .flex_none()
                                            .px(px(5.0))
                                            .rounded(px(R_CONTROL))
                                            .text_size(px(T_CAPTION))
                                            .text_color(hsla(p.text_dim))
                                            .hover(move |s| {
                                                s.bg(hsla(p.hover)).text_color(hsla(p.text))
                                            })
                                            .child(label)
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation()
                                            })
                                    };
                                // The age is kept whole at the right; the rest of the line is what gets cut.
                                let detail = crate::ui::display::display_text(&r.detail, 60);
                                let what = if detail.is_empty() {
                                    format!("{} {}", r.mark.icon(), r.mark.text())
                                } else {
                                    format!("{} {} \u{b7} {}", r.mark.icon(), r.mark.text(), detail)
                                };
                                let when = recent::relative_time(now, r.when_ms);
                                let rows_connect = rows_arc.clone();
                                let me_connect = me.clone();
                                let mut row = div()
                                    .id(("sb-recent-row", i))
                                    .h(px(RECENT_ROW_HEIGHT))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(4.0))
                                    .pl(px(10.0))
                                    .pr(px(crate::ui::list::SCROLLBAR_GUTTER))
                                    .py(px(2.0))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(hsla(p.hover)))
                                    .on_click(move |_e, _w, cx| {
                                        if let Some(item) = rows_connect.get(i) {
                                            let src = item.source.clone();
                                            me_connect
                                                .update(cx, |s, cx| s.connect_recent_row(src, cx));
                                        }
                                    })
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.0))
                                            .flex()
                                            .flex_col()
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(px(T_SMALL))
                                                    .text_color(hsla(p.text_dim))
                                                    .child(crate::ui::display::title_text(
                                                        &r.label,
                                                        "(untitled)",
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .gap(px(4.0))
                                                    .text_size(px(T_CAPTION))
                                                    .text_color(hsla(p.text_dim))
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w(px(0.0))
                                                            .truncate()
                                                            .child(what),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex_none()
                                                            .child(format!("\u{b7} {when}")),
                                                    ),
                                            ),
                                    );
                                if is_quick {
                                    let rows_save = rows_arc.clone();
                                    let me_save = me.clone();
                                    row = row.child(
                                        small(("sb-recent-save", i), RECENT_SAVE_LABEL).on_click(
                                            move |_e, _w, cx| {
                                                cx.stop_propagation();
                                                if let Some(recent::Source::Quick(text)) =
                                                    rows_save.get(i).map(|item| &item.source)
                                                {
                                                    let text = text.clone();
                                                    me_save.update(cx, |_s, cx| {
                                                        cx.emit(AppRequest::SaveQuickAsBookmark(
                                                            text,
                                                        ))
                                                    });
                                                }
                                            },
                                        ),
                                    );
                                }
                                let rows_rm = rows_arc.clone();
                                let me_rm = me.clone();
                                Some(
                                    row.child(small(("sb-recent-remove", i), "\u{d7}").on_click(
                                        move |_e, _w, cx| {
                                            cx.stop_propagation();
                                            if let Some(item) = rows_rm.get(i) {
                                                let sources = item.sources();
                                                me_rm.update(cx, |s, cx| {
                                                    s.remove_recent(sources, cx)
                                                });
                                            }
                                        },
                                    ))
                                    .into_any_element(),
                                )
                            })
                            .collect()
                    },
                );
                let wrap = if fill {
                    div().flex_1().min_h(px(0.0)).w_full()
                } else {
                    div().flex_none().h(px(recent_list_height(count))).w_full()
                };
                col = col.child(wrap.child(vlist));
            }
        }
        Some(col.into_any_element())
    }

    /// Is the first-run screen (no bookmarks at all, no search) what the body shows?
    fn welcome_shown(&self) -> bool {
        self.loaded.as_ref().is_some_and(|l| {
            body_kind(
                l.nodes.is_empty(),
                self.rows.is_empty(),
                self.query.is_empty() && !self.has_active_filter(),
            ) == BodyKind::Welcome
        })
    }

    fn ssh_config_shown_open(&self) -> bool {
        ssh_config_list_open(self.ssh_config_open, self.welcome_shown())
    }

    fn render_ssh_config(&self, p: Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let l = self.loaded.as_ref()?;
        if let (true, Some(why)) = (l.ssh_hosts.is_empty(), &l.ssh_config_error) {
            let row = div()
                .id("sb-ssh-config-error")
                .flex_none()
                .h(px(26.0))
                .flex()
                .items_center()
                .px(px(8.0))
                .border_t_1()
                .border_color(hsla(p.border))
                .text_size(px(T_CAPTION))
                .text_color(hsla(p.warn))
                .truncate()
                .child(ssh_config_error_text(why));
            return Some(with_tooltip(row, why.clone(), p).into_any_element());
        }
        if l.ssh_hosts.is_empty() {
            return None;
        }
        let welcome = self.welcome_shown();
        let open = ssh_config_list_open(self.ssh_config_open, welcome);
        let count = l.ssh_hosts.len();
        let mut header = div()
            .id("sb-ssh-config-header")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .px(px(8.0))
            .py(px(4.0))
            .cursor_pointer()
            .text_size(px(12.0))
            .text_color(hsla(p.text_dim))
            .on_click(cx.listener(move |s, _e, _w, cx| {
                s.ssh_config_open = Some(!open);
                cx.notify();
            }))
            .child(if open { "\u{25be}" } else { "\u{25b8}" })
            .child(div().flex_1().child(format!("SSH Config ({count})")));
        // On the first-run screen the big "Import N hosts..." button does this: one button, not two.
        if !welcome {
            header = header.child(
                div()
                    .id("sb-ssh-config-import")
                    .px(px(4.0))
                    .rounded(px(R_CONTROL))
                    .hover(move |s| s.bg(hsla(p.hover)).text_color(hsla(p.text)))
                    .child(SSH_CONFIG_IMPORT_LABEL)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|_s, _e, _w, cx| {
                        cx.stop_propagation();
                        cx.emit(AppRequest::Open(DialogKind::SshConfigImport {
                            preselect: None,
                        }));
                    })),
            );
        }
        let mut col = div()
            .id("sb-ssh-config")
            .flex()
            .flex_col()
            .flex_none()
            .max_h(px(ssh_config_max_h(welcome)))
            .border_t_1()
            .border_color(hsla(p.border))
            .child(header);
        if open {
            let me = cx.entity();
            let hosts = l.ssh_hosts.clone();
            let vlist = virtual_list(
                "sb-ssh-config-list",
                count,
                &self.ssh_scroll,
                &p,
                move |range, _w, _cx| {
                    range
                        .filter_map(|ix| {
                            let h = hosts.get(ix)?;
                            let label = crate::ui::display::title_text(&h.alias, "(unnamed)");
                            let detail = crate::ssh_import::format_endpoint(
                                &h.hostname,
                                h.user.as_deref(),
                                h.port,
                            );
                            let hosts_click = hosts.clone();
                            let me_click = me.clone();
                            let hosts_menu = hosts.clone();
                            let me_menu = me.clone();
                            Some(
                                div()
                                    .id(("sb-ssh-row", ix))
                                    .h(px(SSH_ROW_HEIGHT))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.0))
                                    .pl(px(10.0))
                                    .pr(px(crate::ui::list::SCROLLBAR_GUTTER))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(hsla(p.hover)))
                                    .on_click(move |e: &ClickEvent, _w, cx| {
                                        if ssh_row_click_connects(e.click_count())
                                            && let Some(host) = hosts_click.get(ix)
                                        {
                                            let alias = host.alias.clone();
                                            me_click.update(cx, |_s, cx| {
                                                cx.emit(AppRequest::ConnectQuick(alias));
                                            });
                                        }
                                    })
                                    .on_mouse_down(MouseButton::Right, move |ev, window, cx| {
                                        let pos = ev.position;
                                        if let Some(host) = hosts_menu.get(ix).cloned() {
                                            me_menu.update(cx, |s, cx| {
                                                window.focus(&s.focus);
                                                s.open_ssh_menu(host, pos, window, cx);
                                            });
                                        }
                                        cx.stop_propagation();
                                    })
                                    .child(
                                        div().w(px(12.0)).text_color(hsla(p.accent_fg)).child("@"),
                                    )
                                    .child(
                                        div()
                                            .flex_none()
                                            .max_w(px(130.0))
                                            .truncate()
                                            .text_size(px(T_SMALL))
                                            .text_color(hsla(p.text))
                                            .child(label),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(px(T_CAPTION))
                                            .text_color(hsla(p.text_dim))
                                            .child(detail),
                                    )
                                    .into_any_element(),
                            )
                        })
                        .collect()
                },
            );
            col = col.child(
                div()
                    .flex_none()
                    .h(px(ssh_list_height(count, welcome)))
                    .w_full()
                    .child(vlist),
            );
        }
        Some(col.into_any_element())
    }

    fn render_empty(&self, p: Palette, cx: &mut Context<Self>) -> AnyElement {
        if self.compact {
            // Above the Files view: one line, so the files keep the room.
            let link = |id: &'static str, label: &'static str| {
                let hover = p.hover;
                div()
                    .id(id)
                    .flex_none()
                    .px(px(3.0))
                    .rounded(px(R_CONTROL))
                    .cursor_pointer()
                    .text_color(hsla(p.accent_fg))
                    .underline()
                    .hover(move |s| s.bg(hsla(hover)))
                    .child(label)
            };
            return div()
                .id("sb-empty-line")
                .h(px(30.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .px(px(10.0))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(px(T_SMALL))
                .text_color(hsla(p.text_dim))
                .child(div().flex_none().child("No bookmarks yet \u{b7}"))
                .child(
                    link("sb-empty-new", EMPTY_NEW_COMPACT)
                        .on_click(cx.listener(|s, _e, _w, cx| s.new_bookmark_in_selection(cx))),
                )
                .child(div().flex_none().child("\u{b7}"))
                .child(
                    link("sb-empty-import", EMPTY_IMPORT_COMPACT).on_click(cx.listener(
                        |_s, _e, _w, cx| cx.emit(AppRequest::Open(DialogKind::ImportBookmarks)),
                    )),
                )
                .into_any_element();
        }

        let ssh_hosts = self.loaded.as_ref().map_or(0, |l| l.ssh_hosts.len());
        let ssh_note = welcome_ssh_note(ssh_hosts);
        let mut welcome = div()
            .id("sb-welcome")
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .p(px(14.0))
            .text_color(hsla(p.text))
            .child(div().text_size(px(T_HEADING)).child("No bookmarks yet"))
            .child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child("Save the hosts you connect to so they are one double-click away."),
            );
        if let Some(note) = ssh_note {
            // The hosts NekoTerm found are the quickest start: first, in words, with the button.
            welcome = welcome
                .child(
                    div()
                        .text_size(px(T_SMALL))
                        .text_color(hsla(p.text))
                        .child(note),
                )
                .child(button(
                    "sb-empty-import-ssh",
                    welcome_ssh_import_label(ssh_hosts),
                    ButtonKind::Primary,
                    true,
                    &p,
                    cx.listener(|_s, _e, _w, cx| {
                        cx.emit(AppRequest::Open(DialogKind::SshConfigImport {
                            preselect: None,
                        }))
                    }),
                ));
        }
        welcome = welcome
            .child(button(
                "sb-empty-new",
                EMPTY_BUTTONS[0],
                if ssh_hosts > 0 {
                    ButtonKind::Secondary
                } else {
                    ButtonKind::Primary
                },
                true,
                &p,
                cx.listener(|s, _e, _w, cx| s.new_bookmark_in_selection(cx)),
            ))
            .child(button(
                "sb-empty-import",
                EMPTY_BUTTONS[1],
                ButtonKind::Secondary,
                true,
                &p,
                cx.listener(|_s, _e, _w, cx| {
                    cx.emit(AppRequest::Open(DialogKind::ImportBookmarks))
                }),
            ));
        welcome.into_any_element()
    }
    fn env_labels_cached(
        &mut self,
        current: &Arc<nekoterm_store::settings::AppSettings>,
    ) -> Arc<Vec<nekoterm_store::env_label::EnvLabel>> {
        if let Some((cached_settings, cached_labels)) = &self.label_cache {
            if Arc::ptr_eq(cached_settings, current) {
                return cached_labels.clone();
            }
            if cached_settings
                .extra
                .get(nekoterm_store::env_label::SETTING_KEY)
                == current.extra.get(nekoterm_store::env_label::SETTING_KEY)
            {
                let labels = cached_labels.clone();
                self.label_cache = Some((current.clone(), labels.clone()));
                return labels;
            }
        }
        let labels = Arc::new(nekoterm_store::env_label::labels(
            current.extra.get(nekoterm_store::env_label::SETTING_KEY),
        ));
        self.label_cache = Some((current.clone(), labels.clone()));
        labels
    }
}

/// The palette the sidebar draws with: the global one (theme, focus ring) with the see-through
/// levels of the sidebar's own window (own: chrome and ground opacity, pushed by that window's
/// root). The global palette's levels are the active window's, which a background window's
/// sidebar must not follow. None until the root has pushed them: the global levels.
pub fn sidebar_palette(own: Option<(f32, f32)>, global: Palette) -> Palette {
    let mut p = global;
    if let Some((chrome, ground)) = own {
        p.set_see_through(chrome, ground);
    }
    p
}

impl Render for Sidebar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::stats::trace("sidebar-render");
        let p = self.pal(cx);
        self.search.update(cx, |f, _| f.set_palette(p));
        let me = cx.entity();
        let focused = self.focus.is_focused(window);
        let app_settings = crate::app::settings(cx);
        let app_profiles = crate::app::profiles(cx);
        let labels = self.env_labels_cached(&app_settings);

        // The Recent view of the left panel: this list alone, filling the panel.
        if self.part == SidebarPart::Recent {
            let mut root = div()
                .id("sidebar")
                .debug_selector(|| "sidebar".to_string())
                .size_full()
                .flex()
                .flex_col()
                .bg(hsla(p.panel))
                .text_color(hsla(p.text));
            root = match self.render_recents(p, true, cx) {
                Some(r) => root.child(r),
                None => root.child(
                    div()
                        .p(px(14.0))
                        .text_size(px(T_SMALL))
                        .text_color(hsla(p.text_dim))
                        .child(if self.loaded.is_some() {
                            "Connection history is off, so there is no Recent list."
                        } else {
                            "Loading..."
                        }),
                ),
            };
            if let Some((m, _, _)) = &self.menu {
                m.update(cx, |m, _| m.set_palette(p));
                root = root.child(m.clone());
            }
            return root;
        }

        let header_btn = |id: &'static str, label: &'static str, active: bool| {
            let (bg, fg, border) = if active {
                (p.accent, p.accent_text, p.accent)
            } else {
                (p.raised, p.text, p.border)
            };
            div()
                .id(id)
                .debug_selector(move || id.to_string())
                .flex_none()
                .h(px(26.0))
                .px(px(4.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(border))
                .bg(hsla(bg))
                .text_size(px(T_CAPTION))
                .text_color(hsla(fg))
                .cursor_pointer()
                .hover(move |s| {
                    if active {
                        s.bg(hsla(p.accent.mix(p.text, 0.12)))
                    } else {
                        s.bg(hsla(p.hover))
                    }
                })
                .child(label)
        };
        let filter_active = self.show_filter_bar() || self.sort_mode != SortMode::Manual;
        // The header is the search box (with the filter button inside it) and one "+". Quick
        // connect, containers and host discovery are in the tab bar's "+" menu: this panel is
        // for the saved bookmarks.
        let filter_btn = {
            let fg = if filter_active {
                p.accent_fg
            } else {
                p.text_dim
            };
            let mut b = div()
                .id("sb-filter-toggle")
                .debug_selector(|| "sb-filter-toggle".to_string())
                .flex_none()
                .w(px(20.0))
                .h(px(20.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(R_CONTROL))
                .text_size(px(13.0))
                .text_color(hsla(fg))
                .cursor_pointer()
                .hover(move |s| s.bg(hsla(p.hover)).text_color(hsla(p.text)))
                .child("\u{2261}")
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|s, _e, _w, cx| {
                    cx.stop_propagation();
                    s.toggle_filter_bar(cx);
                }));
            if filter_active {
                b = b.bg(crate::ui::palette::hsla_a(p.accent, 0.18));
            }
            with_tooltip(
                b,
                if filter_active {
                    "Filter & sort bookmarks (on)"
                } else {
                    "Filter & sort bookmarks"
                },
                p,
            )
        };
        let search_box = div()
            .debug_selector(|| "sb-search-box".to_string())
            .flex_1()
            .min_w(px(0.0))
            .relative()
            .child(self.search.clone())
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .right(px(3.0))
                    .flex()
                    .items_center()
                    .child(filter_btn),
            );
        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .p(px(6.0))
            .child(search_box)
            .child(with_tooltip(
                header_btn("sb-add", "+", false)
                    .relative()
                    .child({
                        let cell = self.add_btn_bounds.clone();
                        canvas(move |b, _w, _cx| cell.set(b), |_, _, _, _| {})
                            .absolute()
                            .size_full()
                    })
                    .on_click(cx.listener(|s, e: &ClickEvent, window, cx| {
                        s.open_add_menu(crate::ui::menu::press_position(e), window, cx)
                    })),
                "New bookmark or group",
                p,
            ));

        let filter_strip = self.show_filter_bar().then(|| {
            let chip_btn = |id: (&'static str, usize), label: String, active: bool| {
                let (bg, fg, border) = if active {
                    (p.accent, p.accent_text, p.accent)
                } else {
                    (p.raised, p.text_dim, p.border)
                };
                div()
                    .id(id)
                    .flex_none()
                    .px(px(5.0))
                    .py(px(1.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(border))
                    .bg(hsla(bg))
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(fg))
                    .cursor_pointer()
                    .hover(move |s| {
                        if active {
                            s
                        } else {
                            s.bg(hsla(p.hover)).text_color(hsla(p.text))
                        }
                    })
                    .child(label)
            };
            let mut proto_row = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(3.0));
            for (i, pf) in ProtocolFilter::ALL.into_iter().enumerate() {
                proto_row = proto_row.child(
                    chip_btn(
                        ("sb-proto", i),
                        pf.label().into(),
                        self.protocol_filter == pf,
                    )
                    .on_click(cx.listener(move |s, _e, _w, cx| s.set_protocol_filter(pf, cx))),
                );
            }
            if let Some(tag) = &self.tag_filter {
                let tag_disp = crate::ui::display::display_text(tag, 18);
                let tag_c = tag.clone();
                proto_row = proto_row.child(
                    chip_btn(("sb-tag-clear", 0), format!("#{tag_disp} \u{00d7}"), true).on_click(
                        cx.listener(move |s, _e, _w, cx| s.toggle_tag_filter(tag_c.clone(), cx)),
                    ),
                );
            }
            let mut sort_row = div().flex().flex_row().items_center().gap(px(3.0)).child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child("Sort:"),
            );
            for (i, sm) in SortMode::ALL.into_iter().enumerate() {
                sort_row = sort_row.child(
                    chip_btn(("sb-sort", i), sm.label().into(), self.sort_mode == sm)
                        .on_click(cx.listener(move |s, _e, _w, cx| s.set_sort_mode(sm, cx))),
                );
            }
            div()
                .id("sb-filter-strip")
                .flex()
                .flex_col()
                .gap(px(3.0))
                .px(px(6.0))
                .pb(px(5.0))
                .border_b_1()
                .border_color(hsla(p.border))
                .child(proto_row)
                .child(sort_row)
        });

        let body: AnyElement = match &self.loaded {
            None => {
                let msg = "Loading...";
                div()
                    .p(px(14.0))
                    .text_color(hsla(p.text_dim))
                    .child(msg)
                    .into_any_element()
            }
            // The first-run welcome when there are no bookmarks at all (Recent entries from a quick
            // connect do not change that), not when a search found none.
            Some(l)
                if body_kind(
                    l.nodes.is_empty(),
                    self.rows.is_empty(),
                    self.query.is_empty() && !self.has_active_filter(),
                ) == BodyKind::Welcome =>
            {
                self.render_empty(p, cx)
            }
            Some(_) if self.rows.is_empty() => {
                let mut empty = div()
                    .p(px(14.0))
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .text_color(hsla(p.text_dim))
                    .child(if !self.query.is_empty() {
                        if self.shown_search_note() == Some(SearchNote::Failed) {
                            format!(
                                "{} for \"{}\"",
                                search_note_text(SearchNote::Failed, SEARCH_LIMIT),
                                crate::ui::display::title_text(&self.query, "")
                            )
                        } else {
                            format!(
                                "No matches for \"{}\"",
                                crate::ui::display::title_text(&self.query, "")
                            )
                        }
                    } else if self.has_active_filter() {
                        "No matching bookmarks".to_string()
                    } else {
                        "Nothing to show".to_string()
                    });
                if self.has_active_filter() {
                    empty = empty.child(button(
                        "sb-clear-filters",
                        "Clear filters",
                        ButtonKind::Secondary,
                        true,
                        &p,
                        cx.listener(|s, _e, _w, cx| s.clear_filters(cx)),
                    ));
                }
                empty.into_any_element()
            }
            Some(l) => {
                let rows = self.rows.clone();
                let index = l.index.clone();
                let selected = self.selected_key.clone();
                let hint = self.hint.clone();
                let active_tag = self.tag_filter.clone();
                let filtered = self.has_active_filter();
                let me2 = me.clone();
                let dragging = cx.has_active_drag();
                let reorderable = !self.reordering_disabled();
                let list = virtual_list(
                    "sb-list",
                    rows.len(),
                    &self.scroll,
                    &p,
                    move |range, _w, _cx| {
                        let profile_env =
                            |pid: Option<&str>| profile_env_for(&app_settings, &app_profiles, pid);
                        range
                            .filter_map(|ix| {
                                let r = rows.get(ix)?;
                                let info = index.get(&r.key);
                                let sel = selected.as_deref() == Some(r.key.as_str());
                                Some(Sidebar::row_element(
                                    ix,
                                    r,
                                    info,
                                    sel,
                                    focused,
                                    hint.as_ref(),
                                    dragging,
                                    reorderable,
                                    row_dot(info, &index, &labels, &profile_env, &p),
                                    active_tag.as_deref(),
                                    filtered,
                                    p,
                                    &me2,
                                ))
                            })
                            .collect()
                    },
                );
                let bounds_cell = self.list_bounds.clone();
                let me_move = me.clone();
                let me_drop = me.clone();
                div()
                    .id("sb-list-area")
                    .relative()
                    .size_full()
                    .on_drag_move::<DragPayload>(move |ev: &DragMoveEvent<DragPayload>, _w, cx| {
                        let key = ev.drag(cx).key.clone();
                        let pos = ev.event.position;
                        me_move.update(cx, |s, cx| s.drag_moved(pos, &key, cx));
                    })
                    .on_drop::<DragPayload>(move |pl, _w, cx| {
                        let pl = pl.clone();
                        me_drop.update(cx, |s, cx| s.dropped(&pl, cx));
                    })
                    .child(list)
                    .child(
                        canvas(
                            move |b, _w, _cx| bounds_cell.set(b),
                            |_, _, _, _| crate::stats::trace("sidebar-paint"),
                        )
                        .absolute()
                        .size_full(),
                    )
                    .into_any_element()
            }
        };

        let mut root = div()
            .id("sidebar")
            .debug_selector(|| "sidebar".to_string())
            .size_full()
            .flex()
            .flex_col()
            .bg(p.chrome_inner(p.panel))
            .text_color(hsla(p.text))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "down"
                    && this.search.read(cx).focus_handle(cx).is_focused(window)
                {
                    this.focus_list_first(window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(header)
            .children(filter_strip)
            .children(
                (self.shown_search_note() == Some(SearchNote::Capped)).then(|| {
                    div()
                        .id("sb-search-capped")
                        .px(px(8.0))
                        .pb(px(4.0))
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.text_dim))
                        .child(search_note_text(SearchNote::Capped, SEARCH_LIMIT))
                }),
            )
            .child({
                let mut b = div()
                    .id("sb-body")
                    .flex_1()
                    .min_h(px(0.0))
                    // What does not fit stays inside (the welcome scrolls): nothing is drawn over
                    // the Recent section or the Files view below.
                    .overflow_hidden()
                    .border_1()
                    .border_color(if focused {
                        hsla(p.focus_ring)
                    } else {
                        p.chrome_inner(p.panel)
                    })
                    .track_focus(&self.focus)
                    .key_context("Sidebar")
                    .on_key_down(cx.listener(Self::on_key));
                b = b.child(body);
                b
            });
        if let Some(l) = self.render_layouts(p, cx) {
            root = root.child(l);
        }
        if self.part == SidebarPart::Full
            && let Some(r) = self.render_recents(p, false, cx)
        {
            root = root.child(r);
        }
        if let Some(s) = self.render_ssh_config(p, cx) {
            root = root.child(s);
        }
        if let Some((m, _, _)) = &self.menu {
            m.update(cx, |m, _| m.set_palette(p));
            root = root.child(m.clone());
        }
        root
    }
}

// ======================================================================= dialogs

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteModeChoice {
    Everything,
    KeepContents,
}

struct GroupDeleteDialog {
    name: String,
    on_choice: Rc<dyn Fn(DeleteModeChoice, &mut Window, &mut gpui::App)>,
    focus: FocusHandle,
    palette: Palette,
    owner: gpui::WeakEntity<Sidebar>,
}

impl Focusable for GroupDeleteDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl GroupDeleteDialog {
    fn choose(&mut self, c: DeleteModeChoice, window: &mut Window, cx: &mut Context<Self>) {
        let f = self.on_choice.clone();
        close_dialog(&self.owner, cx);
        window.defer(cx, move |w, cx| f(c, w, cx));
    }
}

impl Render for GroupDeleteDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The palette the dialog was opened with (its own window's), not the global one.
        let p = self.palette;
        let body =
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(format!(
                    "What should happen to what is inside \"{}\"?",
                    self.name
                ))
                .child(div().text_color(hsla(p.text_dim)).child(
                    "Deleting everything also removes the saved passwords of those bookmarks.",
                ))
                .into_any_element();
        let footer = dialog_footer()
            .child(button(
                "gd-cancel",
                "Cancel",
                ButtonKind::Secondary,
                true,
                &p,
                cx.listener(|t, _e, _w, cx| close_dialog(&t.owner, cx)),
            ))
            .child(button(
                "gd-keep",
                "Keep contents (move up one level)",
                ButtonKind::Secondary,
                true,
                &p,
                cx.listener(|t, _e, w, cx| t.choose(DeleteModeChoice::KeepContents, w, cx)),
            ))
            .child(button(
                "gd-all",
                "Delete everything",
                ButtonKind::Danger,
                true,
                &p,
                cx.listener(|t, _e, w, cx| t.choose(DeleteModeChoice::Everything, w, cx)),
            ))
            .into_any_element();
        div()
            .id("group-delete-dialog")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|t, ev: &KeyDownEvent, w, cx| {
                if dialog_key(ev, w, cx) == Some(ModalKey::Cancel) {
                    close_dialog(&t.owner, cx);
                    cx.stop_propagation();
                }
            }))
            .child(modal_frame(
                &p,
                window,
                "Delete group",
                520.0,
                body,
                Some(footer),
            ))
    }
}

struct MoveDialog {
    title: String,
    /// The line above the choice and the label of the accept button.
    heading: String,
    ok_label: String,
    select: Entity<Select>,
    on_pick: Rc<dyn Fn(Option<String>, &mut Window, &mut gpui::App)>,
    focus: FocusHandle,
    palette: Palette,
    owner: gpui::WeakEntity<Sidebar>,
}

impl Focusable for MoveDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl MoveDialog {
    fn accept(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chosen = self
            .select
            .read(cx)
            .selected()
            .map(str::to_string)
            .filter(|s| !s.is_empty());
        let f = self.on_pick.clone();
        close_dialog(&self.owner, cx);
        window.defer(cx, move |w, cx| f(chosen, w, cx));
    }
}

impl Render for MoveDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The palette the dialog was opened with (its own window's), not the global one.
        let p = self.palette;
        self.select.update(cx, |s, _| s.set_palette(p));
        let body = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(self.heading.clone())
            .child(self.select.clone())
            .into_any_element();
        let footer = dialog_footer()
            .child(button(
                "mv-cancel",
                "Cancel",
                ButtonKind::Secondary,
                true,
                &p,
                cx.listener(|t, _e, _w, cx| close_dialog(&t.owner, cx)),
            ))
            .child(button(
                "mv-ok",
                self.ok_label.clone(),
                ButtonKind::Primary,
                true,
                &p,
                cx.listener(|t, _e, w, cx| t.accept(w, cx)),
            ))
            .into_any_element();
        div()
            .id("move-dialog")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|t, ev: &KeyDownEvent, w, cx| {
                if dialog_key(ev, w, cx) == Some(ModalKey::Cancel) {
                    close_dialog(&t.owner, cx);
                    cx.stop_propagation();
                }
            }))
            .child(modal_frame(
                &p,
                window,
                self.title.clone(),
                420.0,
                body,
                Some(footer),
            ))
    }
}

/// Custom dialogs cannot be subscribed to by the root (the view is type-erased): they ask
/// the sidebar to emit `CloseDialogOf` with their own identity, so the root closes that dialog
/// and never another one that happens to be on top.
fn close_dialog<V: 'static>(owner: &gpui::WeakEntity<Sidebar>, cx: &mut Context<V>) {
    let id = cx.entity_id();
    let _ = owner.update(cx, |_, cx| cx.emit(AppRequest::CloseDialogOf(id)));
}

// ========================================================================== tests

#[cfg(test)]
mod tests {
    fn bookmark_menu(kind: &str, ended_here: bool) -> Vec<(String, String)> {
        bookmark_menu_items(kind, false, ended_here)
            .into_iter()
            .map(|i| (i.id, i.label))
            .collect()
    }

    // scrub 3 B4-5: one Connect row; the second appears only where the two differ.
    #[test]
    fn the_bookmark_menu_has_one_connect_row_unless_the_active_tab_has_ended() {
        let live = bookmark_menu("ssh", false);
        assert_eq!(
            live.iter()
                .filter(|(i, _)| i.starts_with("connect"))
                .count(),
            2
        ); // connect + connect_fresh
        assert!(live.iter().any(|(i, l)| i == "connect" && l == "Connect"));
        assert!(!live.iter().any(|(i, _)| i == "connect_tab"));
        let ended = bookmark_menu("ssh", true);
        assert!(
            ended
                .iter()
                .any(|(i, l)| i == "connect" && l.contains("replaces the ended tab"))
        );
        assert!(
            ended
                .iter()
                .any(|(i, l)| i == "connect_tab" && l == "Connect in new tab")
        );
    }

    // scrub 3 B4-3: the sidebar item opens the Server view, so it does not say "pane".
    #[test]
    fn the_bookmark_files_item_does_not_promise_a_pane() {
        let m = bookmark_menu("ssh", false);
        let l = m
            .iter()
            .find(|(i, _)| i == "open_files")
            .map(|(_, l)| l.as_str());
        assert_eq!(l, Some("Open files"));
    }

    // scrub 3 B1-7: a bookmark has the label item a folder has.
    #[test]
    fn bookmark_and_folder_menus_both_have_the_environment_label_item() {
        for kind in ["ssh", "local", "telnet"] {
            assert!(
                bookmark_menu(kind, false)
                    .iter()
                    .any(|(i, l)| i == "env_label" && l == "Environment label...")
            );
        }
        assert!(group_menu_items(false).iter().any(|i| i.id == "env_label"));
    }

    // scrub 3 B3-4
    #[test]
    fn the_first_run_says_how_many_ssh_config_hosts_were_found_and_offers_them() {
        assert_eq!(welcome_ssh_note(0), None);
        assert_eq!(
            welcome_ssh_note(1).as_deref(),
            Some("Found 1 host in your SSH config.")
        );
        assert_eq!(
            welcome_ssh_note(3).as_deref(),
            Some("Found 3 hosts in your SSH config.")
        );
        assert_eq!(welcome_ssh_import_label(3), "Import 3 hosts...");
        assert_eq!(welcome_ssh_import_label(1), "Import 1 host...");
        assert!(
            ssh_config_list_open(None, true),
            "open on the first-run screen"
        );
        assert!(
            !ssh_config_list_open(None, false),
            "collapsed once there are bookmarks"
        );
        // The header toggle still works on the first-run screen, and a choice is kept.
        assert!(!ssh_config_list_open(Some(false), true));
        assert!(ssh_config_list_open(Some(true), false));
        assert!(ssh_config_max_h(true) > ssh_config_max_h(false));
    }

    #[test]
    fn a_double_click_on_an_ssh_config_row_connects_once() {
        assert!(ssh_row_click_connects(1));
        assert!(!ssh_row_click_connects(2));
        assert!(!ssh_row_click_connects(3));
    }

    #[test]
    fn new_independent_connection_sits_above_delete_and_edit_keeps_its_row() {
        let ids = |kind: &str| -> Vec<String> {
            bookmark_menu_items(kind, false, false)
                .into_iter()
                .map(|i| i.id)
                .collect()
        };
        let ssh = ids("ssh");
        assert_eq!(ssh[2], "edit", "Edit follows Connect and Open files");
        assert_eq!(ssh.last().map(String::as_str), Some("delete"));
        assert_eq!(ssh[ssh.len() - 2], "connect_fresh");
        let other = ids("telnet");
        assert!(!other.contains(&"connect_fresh".to_string()));
        assert_eq!(other.last().map(String::as_str), Some("delete"));
    }

    use super::*;
    use nekoterm_store::bookmarks::build_tree;
    use nekoterm_store::model::Group;

    // ---- audit 5 item 14

    #[test]
    fn an_unreadable_ssh_config_is_an_error_not_an_empty_list() {
        let (hosts, err) = ssh_config_read::<u8, _>(Err("cannot read config: denied"));
        assert!(hosts.is_empty());
        assert_eq!(err.as_deref(), Some("cannot read config: denied"));
        let (hosts, err) = ssh_config_read::<u8, &str>(Ok(vec![1, 2]));
        assert_eq!(hosts, vec![1, 2]);
        assert_eq!(err, None);
        let long = "configuration: cannot read C:/Users/someone/.ssh/config: Access is denied.";
        let t = ssh_config_error_text(long);
        assert!(t.ends_with("Access is denied."), "{t}");
        assert!(!t.contains("someone"), "{t}");
        assert!(ssh_config_error_text("denied").contains("denied"));
    }

    #[test]
    fn move_is_off_with_its_reason_while_reordering_is_off() {
        let on = move_items(false);
        assert!(on.iter().all(|i| i.enabled));
        assert_eq!(on[0].label, "Move up");
        assert_eq!(on[1].label, "Move down");
        let off = move_items(true);
        assert!(off.iter().all(|i| !i.enabled));
        assert_eq!(off[0].id, "up");
        assert_eq!(off[1].id, "down");
        assert!(off[0].label.starts_with("Move up"));
        assert!(off[0].label.contains("sorted, filtered or searching"));
        assert!(off[1].label.contains("sorted, filtered or searching"));
    }

    #[test]
    fn a_failed_search_shows_no_hits_and_says_so() {
        let ((q, hits), note) = search_state::<()>("beta", Err(()), 500);
        assert_eq!(q, "beta");
        assert!(hits.is_empty());
        assert_eq!(note, Some(SearchNote::Failed));
        assert_eq!(
            search_note_text(SearchNote::Failed, 500),
            "The search failed"
        );
    }

    #[test]
    fn a_search_that_reached_the_limit_says_first_n() {
        let ids: Vec<String> = (0..4).map(|i| i.to_string()).collect();
        let ((_, hits), note) = search_state::<()>("a", Ok(ids.clone()), 3);
        assert_eq!(note, Some(SearchNote::Capped));
        assert_eq!(hits.len(), 3, "only the first 3 are shown");
        // Exactly the limit is not a cap.
        let ((_, hits), note) = search_state::<()>("a", Ok(ids[..3].to_vec()), 3);
        assert_eq!(note, None);
        assert_eq!(hits.len(), 3);
        assert_eq!(
            search_note_text(SearchNote::Capped, 500),
            "Search stopped at 500 matches"
        );
    }

    #[test]
    fn a_recent_edit_tells_the_other_windows_whenever_it_wrote() {
        let ok = recent_write_effects::<()>(&Some(Ok(())));
        assert!(ok.tell_other_windows && !ok.toast_error);
        let failed = recent_write_effects(&Some(Err(())));
        assert!(failed.tell_other_windows && failed.toast_error);
        let no_store = recent_write_effects::<()>(&None);
        assert!(!no_store.tell_other_windows && !no_store.toast_error);
    }

    #[test]
    fn closing_the_filter_bar_resets_a_sort_too() {
        assert!(closing_filter_bar_resets(
            ProtocolFilter::All,
            None,
            SortMode::Name
        ));
        assert!(closing_filter_bar_resets(
            ProtocolFilter::All,
            None,
            SortMode::Recent
        ));
        assert!(closing_filter_bar_resets(
            ProtocolFilter::All,
            Some("x"),
            SortMode::Manual
        ));
        assert!(!closing_filter_bar_resets(
            ProtocolFilter::All,
            None,
            SortMode::Manual
        ));
    }

    #[test]
    fn the_folder_number_says_what_it_counts() {
        assert_eq!(
            folder_count_tip(3, false),
            "3 items directly in this folder (not counting what is inside its subfolders)"
        );
        assert_eq!(
            folder_count_tip(1, true),
            "1 matching item directly in this folder (not counting what is inside its subfolders)"
        );
    }

    #[test]
    fn body_is_the_welcome_with_no_bookmarks_even_when_recents_exist() {
        // After a quick connect: no bookmarks, no rows, an empty search.
        assert_eq!(body_kind(true, true, true), BodyKind::Welcome);
        // A search that finds nothing is not the welcome.
        assert_eq!(body_kind(true, true, false), BodyKind::NoRows);
        assert_eq!(body_kind(false, true, false), BodyKind::NoRows);
        assert_eq!(body_kind(false, true, true), BodyKind::NoRows);
        assert_eq!(body_kind(false, false, true), BodyKind::List);
    }

    fn grp(id: &str, parent: Option<&str>, order: i64) -> Group {
        Group {
            id: id.into(),
            name: format!("name-{id}"),
            parent_id: parent.map(str::to_string),
            color: None,
            sort_order: order,
            created_at: 0,
            updated_at: 0,
            extra: Default::default(),
        }
    }

    trait EnvForTest {
        fn set_env_label_for_test(&mut self, id: &str);
    }
    impl EnvForTest for Group {
        fn set_env_label_for_test(&mut self, id: &str) {
            nekoterm_store::env_label::set_extra(&mut self.extra, Some(id));
        }
    }

    fn bm(id: &str, group: Option<&str>, order: i64, used: Option<i64>) -> BookmarkSummary {
        BookmarkSummary {
            id: id.into(),
            title: format!("title-{id}"),
            group_id: group.map(str::to_string),
            kind: "ssh".into(),
            host: "h".into(),
            username: "u".into(),
            tags: vec![],
            color: None,
            env_label: None,
            profile_id: None,
            sort_order: order,
            last_used_at: used,
            use_count: 0,
        }
    }

    fn sample() -> Tree {
        build_tree(
            vec![
                grp("g1", None, 0),
                grp("g2", None, 1),
                grp("g1a", Some("g1"), 0),
            ],
            vec![
                bm("b1", Some("g1"), 0, None),
                bm("b2", Some("g1"), 1, Some(5)),
                bm("b3", Some("g1a"), 0, None),
                bm("b4", None, 0, None),
            ],
        )
    }

    fn keys(rows: &[FlatRow]) -> Vec<&str> {
        rows.iter().map(|r| r.key.as_str()).collect()
    }

    #[test]
    fn nodes_and_index_cover_everything() {
        let (nodes, index) = build_nodes(sample());
        assert_eq!(index.len(), 7);
        let rows = rebuild_rows(
            &nodes,
            &["g1".to_string(), "g1a".to_string()].into_iter().collect(),
            None,
        );
        // Groups first, then bookmarks, depth-first.
        assert_eq!(keys(&rows), vec!["g1", "g1a", "b3", "b1", "b2", "g2", "b4"]);
        let collapsed = rebuild_rows(&nodes, &HashSet::new(), None);
        assert_eq!(keys(&collapsed), vec!["g1", "g2", "b4"]);
    }

    #[test]
    fn filter_shows_matches_with_their_ancestors() {
        let (nodes, _) = build_nodes(sample());
        let f = filter_set(&["b3".to_string()]);
        let rows = rebuild_rows(&nodes, &HashSet::new(), Some(&f));
        assert_eq!(
            keys(&rows),
            vec!["g1", "g1a", "b3"],
            "ancestors forced open, others hidden"
        );
        let none = rebuild_rows(&nodes, &HashSet::new(), Some(&filter_set(&[])));
        assert!(none.is_empty());
    }

    #[test]
    fn the_recent_section_follows_the_history_settings() {
        use nekoterm_store::history::QuickConnectEntry as E;
        let entry = E {
            text: "a@b".into(),
            used_at: 1,
            use_count: 1,
        };
        let (mut asked_q, mut asked_b) = (None, None);
        let off = recents_for::<()>(
            false,
            50,
            |n| {
                asked_q = Some(n);
                Ok(vec![entry.clone()])
            },
            |n| {
                asked_b = Some(n);
                Ok(Vec::new())
            },
        )
        .unwrap();
        assert_eq!((off.0.len(), off.1.len(), off.2), (0, 0, false));
        assert_eq!(
            (asked_q, asked_b),
            (None, None),
            "history off: nothing is read"
        );
        let on = recents_for::<()>(
            true,
            50,
            |n| {
                asked_q = Some(n);
                Ok(vec![entry.clone()])
            },
            |n| {
                asked_b = Some(n);
                Ok(Vec::new())
            },
        )
        .unwrap();
        assert_eq!((on.0.len(), on.2), (1, true));
        assert_eq!(
            (asked_q, asked_b),
            (Some(recent::LIMIT), Some(recent::LIMIT))
        );
        recents_for::<()>(
            true,
            3,
            |n| {
                asked_q = Some(n);
                Ok(Vec::new())
            },
            |_| Ok(Vec::new()),
        )
        .unwrap();
        assert_eq!(
            asked_q,
            Some(3),
            "the history limit caps the quick connects"
        );
    }

    #[test]
    fn the_tree_rows_carry_no_recent_group() {
        // The Recent section is not part of the bookmark tree any more: the rows are the tree.
        let (nodes, _) = build_nodes(sample());
        let rows = rebuild_rows(&nodes, &HashSet::new(), None);
        assert!(keys(&rows).iter().all(|k| !k.contains("recent")));
        // While searching, the tree shows only the matches.
        let rows = rebuild_rows(
            &nodes,
            &HashSet::new(),
            Some(&filter_set(&["b4".to_string()])),
        );
        assert_eq!(keys(&rows), vec!["b4"]);
    }

    #[test]
    fn selection_survives_a_rebuild_by_key() {
        let (nodes, _) = build_nodes(sample());
        let open: HashSet<String> = ["g1".to_string()].into_iter().collect();
        let rows = rebuild_rows(&nodes, &open, None);
        assert_eq!(
            restore_selection(&rows, Some("b2")),
            Some(rows.iter().position(|r| r.key == "b2").unwrap())
        );
        let collapsed = rebuild_rows(&nodes, &HashSet::new(), None);
        assert_eq!(
            restore_selection(&collapsed, Some("b2")),
            None,
            "hidden row is not selected"
        );
        assert_eq!(restore_selection(&rows, None), None);
    }

    #[test]
    fn automatic_pick_follows_the_first_row_and_a_chosen_row_does_not() {
        let (nodes, _) = build_nodes(sample());
        let all = rebuild_rows(&nodes, &HashSet::new(), None);
        let hits = rebuild_rows(
            &nodes,
            &HashSet::new(),
            Some(&filter_set(&["b4".to_string()])),
        );
        let first = all[0].key.clone();
        assert_ne!(first, "b4");
        // Picked by moving into the list before the search answered: follows to the result.
        assert_eq!(
            selection_after_rebuild(&hits, Some(&first), true).as_deref(),
            Some("b4")
        );
        // Chosen by the user: dropped when hidden, kept when shown.
        assert_eq!(selection_after_rebuild(&hits, Some(&first), false), None);
        assert_eq!(
            selection_after_rebuild(&hits, Some("b4"), false).as_deref(),
            Some("b4")
        );
        assert_eq!(selection_after_rebuild(&[], Some("b4"), true), None);
    }

    #[test]
    fn automatic_pick_is_the_first_bookmark_not_a_folder() {
        let (nodes, _) = build_nodes(sample());
        let hits = rebuild_rows(
            &nodes,
            &HashSet::new(),
            Some(&filter_set(&["b3".to_string()])),
        );
        assert_eq!(keys(&hits), vec!["g1", "g1a", "b3"]);
        // Enter on the pick opens the bookmark instead of collapsing a search-forced folder.
        assert_eq!(
            selection_after_rebuild(&hits, None, true).as_deref(),
            Some("b3")
        );
        assert_eq!(auto_pick_key(&hits).as_deref(), Some("b3"));
        // Only folders shown: the first row.
        assert_eq!(auto_pick_key(&hits[..2]).as_deref(), Some("g1"));
        assert_eq!(auto_pick_key(&[]), None);
    }

    #[test]
    fn group_labels_are_indented_and_can_exclude_a_subtree() {
        let (nodes, index) = build_nodes(sample());
        let all = group_labels(&nodes, &index, None);
        assert_eq!(
            all.iter().map(|(i, _)| i.as_str()).collect::<Vec<_>>(),
            vec!["g1", "g1a", "g2"]
        );
        assert!(all[1].1.starts_with('\u{00a0}'));
        assert!(!all[0].1.starts_with('\u{00a0}'));
        let ex = group_labels(&nodes, &index, Some("g1"));
        assert_eq!(
            ex.iter().map(|(i, _)| i.as_str()).collect::<Vec<_>>(),
            vec!["g2"]
        );
    }

    #[test]
    fn moving_up_and_down_swaps_neighbours() {
        let (nodes, _) = build_nodes(sample());
        let order = sibling_order(&nodes, Some("g1"), false);
        assert_eq!(order, vec!["b1", "b2"]);
        assert_eq!(
            move_in_order(&order, "b2", -1),
            Some(vec!["b2".into(), "b1".into()])
        );
        assert_eq!(move_in_order(&order, "b1", -1), None);
        assert_eq!(move_in_order(&order, "b2", 1), None);
        assert_eq!(move_in_order(&order, "zz", 1), None);
        assert_eq!(sibling_order(&nodes, None, true), vec!["g1", "g2"]);
        assert_eq!(sibling_order(&nodes, None, false), vec!["b4"]);
        assert_eq!(sibling_order(&nodes, Some("g1"), true), vec!["g1a"]);
    }

    #[test]
    fn new_items_go_into_the_selected_group() {
        let (_, index) = build_nodes(sample());
        assert_eq!(
            new_item_group(index.get("g1"), Some("g1")),
            Some("g1".into())
        );
        assert_eq!(
            new_item_group(index.get("b3"), Some("b3")),
            Some("g1a".into())
        );
        assert_eq!(new_item_group(index.get("b4"), Some("b4")), None);
        assert_eq!(new_item_group(None, None), None);
    }

    #[test]
    fn add_menu_names_the_folder_a_new_bookmark_goes_to() {
        // Audit 2 J8: the "+" menu's "New bookmark" goes into the selected row's folder, which
        // may be off-screen or a search pick. The label names that folder, and the label and
        // the action read the same place.
        let (_, index) = build_nodes(sample());
        let label_for = |sel: Option<&str>| {
            let place = new_bookmark_place(sel, |k| index.get(k));
            let items = add_menu_items(&place);
            items[0].label.clone()
        };
        assert_eq!(label_for(Some("b3")), "New bookmark in name-g1a...");
        assert_eq!(label_for(Some("g2")), "New bookmark in name-g2...");
        assert_eq!(label_for(Some("b4")), "New bookmark (top level)...");
        assert_eq!(label_for(None), "New bookmark (top level)...");
        // A stale selection (the row is gone) is the top level, not a missing folder.
        assert_eq!(label_for(Some("gone")), "New bookmark (top level)...");
        // The action reads the same place: the folder the label names.
        assert_eq!(
            new_bookmark_place(Some("b3"), |k| index.get(k)),
            NewBookmarkPlace {
                group_id: Some("g1a".into()),
                group_name: Some("name-g1a".into()),
            }
        );
        // "New group" says where it goes too: always the top level.
        let items = add_menu_items(&NewBookmarkPlace::default());
        assert_eq!(items[1].label, "New group (top level)...");
    }

    #[test]
    fn drop_plans() {
        let (nodes, _) = build_nodes(sample());
        // b4 (top level) dropped before b2 inside g1: moves and lands between b1 and b2.
        let plan = plan_drop(
            &nodes,
            &Dragged::Bookmark("b4".into()),
            &DropTarget {
                parent: Some("g1".into()),
                before: Some("b2".into()),
            },
            None,
        );
        assert_eq!(
            plan,
            DropPlan::Bookmark {
                id: "b4".into(),
                parent: Some("g1".into()),
                order: vec!["b1".into(), "b4".into(), "b2".into()],
                needs_move: true
            }
        );
        // Reorder inside the same group: no move needed.
        let plan = plan_drop(
            &nodes,
            &Dragged::Bookmark("b1".into()),
            &DropTarget {
                parent: Some("g1".into()),
                before: None,
            },
            Some("g1"),
        );
        assert_eq!(
            plan,
            DropPlan::Bookmark {
                id: "b1".into(),
                parent: Some("g1".into()),
                order: vec!["b2".into(), "b1".into()],
                needs_move: false
            }
        );
        // Before a group row = append for a bookmark.
        let plan = plan_drop(
            &nodes,
            &Dragged::Bookmark("b4".into()),
            &DropTarget {
                parent: None,
                before: Some("g2".into()),
            },
            None,
        );
        assert_eq!(
            plan,
            DropPlan::Bookmark {
                id: "b4".into(),
                parent: None,
                order: vec!["b4".into()],
                needs_move: false
            }
        );
        // Groups: position among the target's groups.
        let plan = plan_drop(
            &nodes,
            &Dragged::Group("g2".into()),
            &DropTarget {
                parent: None,
                before: Some("g1".into()),
            },
            None,
        );
        assert_eq!(
            plan,
            DropPlan::Group {
                id: "g2".into(),
                parent: None,
                position: Some(0)
            }
        );
        let plan = plan_drop(
            &nodes,
            &Dragged::Group("g2".into()),
            &DropTarget {
                parent: Some("g1".into()),
                before: None,
            },
            None,
        );
        assert_eq!(
            plan,
            DropPlan::Group {
                id: "g2".into(),
                parent: Some("g1".into()),
                position: None
            }
        );
    }

    #[test]
    fn pointer_to_row_and_zone() {
        assert_eq!(row_at(100.0, 80.0, 0.0, 26.0, 10), Some((0, 20.0 / 26.0)));
        let (ix, frac) = row_at(80.0 + 26.0 * 3.0 + 13.0, 80.0, 0.0, 26.0, 10).unwrap();
        assert_eq!(ix, 3);
        assert!((frac - 0.5).abs() < 1e-3);
        // Scrolled down by 52 px (offset is negative): the same pointer is two rows further.
        assert_eq!(row_at(100.0, 80.0, -52.0, 26.0, 10).map(|r| r.0), Some(2));
        assert_eq!(row_at(70.0, 80.0, 0.0, 26.0, 10), None);
        assert_eq!(row_at(80.0 + 26.0 * 10.0 + 1.0, 80.0, 0.0, 26.0, 10), None);
        assert_eq!(zone_for(0.1, true), Zone::Before);
        assert_eq!(zone_for(0.5, true), Zone::Inside);
        assert_eq!(zone_for(0.9, true), Zone::After);
        assert_eq!(zone_for(0.4, false), Zone::Before);
        assert_eq!(zone_for(0.6, false), Zone::After);
    }

    #[test]
    fn kinds_and_titles() {
        assert!(
            kind_available("ssh")
                && kind_available("local")
                && kind_available("telnet")
                && kind_available("serial")
                && kind_available("rdp")
                && kind_available("vnc")
        );
        for k in ["spice", "ftp", "weird"] {
            assert!(!kind_available(k), "{k}");
            assert_eq!(kind_glyph(k), "?", "{k}");
        }
        assert_eq!(kind_glyph("ssh"), "@");
        assert_eq!((kind_glyph("telnet"), kind_glyph("serial")), (">", "#"));
        assert_eq!((kind_glyph("rdp"), kind_glyph("vnc")), ("R", "V"));
        assert_eq!(duplicate_title("web"), "web (copy)");
    }

    #[test]
    fn five_thousand_bookmarks_in_two_hundred_groups() {
        let groups: Vec<Group> = (0..200).map(|g| grp(&format!("g{g}"), None, g)).collect();
        let marks: Vec<BookmarkSummary> = (0..5000)
            .map(|i| {
                bm(
                    &format!("b{i}"),
                    Some(&format!("g{}", i % 200)),
                    i as i64,
                    None,
                )
            })
            .collect();
        let t0 = std::time::Instant::now();
        let tree = build_tree(groups, marks);
        let t1 = std::time::Instant::now();
        let (nodes, index) = build_nodes(tree);
        let t2 = std::time::Instant::now();
        assert_eq!(index.len(), 5200);
        let collapsed = rebuild_rows(&nodes, &HashSet::new(), None);
        assert_eq!(collapsed.len(), 200);
        let all: HashSet<String> = (0..200).map(|g| format!("g{g}")).collect();
        let t3 = std::time::Instant::now();
        let open = rebuild_rows(&nodes, &all, None);
        let t4 = std::time::Instant::now();
        assert_eq!(open.len(), 5200);
        let hits: Vec<String> = (0..5000).step_by(7).map(|i| format!("b{i}")).collect();
        let f = filter_set(&hits);
        let filtered = rebuild_rows(&nodes, &HashSet::new(), Some(&f));
        let t5 = std::time::Instant::now();
        assert!(filtered.len() > hits.len());
        eprintln!(
            "sidebar 5000/200 (debug build): build_tree {:?}, build_nodes {:?}, flatten collapsed {:?}, flatten all open (5200 rows) {:?}, filtered flatten {:?}",
            t1 - t0,
            t2 - t1,
            t3 - t2,
            t4 - t3,
            t5 - t4
        );
    }

    fn env_index() -> HashMap<String, NodeInfo> {
        let mut top = grp("top", None, 0);
        top.set_env_label_for_test("production");
        let mut mid = grp("mid", Some("top"), 0);
        mid.set_env_label_for_test("staging");
        let leaf = grp("leaf", Some("mid"), 0);
        let mut own = bm("own", Some("leaf"), 0, None);
        own.env_label = Some("development".into());
        let tree = build_tree(
            vec![top, mid, leaf],
            vec![own, bm("plain", Some("leaf"), 1, None), {
                let mut l = bm("shell", None, 2, None);
                l.kind = "local".into();
                l
            }],
        );
        build_nodes(tree).1
    }

    #[test]
    fn a_bookmarks_environment_reads_its_own_label_and_its_folders() {
        let idx = env_index();
        let own = bookmark_env(&idx, "own").unwrap();
        assert_eq!(own.label.as_deref(), Some("development"));
        assert_eq!(
            own.folders,
            [None, Some("staging".into()), Some("production".into())],
            "nearest folder first"
        );
        assert_eq!(bookmark_env(&idx, "plain").unwrap().label, None);
        assert_eq!(bookmark_env(&idx, "missing"), None);
        assert_eq!(
            bookmark_env(&idx, "leaf"),
            None,
            "a folder is not a bookmark"
        );
        assert_eq!(folder_labels(&idx, None), Vec::<Option<String>>::new());
    }

    #[test]
    fn the_root_pushes_its_levels_to_the_sidebar_before_it_can_return_early() {
        let src = include_str!("root/look.rs");
        let from = src.find("fn sync_chrome_alpha(").expect("fn");
        let body = &src[from..];
        let push = body
            .find("s.set_see_through(alpha, ground, cx)")
            .expect("push");
        let early = body.find("return;").expect("early return");
        assert!(
            push < early,
            "the push comes first, so an unchanged level still reaches a new sidebar"
        );
    }

    #[test]
    fn a_sidebar_draws_with_its_own_windows_palette() {
        let base = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
        let mut active = base;
        active.set_see_through(0.5, 0.5);
        let got = sidebar_palette(Some((1.0, 1.0)), active);
        assert_eq!((got.chrome_alpha, got.ground_alpha), (1.0, 1.0));
        let got = sidebar_palette(None, active);
        assert_eq!((got.chrome_alpha, got.ground_alpha), (0.5, 0.5));
    }

    #[test]
    fn the_dot_is_the_colour_of_the_tabs_bar() {
        use crate::tab_mark::{Source, label_for, tab_mark};
        use nekoterm_store::env_label::labels;
        let p = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
        let all = labels(None);
        let idx = env_index();
        for id in ["own", "plain"] {
            let env = bookmark_env(&idx, id).unwrap();
            let label = label_for(&all, env.label.as_deref(), &env.folders, None);
            let bar = tab_mark(Source::Bookmark(id), label, None, false, &p);
            assert_eq!(
                dot_color(&all, &env, id, "ssh", &p),
                Some(bar.color),
                "{id}"
            );
        }
        // The inherited label colours a bookmark that has none of its own.
        let inherited = BookmarkEnv {
            label: None,
            color: None,
            folders: vec![None, Some("staging".into())],
            profile_label: None,
            profile_tint: None,
        };
        assert_eq!(
            dot_color(&all, &inherited, "x", "ssh", &p),
            Some(crate::tab_mark::visible(all[1].color, &p))
        );
        // A user colour replaces the derived one; a label beats it.
        let mine = BookmarkEnv {
            color: Some("#2090f0".into()),
            ..BookmarkEnv::default()
        };
        assert_eq!(
            dot_color(&all, &mine, "x", "ssh", &p),
            Some(crate::tab_mark::visible(
                nekoterm_store::Color::new(0x20, 0x90, 0xf0),
                &p
            ))
        );
        // A local shell without a label has no bar and so no dot.
        assert_eq!(
            dot_color(&all, &BookmarkEnv::default(), "x", "local", &p),
            None
        );
        // The same bookmark gets the same dot every time.
        let e = BookmarkEnv::default();
        assert_eq!(
            dot_color(&all, &e, "stable", "ssh", &p),
            dot_color(&all, &e, "stable", "ssh", &p)
        );
    }

    #[test]
    fn the_dot_follows_the_profiles_label_below_the_bookmark_and_folder() {
        use nekoterm_store::env_label::{PROFILE_KEY, labels};
        use nekoterm_store::profiles::Profile;
        let p = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
        let all = labels(None);
        let prof = |id: &str, label: &str| Profile {
            id: id.into(),
            name: id.into(),
            sort_order: 0,
            values: serde_json::json!({ PROFILE_KEY: label })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            created_at: 0,
            updated_at: 0,
        };
        let profiles = vec![prof("pp", "production"), prof("bad", "not valid")];
        let s = nekoterm_store::settings::AppSettings::default();
        assert_eq!(
            profile_label_for(&s, &profiles, Some("pp")).as_deref(),
            Some("production")
        );
        assert_eq!(profile_label_for(&s, &profiles, Some("bad")), None);
        assert_eq!(profile_label_for(&s, &profiles, Some("gone")), None);
        let mut d = s.clone();
        d.default_profile_id = Some("pp".into());
        assert_eq!(
            profile_label_for(&d, &profiles, None).as_deref(),
            Some("production")
        ); /* a bookmark with only a profile label is drawn in the label's colour */
        let env = BookmarkEnv {
            profile_label: Some("production".into()),
            ..BookmarkEnv::default()
        };
        assert_eq!(
            dot_color(&all, &env, "x", "ssh", &p),
            Some(crate::tab_mark::visible(all[0].color, &p))
        ); /* a bookmark's own label still beats the profile's */
        let env = BookmarkEnv {
            label: Some("development".into()),
            ..env
        };
        assert_eq!(
            dot_color(&all, &env, "x", "ssh", &p),
            Some(crate::tab_mark::visible(all[2].color, &p))
        );
    }
    #[test]
    fn the_dot_and_the_tab_agree_on_the_profile_or_global_tab_colour() {
        use crate::tab_mark::{Source, tab_mark};
        use nekoterm_store::env_label::labels;
        use nekoterm_store::profiles::Profile;
        let p = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
        let all = labels(None);
        let prof = |id: &str, tint: &str| Profile {
            id: id.into(),
            name: id.into(),
            sort_order: 0,
            values: serde_json::json!({ crate::tab_tint::KEY: tint })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            created_at: 0,
            updated_at: 0,
        };
        let profiles = vec![prof("blue", "#2090f0"), prof("none", "")];
        let mut s = nekoterm_store::settings::AppSettings::default();
        s.extra
            .insert(crate::tab_tint::KEY.into(), serde_json::json!("#10c040"));
        for (pid, bookmark_colour) in [
            (Some("blue"), None),
            (Some("none"), None),
            (None, None),
            (Some("blue"), Some("#aa00aa")),
        ] {
            let env = BookmarkEnv {
                color: bookmark_colour.map(str::to_string),
                profile_tint: profile_tint_for(&s, &profiles, pid),
                ..BookmarkEnv::default()
            };
            // What the tab works out: the same resolution over the same settings.
            let mut resolved = s.clone();
            if let Some(pr) = profiles.iter().find(|x| Some(x.id.as_str()) == pid) {
                for (k, v) in &pr.values {
                    resolved.extra.insert(k.clone(), v.clone());
                }
            }
            let own = crate::tab_tint::for_resolved(bookmark_colour, &resolved);
            let bar = tab_mark(Source::Bookmark("x"), None, own, false, &p);
            assert_eq!(
                dot_color(&all, &env, "x", "ssh", &p),
                Some(bar.color),
                "{pid:?} {bookmark_colour:?}"
            );
        }
        // And the colour really is the profile's, not the id-derived one.
        let env = BookmarkEnv {
            profile_tint: Some("#2090f0".into()),
            ..BookmarkEnv::default()
        };
        assert_eq!(
            dot_color(&all, &env, "x", "ssh", &p),
            Some(crate::tab_mark::visible(
                nekoterm_store::Color::new(0x20, 0x90, 0xf0),
                &p
            ))
        );
    }

    #[test]
    fn a_dangling_label_still_gets_a_dot_in_the_unknown_colour() {
        use crate::tab_mark::{Labelled, Source, tab_mark_labelled};
        let p = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
        let all = nekoterm_store::env_label::labels(None);
        let env = BookmarkEnv {
            label: Some("c-gone".into()),
            ..BookmarkEnv::default()
        };
        let unknown = tab_mark_labelled(Source::Local, Labelled::Unknown, None, false, &p);
        // Even a local shell: a labelled host that lost its label is not unmarked.
        assert_eq!(dot_color(&all, &env, "x", "local", &p), Some(unknown.color));
        assert_eq!(dot_color(&all, &env, "x", "ssh", &p), Some(unknown.color));
    }

    #[test]
    fn a_rows_dot_follows_the_kind_of_row() {
        use nekoterm_store::env_label::labels;
        let p = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
        let all = labels(None);
        let idx = env_index();
        assert!(row_dot(idx.get("plain"), &idx, &all, &|_| (None, None), &p).is_some());
        assert!(row_dot(idx.get("shell"), &idx, &all, &|_| (None, None), &p).is_none());
        assert!(
            row_dot(idx.get("top"), &idx, &all, &|_| (None, None), &p).is_some(),
            "a labelled folder shows its label"
        );
        assert!(row_dot(idx.get("leaf"), &idx, &all, &|_| (None, None), &p).is_none());
        assert!(row_dot(None, &idx, &all, &|_| (None, None), &p).is_none());
    }

    #[test]
    fn borrowed_row_dot_matches_dot_color_across_inherited_and_profile_labels() {
        use nekoterm_store::env_label::{PROFILE_KEY, labels};
        use nekoterm_store::profiles::Profile;
        let p = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
        let all = labels(None);
        let idx = env_index();
        let prof = Profile {
            id: "pr".into(),
            name: "pr".into(),
            sort_order: 0,
            values: serde_json::json!({
                PROFILE_KEY: "production",
                crate::tab_tint::KEY: "#2090f0",
            })
            .as_object()
            .cloned()
            .unwrap_or_default(),
            created_at: 0,
            updated_at: 0,
        };
        let s = nekoterm_store::settings::AppSettings::default();
        let profiles = [prof];
        assert_eq!(
            profile_env_for(&s, &profiles, Some("pr")),
            (Some("production"), Some("#2090f0"))
        );
        for id in ["own", "plain", "shell"] {
            let mut env = bookmark_env(&idx, id).unwrap();
            env.profile_label = Some("production".into());
            env.profile_tint = Some("#2090f0".into());
            let expected = match idx.get(id) {
                Some(NodeInfo::Bookmark(b)) => dot_color(&all, &env, &b.id, &b.kind, &p),
                _ => None,
            };
            let got = row_dot(
                idx.get(id),
                &idx,
                &all,
                &|_| (Some("production"), Some("#2090f0")),
                &p,
            );
            assert_eq!(got, expected, "mismatch for {id}");
        }
    }

    #[test]
    fn cached_merged_recents_and_content_height_stay_consistent() {
        use nekoterm_store::history::QuickConnectEntry;
        let (_, idx) = build_nodes(sample());
        let quick = vec![
            QuickConnectEntry {
                text: "ssh://alice@host1".into(),
                used_at: 2_000,
                use_count: 1,
            },
            QuickConnectEntry {
                text: "ssh://bob@host2".into(),
                used_at: 1_000,
                use_count: 1,
            },
        ];
        let used = vec![BookmarkUse {
            summary: bm("b2", Some("g1"), 1, Some(5_000)),
            dest: Some("ssh|example.com|22|user".into()),
        }];
        // Merging at t=0 yields the exact count and raw `when_ms` timestamps needed for
        // O(1) content_height() and on-demand relative_time() formatting during render.
        let cached = recent::merge(&used, &quick, 0, recent::LIMIT, |id| idx.contains_key(id));
        assert_eq!(cached.len(), 3);
        assert_eq!(cached[0].when_ms, 5_000);
        assert_eq!(
            recent::relative_time(65_000, cached[0].when_ms),
            "1 min ago"
        );
        assert_eq!(
            Sidebar::recent_section_height(false, true, cached.len()),
            0.0
        );
        assert_eq!(
            Sidebar::recent_section_height(true, false, cached.len()),
            26.0
        );
        assert_eq!(Sidebar::recent_section_height(true, true, 0), 26.0 + 44.0);
        assert_eq!(
            Sidebar::recent_section_height(true, true, cached.len()),
            26.0 + 3.0 * 38.0
        );
    }

    #[test]
    fn virtualized_recent_and_ssh_heights_match_section_caps() {
        for count in [1usize, 3, 6, 7, 50] {
            let expected_section = Sidebar::recent_section_height(true, true, count);
            assert_eq!(
                SECTION_HEADER_HEIGHT + recent_list_height(count),
                expected_section,
                "recent list height + header must match recent_section_height for count={count}"
            );
        }
        for welcome in [false, true] {
            let cap = ssh_config_max_h(welcome);
            for count in [1usize, 2, 10, 100] {
                let expected = (SECTION_HEADER_HEIGHT + count as f32 * SSH_ROW_HEIGHT).min(cap);
                assert_eq!(
                    SECTION_HEADER_HEIGHT + ssh_list_height(count, welcome),
                    expected,
                    "ssh list height + header must match section cap for welcome={welcome}, count={count}"
                );
            }
        }
    }

    #[test]
    fn ssh_config_discovery_filters_existing_bookmarks() {
        let mut index = HashMap::new();
        index.insert(
            "b1".to_string(),
            NodeInfo::Bookmark(BookmarkSummary {
                id: "b1".into(),
                title: "prod-web".into(),
                group_id: None,
                kind: "ssh".into(),
                host: "10.0.0.1".into(),
                username: "deploy".into(),
                tags: vec![],
                color: None,
                env_label: None,
                profile_id: None,
                sort_order: 0,
                last_used_at: None,
                use_count: 0,
            }),
        );
        let mk =
            |alias: &str, hostname: &str, user: Option<&str>| nekoterm_core::ssh::HostSummary {
                alias: alias.into(),
                hostname: hostname.into(),
                user: user.map(str::to_string),
                port: 22,
                identity_files: vec![],
                proxy_jump: None,
                proxy_command: None,
                jumps: vec![],
                forward_x11: false,
                forward_x11_trusted: false,
                source: std::path::PathBuf::from("config"),
                line: 1,
            };
        let hosts = vec![
            mk("prod-web", "10.0.0.1", Some("deploy")),
            mk("staging", "10.0.0.2", Some("ops")),
        ];
        let filtered = unbookmarked_from_index(&hosts, &index);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].alias, "staging");
    }

    #[test]
    fn row_tags_sanitizes_deduplicates_and_caps() {
        let (chips, extra) = row_tags(&[
            "  prod\u{202e}\n ".into(),
            "eu-west".into(),
            "EU-WEST".into(),
            "critical".into(),
            "   ".into(),
        ]);
        assert_eq!(
            chips,
            vec![
                ("prod\u{202e}".to_string(), "prod".to_string()),
                ("eu-west".to_string(), "eu-west".to_string()),
            ]
        );
        assert_eq!(extra, 1);
    }

    #[test]
    fn combined_filter_intersects_protocol_tag_and_text_search() {
        let mut b1 = bm("b1", None, 10, Some(100));
        b1.kind = "ssh".into();
        b1.tags = vec!["prod".into(), "web".into()];

        let mut b2 = bm("b2", None, 20, Some(200));
        b2.kind = "telnet".into();
        b2.tags = vec!["prod".into()];

        let mut b3 = bm("b3", None, 30, None);
        b3.kind = "local".into();
        b3.tags = vec!["dev".into()];

        let tree = build_tree(vec![grp("g1", None, 0)], vec![b1, b2, b3]);
        let (_, index) = build_nodes(tree);

        // No filters active => None (keeps all groups visible).
        assert_eq!(
            combined_filter(&index, None, ProtocolFilter::All, None),
            None
        );

        // Protocol filter only.
        let ssh_only = combined_filter(&index, None, ProtocolFilter::Ssh, None).unwrap();
        assert_eq!(ssh_only, HashSet::from(["b1".to_string()]));

        // Case-insensitive tag filter only.
        let prod = combined_filter(&index, None, ProtocolFilter::All, Some("PROD")).unwrap();
        assert_eq!(prod, HashSet::from(["b1".to_string(), "b2".to_string()]));

        // Intersected with text hits and protocol.
        let text_hits = HashSet::from(["b1".to_string(), "b2".to_string(), "b3".to_string()]);
        let both = combined_filter(
            &index,
            Some(&text_hits),
            ProtocolFilter::Telnet,
            Some("prod"),
        )
        .unwrap();
        assert_eq!(both, HashSet::from(["b2".to_string()]));
    }

    #[test]
    fn sort_tree_nodes_orders_without_mutating_stored_sort_order() {
        let g_z = grp("gz", None, 0);
        let g_a = grp("ga", None, 1);

        let mut bm_c = bm("c", Some("ga"), 0, Some(50));
        bm_c.title = "Charlie".into();
        let mut bm_a = bm("a", Some("ga"), 1, Some(300));
        bm_a.title = "alpha".into();
        let mut bm_b = bm("b", None, 0, Some(150));
        bm_b.title = "Bravo".into();
        let mut bm_d = bm("d", None, 1, None);
        bm_d.title = "Delta".into();

        let tree = build_tree(vec![g_z, g_a], vec![bm_c, bm_a, bm_b, bm_d]);
        let (nodes, index) = build_nodes(tree);

        // Manual preserves input/sort_order order verbatim.
        let manual = sort_tree_nodes(&nodes, &index, SortMode::Manual);
        assert_eq!(
            manual.iter().map(|n| n.key.as_str()).collect::<Vec<_>>(),
            vec!["gz", "ga", "b", "d"]
        );

        // Name sorts groups alphabetically before bookmarks alphabetically (recursively).
        let by_name = sort_tree_nodes(&nodes, &index, SortMode::Name);
        assert_eq!(
            by_name.iter().map(|n| n.key.as_str()).collect::<Vec<_>>(),
            vec!["ga", "gz", "b", "d"]
        );
        let ga_children: Vec<&str> = by_name[0].children.iter().map(|c| c.key.as_str()).collect();
        assert_eq!(ga_children, vec!["a", "c"]);

        // Recent orders most recently used first, None last.
        let by_recent = sort_tree_nodes(&nodes, &index, SortMode::Recent);
        assert_eq!(
            by_recent.iter().map(|n| n.key.as_str()).collect::<Vec<_>>(),
            vec!["gz", "ga", "b", "d"]
        );
        let ga_recent: Vec<&str> = by_recent[1]
            .children
            .iter()
            .map(|c| c.key.as_str())
            .collect();
        assert_eq!(ga_recent, vec!["a", "c"]);

        // Stored sort_order in index is completely untouched.
        let order_of = |k: &str| match index.get(k) {
            Some(NodeInfo::Bookmark(b)) => b.sort_order,
            _ => -1,
        };
        assert_eq!(
            (order_of("c"), order_of("a"), order_of("b"), order_of("d")),
            (0, 1, 0, 1)
        );
    }

    #[test]
    fn row_tags_handles_long_and_unicode_case_tags_consistently() {
        let long = "production-us-east-1-cluster".to_string();
        let (chips, extra) = row_tags(&[long.clone(), "Übung".into(), "übung".into()]);
        assert_eq!(extra, 0);
        assert_eq!(
            chips.len(),
            2,
            "Unicode case variants deduplicate: {chips:?}"
        );
        assert_eq!(chips[0].0, long);
        assert!(chips[0].1.chars().count() <= 20);
        assert_ne!(chips[0].0, chips[0].1);
        assert_eq!(chips[1].0, "übung");

        let mut b1 = bm("b1", None, 0, None);
        b1.tags = vec![long];
        let mut b2 = bm("b2", None, 1, None);
        b2.tags = vec!["Übung".into()];
        assert!(bookmark_matches(
            &b1,
            ProtocolFilter::All,
            Some(&chips[0].0)
        ));
        assert!(bookmark_matches(
            &b2,
            ProtocolFilter::All,
            Some(&chips[1].0)
        ));
        assert!(bookmark_matches(&b2, ProtocolFilter::All, Some("ÜBUNG")));
    }

    #[test]
    fn empty_sidebar_with_sort_name_still_shows_welcome() {
        assert_eq!(body_kind(true, true, true), BodyKind::Welcome);
    }

    #[cfg(all(test, not(windows)))]
    #[gpui::test]
    fn gpui_sidebar_filter_toggle_welcome_tags_and_dnd_guards(cx: &mut gpui::TestAppContext) {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let mut b1 = nekoterm_store::Bookmark::ssh("alpha", "10.0.0.1", "ops");
        b1.tags = vec!["production-us-east-1-cluster".into(), "Übung".into()];
        let b1_id = store.create_bookmark(b1).unwrap().id;
        let mut b2 = nekoterm_store::Bookmark::ssh("beta", "10.0.0.2", "ops");
        b2.tags = vec!["übung".into()];
        let b2_id = store.create_bookmark(b2).unwrap().id;
        let services = crate::app::Services::new(store.clone());
        let themes = Arc::new(nekoterm_store::theme::builtin_themes());
        let palette = Palette::from_theme(&themes[0]);
        cx.update(|cx| {
            cx.set_global(services);
            cx.set_global(crate::app::SettingsGlobal(Arc::new(
                nekoterm_store::settings::AppSettings::default(),
            )));
            cx.set_global(crate::app::ThemesGlobal(themes));
            cx.set_global(palette);
            cx.set_global(crate::app::ProfilesGlobal(Arc::new(Vec::new())));
            cx.set_global(crate::app::KeymapGlobal(Default::default()));
        });
        let (sb, vcx): (Entity<Sidebar>, &mut gpui::VisualTestContext) =
            cx.add_window_view(Sidebar::new);
        vcx.run_until_parked();

        // Toggling filter bar while SortMode::Name is active cleanly shows/hides without
        // inverting invisibly, and has_active_filter stays false for sort-only mode.
        sb.update(vcx, |s, cx| {
            s.set_sort_mode(SortMode::Name, cx);
            assert!(!s.has_active_filter());
            assert!(s.reordering_disabled());
            assert!(!s.show_filter_bar());
            s.toggle_filter_bar(cx);
            assert!(s.show_filter_bar());
            s.toggle_filter_bar(cx);
            assert!(!s.show_filter_bar());
            // Audit 5 C8: closing the bar also puts the sort back (its chips are in the bar).
            assert_eq!(s.sort_mode, SortMode::Manual);
            assert!(!s.reordering_disabled());
        });

        // Empty nodes + SortMode::Name still computes BodyKind::Welcome.
        sb.read_with(vcx, |s, _| {
            assert_eq!(
                body_kind(true, true, s.query.is_empty() && !s.has_active_filter()),
                BodyKind::Welcome
            );
        });

        // Long tag & Unicode case-variant filtering via toggle_tag_filter.
        sb.update(vcx, |s, cx| {
            s.toggle_tag_filter("production-us-east-1-cluster".into(), cx);
        });
        sb.read_with(vcx, |s, _| {
            assert_eq!(
                s.rows.iter().map(|r| r.key.as_str()).collect::<Vec<_>>(),
                vec![b1_id.as_str()]
            );
            assert!(s.show_filter_bar());
        });
        // Clicking filter toggle while filter bar is shown solely by active filter clears it & hides.
        sb.update(vcx, |s, cx| {
            assert!(!s.filter_bar_open);
            s.toggle_filter_bar(cx);
            assert!(!s.show_filter_bar());
            assert!(!s.has_active_filter());
            s.toggle_tag_filter("übung".into(), cx);
        });
        sb.read_with(vcx, |s, _| {
            assert_eq!(s.rows.len(), 2, "both Übung and übung match");
        });

        // dropped() is a no-op when SortMode != Manual or any filter is active, even with stale hint.
        sb.update(vcx, |s, cx| {
            s.hint = Some(DropHint {
                index: 1,
                zone: Zone::After,
                target: DropTarget {
                    parent: None,
                    before: Some(b2_id.clone()),
                },
            });
            s.dropped(
                &DragPayload {
                    key: b1_id.clone(),
                    label: "alpha".into(),
                },
                cx,
            );
            assert!(s.hint.is_none(), "stale hint cleared");
            s.clear_filters(cx);
            assert!(!s.reordering_disabled());
            s.hint = Some(DropHint {
                index: 1,
                zone: Zone::After,
                target: DropTarget {
                    parent: None,
                    before: Some(b2_id.clone()),
                },
            });
            s.set_sort_mode(SortMode::Name, cx);
            assert!(s.hint.is_none(), "rebuild clears stale hint");
            s.hint = Some(DropHint {
                index: 1,
                zone: Zone::After,
                target: DropTarget {
                    parent: None,
                    before: Some(b2_id.clone()),
                },
            });
            s.dropped(
                &DragPayload {
                    key: b1_id.clone(),
                    label: "alpha".into(),
                },
                cx,
            );
            assert!(s.hint.is_none());
        });
        vcx.run_until_parked();
        let tree = store.tree().unwrap();
        assert_eq!(tree.bookmarks[0].id, b1_id);
        assert_eq!(tree.bookmarks[1].id, b2_id);
    }

    #[cfg(all(test, not(windows)))]
    #[gpui::test]
    fn gpui_sidebar_header_fits_at_min_and_default_widths(cx: &mut gpui::TestAppContext) {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let services = crate::app::Services::new(store);
        let themes = Arc::new(nekoterm_store::theme::builtin_themes());
        let palette = Palette::from_theme(&themes[0]);
        cx.update(|cx| {
            cx.set_global(services);
            cx.set_global(crate::app::SettingsGlobal(Arc::new(
                nekoterm_store::settings::AppSettings::default(),
            )));
            cx.set_global(crate::app::ThemesGlobal(themes));
            cx.set_global(palette);
            cx.set_global(crate::app::ProfilesGlobal(Arc::new(Vec::new())));
            cx.set_global(crate::app::KeymapGlobal(Default::default()));
        });
        let (_sb, vcx): (Entity<Sidebar>, &mut gpui::VisualTestContext) =
            cx.add_window_view(Sidebar::new);
        for width in [180.0f32, 260.0f32] {
            vcx.simulate_resize(gpui::size(px(width), px(480.0)));
            vcx.run_until_parked();
            vcx.update(|w, _| w.refresh());
            vcx.run_until_parked();
            let sb_bounds = vcx.debug_bounds("sidebar").expect("sidebar debug bounds");
            let mut prev_right: Option<Pixels> = None;
            // The header is the search box and one "+"; the filter button sits inside the box.
            let search = vcx
                .debug_bounds("sb-search-box")
                .unwrap_or_else(|| panic!("search box missing at width {width}"));
            let filter = vcx
                .debug_bounds("sb-filter-toggle")
                .unwrap_or_else(|| panic!("filter button missing at width {width}"));
            assert!(
                filter.left() >= search.left()
                    && filter.right() <= search.right() + px(0.5)
                    && filter.top() >= search.top() - px(0.5)
                    && filter.bottom() <= search.bottom() + px(0.5),
                "filter button not inside the search box at {width}: {filter:?} in {search:?}"
            );
            for gone in [
                "sb-containers",
                "sb-discover-hosts",
                "sb-quick-connect",
                "sb-new-bookmark",
                "sb-new-group",
            ] {
                assert!(
                    vcx.debug_bounds(gone).is_none(),
                    "{gone} should no longer be in the header"
                );
            }
            for id in ["sb-search-box", "sb-add"] {
                let b = vcx
                    .debug_bounds(id)
                    .unwrap_or_else(|| panic!("{id} missing at width {width}"));
                assert!(
                    b.size.width > px(0.0) && b.size.height > px(0.0),
                    "{id} zero-sized at {width}: {b:?}"
                );
                assert!(
                    b.left() >= sb_bounds.left() - px(0.5)
                        && b.right() <= sb_bounds.right() + px(0.5),
                    "{id} clipped outside sidebar {sb_bounds:?} at {width}: {b:?}"
                );
                if let Some(pr) = prev_right {
                    assert!(
                        b.left() >= pr - px(0.5),
                        "{id} overlaps previous button at {width}: prev_right={pr:?} cur={b:?}"
                    );
                }
                prev_right = Some(b.right());
            }
            assert!(
                vcx.debug_bounds("sb-sort-mode").is_none(),
                "redundant sb-sort-mode button should be removed"
            );
        }
    }

    /// Audit 2 J8 review: the "+" menu names the folder it fixed when it opened. When that
    /// folder is deleted (or renamed) while the menu is open (sync, another window, an import),
    /// the reload closes the menu, so no label names a folder that is not there; and a place
    /// whose folder is gone makes a bookmark at the top level, never in a deleted folder.
    #[cfg(all(test, not(windows)))]
    #[gpui::test]
    fn gpui_sidebar_plus_menu_does_not_outlive_its_folder(cx: &mut gpui::TestAppContext) {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let prod = store.create_group("Prod", None).unwrap();
        let services = crate::app::Services::new(store.clone());
        let themes = Arc::new(nekoterm_store::theme::builtin_themes());
        let palette = Palette::from_theme(&themes[0]);
        cx.update(|cx| {
            cx.set_global(services);
            cx.set_global(crate::app::SettingsGlobal(Arc::new(
                nekoterm_store::settings::AppSettings::default(),
            )));
            cx.set_global(crate::app::ThemesGlobal(themes));
            cx.set_global(palette);
            cx.set_global(crate::app::ProfilesGlobal(Arc::new(Vec::new())));
            cx.set_global(crate::app::KeymapGlobal(Default::default()));
        });
        let (sb, vcx): (Entity<Sidebar>, &mut gpui::VisualTestContext) =
            cx.add_window_view(Sidebar::new);
        vcx.simulate_resize(gpui::size(px(260.0), px(480.0)));
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();
        let made: std::rc::Rc<std::cell::RefCell<Vec<Option<String>>>> = Default::default();
        let sink = made.clone();
        vcx.update(|_, cx| {
            cx.subscribe(&sb, move |_, ev: &AppRequest, _| {
                if let AppRequest::Open(DialogKind::Editor(EditTarget::New { group_id, .. })) = ev {
                    sink.borrow_mut().push(group_id.clone());
                }
            })
            .detach()
        });
        let gid = prod.id.clone();
        vcx.update(|w, cx| {
            sb.update(cx, |s, cx| {
                s.selected_key = Some(gid.clone());
                s.open_add_menu(gpui::point(px(10.0), px(10.0)), w, cx);
            })
        });
        vcx.run_until_parked();
        let place = sb.read_with(vcx, |s, _| match &s.menu {
            Some((_, MenuTarget::Add(p), _)) => Some(p.clone()),
            _ => None,
        });
        assert_eq!(
            place.and_then(|p| p.group_name).as_deref(),
            Some("Prod"),
            "the menu names Prod"
        );
        // Prod is deleted elsewhere while the menu is open; the sidebar reloads.
        store
            .delete_group(&prod.id, nekoterm_store::model::DeleteMode::Reparent)
            .unwrap();
        vcx.update(|_, cx| sb.update(cx, |s, cx| s.reload(cx)));
        vcx.run_until_parked();
        assert!(
            sb.read_with(vcx, |s, _| s.menu.is_none()),
            "a menu naming a folder that is gone is closed"
        );
        // The action itself checks the place against the folders there are now.
        vcx.update(|_, cx| {
            sb.update(cx, |s, cx| {
                s.new_bookmark_in(
                    NewBookmarkPlace {
                        group_id: Some(gid.clone()),
                        group_name: Some("Prod".into()),
                    },
                    cx,
                )
            })
        });
        vcx.run_until_parked();
        assert_eq!(made.borrow().as_slice(), [None], "made at the top level");
    }

    #[cfg(all(test, not(windows)))]
    #[gpui::test]
    fn gpui_sidebar_plus_opens_new_bookmark_and_group_menu_and_toggles(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let services = crate::app::Services::new(store);
        let themes = Arc::new(nekoterm_store::theme::builtin_themes());
        let palette = Palette::from_theme(&themes[0]);
        cx.update(|cx| {
            cx.set_global(services);
            cx.set_global(crate::app::SettingsGlobal(Arc::new(
                nekoterm_store::settings::AppSettings::default(),
            )));
            cx.set_global(crate::app::ThemesGlobal(themes));
            cx.set_global(palette);
            cx.set_global(crate::app::ProfilesGlobal(Arc::new(Vec::new())));
            cx.set_global(crate::app::KeymapGlobal(Default::default()));
        });
        let (sb, vcx): (Entity<Sidebar>, &mut gpui::VisualTestContext) =
            cx.add_window_view(Sidebar::new);
        vcx.simulate_resize(gpui::size(px(260.0), px(480.0)));
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();
        let plus = vcx.debug_bounds("sb-add").expect("sb-add laid out");
        let requests = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let counter = requests.clone();
        vcx.update(|_, cx| {
            cx.subscribe(&sb, move |_, _: &AppRequest, _| {
                counter.set(counter.get() + 1)
            })
            .detach()
        });
        let click = |vcx: &mut gpui::VisualTestContext, at: gpui::Point<Pixels>| {
            vcx.simulate_mouse_move(at, None, gpui::Modifiers::default());
            vcx.simulate_mouse_down(at, MouseButton::Left, gpui::Modifiers::default());
            vcx.simulate_mouse_up(at, MouseButton::Left, gpui::Modifiers::default());
            vcx.run_until_parked();
            vcx.update(|w, _| w.refresh());
            vcx.run_until_parked();
        };
        click(vcx, plus.center());
        assert!(
            sb.read_with(vcx, |s, _| matches!(
                s.menu,
                Some((_, MenuTarget::Add(_), _))
            )),
            "a click on + opens its menu"
        );
        let before = requests.get();
        // A second click on "+", on its lower right corner (where a menu opened at the pointer
        // would have covered it), closes it rather than opening it again or choosing an item.
        click(
            vcx,
            gpui::point(plus.right() - px(2.0), plus.bottom() - px(2.0)),
        );
        assert_eq!(
            requests.get(),
            before,
            "the second click chose no menu item"
        );
        assert!(
            sb.read_with(vcx, |s, _| s.menu.is_none()),
            "a second click closes it"
        );
        // And a third opens it again.
        click(vcx, plus.center());
        assert!(sb.read_with(vcx, |s, _| matches!(
            s.menu,
            Some((_, MenuTarget::Add(_), _))
        )));
    }
}

/// What the header's "+" offers. Each item names where it puts what it makes: the bookmark in
/// `place` (from [`new_bookmark_place`], the same value the action uses), a group at the top level.
fn add_menu_items(place: &NewBookmarkPlace) -> Vec<MenuItem> {
    let bookmark = match &place.group_name {
        Some(name) => format!("New bookmark in {name}..."),
        None => "New bookmark (top level)...".to_string(),
    };
    vec![
        MenuItem::new("add_bookmark", bookmark),
        MenuItem::new("add_group", "New group (top level)..."),
        MenuItem::new(
            "import_bookmarks",
            crate::notice_view::IMPORT_BOOKMARKS_LABEL,
        ),
    ]
}

/// The header "+" menu with a group named, for the ways-in dump (`root/ui_map.rs`).
#[cfg(test)]
pub(crate) fn ui_map_add_menu_items(group_name: Option<&str>) -> Vec<MenuItem> {
    add_menu_items(&NewBookmarkPlace {
        group_name: group_name.map(str::to_string),
        ..NewBookmarkPlace::default()
    })
}

/// The buttons of the sidebar's empty state, top to bottom (Quick connect is on the Welcome
/// tab only). The import words are the Welcome card's.
pub(crate) const EMPTY_BUTTONS: [&str; 2] = [
    "New bookmark...",
    crate::notice_view::IMPORT_BOOKMARKS_LABEL,
];

/// The one-line empty state's links (the sidebar is too narrow for the long words).
pub(crate) const EMPTY_NEW_COMPACT: &str = "New...";

/// Recent's button: it saves a connection as a bookmark (not a layout, not a file).
pub(crate) const RECENT_SAVE_LABEL: &str = "Save as bookmark";

/// The SSH Config section's button: it opens the list of hosts to import as bookmarks.
pub(crate) const SSH_CONFIG_IMPORT_LABEL: &str = "Import hosts...";

/// The empty state's line about hosts found in the SSH config (none when there are none).
pub(crate) fn welcome_ssh_note(hosts: usize) -> Option<String> {
    match hosts {
        0 => None,
        1 => Some("Found 1 host in your SSH config.".into()),
        n => Some(format!("Found {n} hosts in your SSH config.")),
    }
}

/// The empty state's button that imports the SSH config hosts.
pub(crate) fn welcome_ssh_import_label(hosts: usize) -> String {
    match hosts {
        0 => SSH_CONFIG_IMPORT_LABEL.to_string(),
        1 => "Import 1 host...".into(),
        n => format!("Import {n} hosts..."),
    }
}

/// Is the SSH Config list drawn open? The user's own choice wins; without one it is open on the
/// first-run screen (hosts found, no bookmarks) and closed otherwise.
pub(crate) fn ssh_config_list_open(user_choice: Option<bool>, welcome: bool) -> bool {
    user_choice.unwrap_or(welcome)
}

/// The most height the SSH Config list may take: the free height on the first-run screen.
pub(crate) fn ssh_config_max_h(welcome: bool) -> f32 {
    if welcome { 420.0 } else { 210.0 }
}

/// The import link on the one-line empty state above the Files view.
pub(crate) const EMPTY_IMPORT_COMPACT: &str = "Import...";

/// Duration until the earliest displayed recent item's `relative_time` label changes,
/// or `None` when there are no items.
pub(crate) fn next_age_tick(
    now_ms: i64,
    timestamps: impl IntoIterator<Item = i64>,
) -> Option<Duration> {
    timestamps
        .into_iter()
        .map(|then_ms| {
            let diff_ms = now_ms.saturating_sub(then_ms);
            let wait_ms: i64 = if diff_ms < 45_000 {
                // "just now" changes to "1 min ago" at 45 s.
                45_000_i64.saturating_sub(diff_ms)
            } else if diff_ms < 120_000 {
                // "1 min ago" runs from 45 s until 120 s ("2 min ago").
                120_000 - diff_ms
            } else if diff_ms < 3_600_000 {
                let step = 60_000;
                step - (diff_ms % step)
            } else if diff_ms < 86_400_000 {
                let step = 3_600_000;
                step - (diff_ms % step)
            } else {
                let step = 86_400_000;
                step - (diff_ms % step)
            };
            Duration::from_millis(wait_ms.max(1) as u64)
        })
        .min()
}

fn quick_connect_recent_empty_text(key: Option<&str>) -> String {
    match key {
        Some(k) => format!(
            "Nothing yet. Bookmarks you open and connections made with Quick connect ({k}) appear here, unless you tick Private."
        ),
        None => "Nothing yet. Bookmarks you open and connections made with Quick connect appear here, unless you tick Private.".to_string(),
    }
}

#[cfg(test)]
mod files_tip_tests {
    use super::{add_menu_items, next_age_tick, quick_connect_recent_empty_text};
    use std::time::Duration;

    #[test]
    fn next_age_tick_matches_relative_time_boundaries() {
        const NOW: i64 = 10_000_000_000;
        const SEC: i64 = 1_000;
        const MIN: i64 = 60_000;
        const HOUR: i64 = 3_600_000;
        const DAY: i64 = 86_400_000;

        assert_eq!(next_age_tick(NOW, []), None);

        // < 1 h: 45s boundary for "just now", 75s from 45s to 2m, then 60s minute boundaries.
        assert_eq!(next_age_tick(NOW, [NOW]), Some(Duration::from_secs(45)));
        assert_eq!(
            next_age_tick(NOW, [NOW - 45 * SEC]),
            Some(Duration::from_secs(75))
        );
        assert_eq!(
            next_age_tick(NOW, [NOW - (5 * MIN + 20 * SEC)]),
            Some(Duration::from_secs(40))
        );

        // < 24 h: up to 1 h boundary.
        assert_eq!(
            next_age_tick(NOW, [NOW - HOUR]),
            Some(Duration::from_secs(3600))
        );
        assert_eq!(
            next_age_tick(NOW, [NOW - (2 * HOUR + 15 * MIN)]),
            Some(Duration::from_secs(45 * 60))
        );

        // >= 24 h: up to 24 h boundary.
        assert_eq!(
            next_age_tick(NOW, [NOW - DAY]),
            Some(Duration::from_secs(86_400))
        );
        assert_eq!(
            next_age_tick(NOW, [NOW - (36 * HOUR)]),
            Some(Duration::from_secs(12 * 3600))
        );
        assert_eq!(
            next_age_tick(NOW, [NOW - (2 * DAY + 3 * HOUR)]),
            Some(Duration::from_secs(21 * 3600))
        );

        // Earliest boundary wins across mixed ages.
        assert_eq!(
            next_age_tick(
                NOW,
                [NOW - 2 * DAY, NOW - 2 * HOUR, NOW - (5 * MIN + 20 * SEC)]
            ),
            Some(Duration::from_secs(40))
        );

        // Extreme future/past timestamps must never overflow.
        assert_eq!(
            next_age_tick(i64::MIN, [i64::MAX]),
            Some(Duration::from_millis(i64::MAX as u64))
        );
        assert!(next_age_tick(i64::MAX, [i64::MIN]).is_some());
    }

    #[test]
    fn quick_connect_hints_and_tooltip_use_custom_keybindings() {
        let mut o = std::collections::BTreeMap::new();
        o.insert("quick_connect".to_string(), "ctrl-alt-q".to_string());
        let km = crate::actions::Keymap::from_overrides(&o);
        let tip = crate::discover::action_tip(
            &km,
            "Quick connect",
            &crate::actions::Action::QuickConnect,
        );
        assert_eq!(tip, "Quick connect (Ctrl+Alt+Q)");
        let key = km.label(&crate::actions::Action::QuickConnect);
        assert!(quick_connect_recent_empty_text(key.as_deref()).contains("(Ctrl+Alt+Q)"));
        assert!(!quick_connect_recent_empty_text(key.as_deref()).contains("Ctrl+Shift+N"));

        o.insert("quick_connect".to_string(), String::new());
        let unbound = crate::actions::Keymap::from_overrides(&o);
        assert_eq!(
            crate::discover::action_tip(
                &unbound,
                "Quick connect",
                &crate::actions::Action::QuickConnect
            ),
            "Quick connect"
        );
        assert!(!quick_connect_recent_empty_text(None).contains('('));
    }

    #[test]
    fn add_menu_offers_new_bookmark_new_group_and_import() {
        let ids: Vec<String> = add_menu_items(&super::NewBookmarkPlace::default())
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(ids, ["add_bookmark", "add_group", "import_bookmarks"]);
    }
}

#[cfg(all(test, not(windows)))]
mod gpui_tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};

    #[gpui::test]
    fn sidebar_import_one_opens_import_dialog_with_preselect(cx: &mut TestAppContext) {
        let emitted: std::rc::Rc<std::cell::RefCell<Vec<AppRequest>>> =
            std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let emitted_cb = emitted.clone();

        let (sb, vcx): (_, &mut VisualTestContext) = cx.add_window_view(Sidebar::new);
        vcx.update(|_w, cx| {
            cx.subscribe(&sb, move |_s, req: &AppRequest, _cx| {
                emitted_cb.borrow_mut().push(req.clone());
            })
            .detach();
        });

        let host = nekoterm_core::ssh::HostSummary {
            alias: "bastion-tun".into(),
            hostname: "10.0.0.1".into(),
            user: Some("ops".into()),
            port: 22,
            identity_files: vec![],
            proxy_jump: None,
            proxy_command: Some("nc %h %p".into()),
            jumps: vec![],
            forward_x11: false,
            forward_x11_trusted: false,
            source: std::path::PathBuf::from("config"),
            line: 1,
        };
        sb.update_in(vcx, |s, window, cx| {
            s.menu_chosen("ssh_import_one", MenuTarget::SshConfig(host), window, cx);
        });
        vcx.run_until_parked();

        let reqs = emitted.borrow();
        assert_eq!(reqs.len(), 1);
        assert!(matches!(
            &reqs[0],
            AppRequest::Open(DialogKind::SshConfigImport {
                preselect: Some(alias)
            }) if alias == "bastion-tun"
        ));
    }

    type Emitted = std::rc::Rc<std::cell::RefCell<Vec<AppRequest>>>;

    /// Audit 5 C2: clearing the Recent list tells the root, which tells the other windows.
    #[gpui::test]
    fn clearing_recent_asks_the_root_to_tell_the_other_windows(cx: &mut TestAppContext) {
        let (sb, vcx, _beta, emitted) = search_sidebar(cx);
        sb.update_in(vcx, |s, _window, cx| s.clear_recents(cx));
        vcx.run_until_parked();
        assert!(
            emitted
                .borrow()
                .iter()
                .any(|r| matches!(r, AppRequest::RecentChanged))
        );
    }

    /// Audit 5 C1: a Move chosen from a menu opened before a sort was set changes nothing.
    #[gpui::test]
    fn move_while_sorted_does_not_reorder(cx: &mut TestAppContext) {
        let (sb, vcx, beta, _emitted) = search_sidebar(cx);
        sb.update_in(vcx, |s, _window, cx| {
            s.set_sort_mode(SortMode::Name, cx);
            s.move_step(MenuTarget::Bookmark(beta.clone()), -1, cx);
        });
        vcx.run_until_parked();
        sb.update_in(vcx, |s, _window, cx| {
            s.set_sort_mode(SortMode::Manual, cx);
        });
        sb.read_with(vcx, |s, _| {
            assert_eq!(
                s.rows[1].key, beta,
                "beta is still second in the stored order"
            );
        });
    }

    /// A loaded sidebar over bookmarks "alpha" (first row) and "beta"; returns beta's id and the
    /// requests the sidebar emits.
    fn search_sidebar(
        cx: &mut TestAppContext,
    ) -> (Entity<Sidebar>, &mut VisualTestContext, String, Emitted) {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        store
            .create_bookmark(nekoterm_store::Bookmark::ssh("alpha", "10.0.0.1", "ops"))
            .unwrap();
        let beta = store
            .create_bookmark(nekoterm_store::Bookmark::ssh("beta", "10.0.0.2", "ops"))
            .unwrap()
            .id;
        let (sb, vcx, emitted) = sidebar_over(cx, store);
        sb.read_with(vcx, |s, _| {
            assert_eq!(s.rows.len(), 2);
            assert_ne!(s.rows[0].key, beta, "alpha is the first row");
        });
        (sb, vcx, beta, emitted)
    }

    /// A loaded sidebar over `store`, and the requests it emits.
    fn sidebar_over(
        cx: &mut TestAppContext,
        store: nekoterm_store::Store,
    ) -> (Entity<Sidebar>, &mut VisualTestContext, Emitted) {
        let services = crate::app::Services::new(store);
        let themes = Arc::new(nekoterm_store::theme::builtin_themes());
        let palette = Palette::from_theme(&themes[0]);
        cx.update(|cx| {
            cx.set_global(services);
            cx.set_global(crate::app::SettingsGlobal(Arc::new(
                nekoterm_store::settings::AppSettings::default(),
            )));
            cx.set_global(crate::app::ThemesGlobal(themes));
            cx.set_global(palette);
            cx.set_global(crate::app::ProfilesGlobal(Arc::new(Vec::new())));
            cx.set_global(crate::app::KeymapGlobal(Default::default()));
        });
        let (sb, vcx): (Entity<Sidebar>, &mut VisualTestContext) = cx.add_window_view(Sidebar::new);
        vcx.run_until_parked();
        let emitted: Emitted = Default::default();
        let emitted_cb = emitted.clone();
        vcx.update(|_w, cx| {
            cx.subscribe(&sb, move |_s, req: &AppRequest, _cx| {
                emitted_cb.borrow_mut().push(req.clone());
            })
            .detach();
        });
        (sb, vcx, emitted)
    }

    fn press(key: &str) -> KeyDownEvent {
        KeyDownEvent {
            keystroke: gpui::Keystroke {
                modifiers: gpui::Modifiers::default(),
                key: key.into(),
                key_char: None,
            },
            is_held: false,
        }
    }

    fn connects(emitted: &Emitted) -> Vec<String> {
        emitted
            .borrow()
            .iter()
            .filter_map(|r| match r {
                AppRequest::Connect { bookmark_id, .. } => Some(bookmark_id.clone()),
                _ => None,
            })
            .collect()
    }

    /// Type `q` in the search box, move into the list (Down) and press Enter, all before the
    /// search answers: Enter waits for the result.
    fn type_down_enter(sb: &Entity<Sidebar>, vcx: &mut VisualTestContext, q: &str) {
        sb.update_in(vcx, |s, window, cx| {
            s.search.update(cx, |f, cx| f.set_text(q, cx));
            s.query_changed(cx);
            s.focus_list_first(window, cx);
            s.on_key(&press("enter"), window, cx);
        });
    }

    /// Search, answer, back to the search box ("/"), a new query, Down and Enter before the new
    /// search answers: Enter opens the new search's result, not the row selected from the
    /// previous results.
    #[gpui::test]
    fn a_second_search_opens_its_own_result_not_the_previous_selection(cx: &mut TestAppContext) {
        let (sb, vcx, beta, emitted) = search_sidebar(cx);
        sb.update_in(vcx, |s, window, cx| {
            s.search.update(cx, |f, cx| f.set_text("alpha", cx));
            s.query_changed(cx);
            s.focus_list_first(window, cx);
        });
        vcx.run_until_parked();
        sb.update_in(vcx, |s, window, cx| {
            assert_eq!(s.rows.len(), 1);
            s.on_key(&press("/"), window, cx);
        });
        type_down_enter(&sb, vcx, "beta");
        vcx.run_until_parked();
        assert_eq!(connects(&emitted), vec![beta]);
    }

    /// A row the user arrows to among the previous results while the new search runs: Enter
    /// waits for the answer, and opens nothing when the answer hides that row.
    #[gpui::test]
    fn enter_on_a_row_of_the_previous_results_waits_for_the_search(cx: &mut TestAppContext) {
        let (sb, vcx, _beta, emitted) = search_sidebar(cx);
        sb.update_in(vcx, |s, window, cx| {
            s.search.update(cx, |f, cx| f.set_text("alpha", cx));
            s.query_changed(cx);
            s.focus_list_first(window, cx);
        });
        vcx.run_until_parked();
        sb.update_in(vcx, |s, window, cx| {
            s.focus_search(window, cx);
            s.search.update(cx, |f, cx| f.set_text("beta", cx));
            s.query_changed(cx);
            s.focus_list_first(window, cx);
            s.on_key(&press("home"), window, cx);
            s.on_key(&press("enter"), window, cx);
        });
        vcx.run_until_parked();
        assert_eq!(connects(&emitted), Vec::<String>::new());
    }

    /// A reload (bookmarks changed elsewhere) while Enter waits re-runs the same search (what
    /// `reload` does once the tree arrives, called here directly so the re-run surely comes
    /// before the first answer): the wait carries over and the result still opens.
    #[gpui::test]
    fn a_waiting_enter_survives_a_reload(cx: &mut TestAppContext) {
        let (sb, vcx, beta, emitted) = search_sidebar(cx);
        type_down_enter(&sb, vcx, "beta");
        sb.update_in(vcx, |s, _window, cx| s.run_search(cx));
        vcx.run_until_parked();
        assert_eq!(connects(&emitted), vec![beta]);
    }

    /// A waiting Enter belongs to the search it was pressed for: the query edited with the
    /// mouse (another search) does not open that search's first result.
    #[gpui::test]
    fn a_waiting_enter_is_dropped_when_the_query_changes(cx: &mut TestAppContext) {
        let (sb, vcx, _beta, emitted) = search_sidebar(cx);
        type_down_enter(&sb, vcx, "beta");
        sb.update_in(vcx, |s, _window, cx| {
            s.search.update(cx, |f, cx| f.set_text("alpha", cx));
            s.query_changed(cx);
        });
        vcx.run_until_parked();
        assert_eq!(connects(&emitted), Vec::<String>::new());
    }

    /// Esc in the search box drops a waiting Enter: a later search opens nothing by itself.
    #[gpui::test]
    fn a_waiting_enter_is_dropped_by_escape_in_the_search_box(cx: &mut TestAppContext) {
        let (sb, vcx, _beta, emitted) = search_sidebar(cx);
        type_down_enter(&sb, vcx, "beta");
        sb.update_in(vcx, |s, _window, cx| {
            s.search.update(cx, |_f, cx| cx.emit(FieldEvent::Cancel));
        });
        vcx.run_until_parked();
        sb.update_in(vcx, |s, _window, cx| {
            s.search.update(cx, |f, cx| f.set_text("alpha", cx));
            s.query_changed(cx);
        });
        vcx.run_until_parked();
        assert_eq!(connects(&emitted), Vec::<String>::new());
    }

    /// A shortcut chord (Ctrl+...) in the list drops a waiting Enter, as any other key does.
    #[gpui::test]
    fn a_waiting_enter_is_dropped_by_a_shortcut_chord(cx: &mut TestAppContext) {
        let (sb, vcx, _beta, emitted) = search_sidebar(cx);
        type_down_enter(&sb, vcx, "beta");
        sb.update_in(vcx, |s, window, cx| {
            let mut chord = press("k");
            chord.keystroke.modifiers.control = true;
            s.on_key(&chord, window, cx);
        });
        vcx.run_until_parked();
        assert_eq!(connects(&emitted), Vec::<String>::new());
    }

    /// Focus leaving the list (a dialog, the terminal) drops a waiting Enter.
    #[gpui::test]
    fn a_waiting_enter_is_dropped_when_the_list_loses_focus(cx: &mut TestAppContext) {
        let (sb, vcx, _beta, emitted) = search_sidebar(cx);
        type_down_enter(&sb, vcx, "beta");
        vcx.update(|window, _| window.blur());
        vcx.run_until_parked();
        assert_eq!(connects(&emitted), Vec::<String>::new());
    }

    /// With no search running, the row picked on moving into the list is an ordinary selection:
    /// a rebuild (here a sort change) does not move it to whatever row is first now.
    #[gpui::test]
    fn without_a_search_the_picked_row_stays_through_a_rebuild(cx: &mut TestAppContext) {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let zulu = store
            .create_bookmark(nekoterm_store::Bookmark::ssh("zulu", "10.0.0.1", "ops"))
            .unwrap()
            .id;
        store
            .create_bookmark(nekoterm_store::Bookmark::ssh("alpha", "10.0.0.2", "ops"))
            .unwrap();
        let (sb, vcx, _emitted) = sidebar_over(cx, store);
        sb.update_in(vcx, |s, window, cx| {
            s.focus_list_first(window, cx);
            assert_eq!(s.selected_key.as_deref(), Some(zulu.as_str()));
            s.set_sort_mode(SortMode::Name, cx);
            assert_ne!(s.rows[0].key, zulu, "alpha sorts first");
            assert_eq!(s.selected_key.as_deref(), Some(zulu.as_str()));
        });
    }

    /// Up or Home before the search answers is the user's own choice: it is not moved to the
    /// first result, and dropped if the results hide it.
    #[gpui::test]
    fn an_arrow_before_the_search_answers_is_a_choice(cx: &mut TestAppContext) {
        let (sb, vcx, _beta, _emitted) = search_sidebar(cx);
        sb.update_in(vcx, |s, window, cx| {
            s.search.update(cx, |f, cx| f.set_text("beta", cx));
            s.query_changed(cx);
            s.focus_list_first(window, cx);
            s.on_key(&press("home"), window, cx);
        });
        vcx.run_until_parked();
        sb.read_with(vcx, |s, _| {
            assert_eq!(s.rows.len(), 1);
            assert_eq!(s.selected_key, None, "alpha was chosen and is hidden");
        });
    }

    /// A result inside a folder: the first row after the answer is the folder (shown as the
    /// result's ancestor), and the result is the row after it. The pick is the result, so Enter
    /// opens it instead of collapsing the search-forced folder.
    #[gpui::test]
    fn a_result_inside_a_folder_picks_the_result_not_the_folder(cx: &mut TestAppContext) {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        store
            .create_bookmark(nekoterm_store::Bookmark::ssh("alpha", "10.0.0.1", "ops"))
            .unwrap();
        let g = store.create_group("servers", None).unwrap().id;
        let mut b = nekoterm_store::Bookmark::ssh("beta", "10.0.0.2", "ops");
        b.group_id = Some(g.clone());
        let beta = store.create_bookmark(b).unwrap().id;
        let (sb, vcx, _emitted) = sidebar_over(cx, store);
        sb.update_in(vcx, |s, window, cx| {
            s.search.update(cx, |f, cx| f.set_text("beta", cx));
            s.query_changed(cx);
            s.focus_list_first(window, cx);
        });
        vcx.run_until_parked();
        sb.read_with(vcx, |s, _| {
            let keys: Vec<&str> = s.rows.iter().map(|r| r.key.as_str()).collect();
            assert_eq!(keys, vec![g.as_str(), beta.as_str()]);
            assert_eq!(s.selected_key.as_deref(), Some(beta.as_str()));
        });
    }

    /// Type a query and move into the list (Down) before the search answers: the old code
    /// selected the unfiltered first row, then the search result's rebuild dropped it, leaving
    /// no row selected, so Enter opened nothing.
    #[gpui::test]
    fn search_result_after_moving_into_the_list_selects_its_first_row(cx: &mut TestAppContext) {
        let (sb, vcx, beta, emitted) = search_sidebar(cx);
        sb.update_in(vcx, |s, window, cx| {
            s.search.update(cx, |f, cx| f.set_text("beta", cx));
            s.query_changed(cx);
            s.focus_list_first(window, cx);
        });
        vcx.run_until_parked();
        sb.read_with(vcx, |s, _| {
            assert_eq!(s.rows.len(), 1, "search applied");
            assert_eq!(s.selected_key.as_deref(), Some(beta.as_str()));
        });
        sb.update_in(vcx, |s, window, cx| s.on_key(&press("enter"), window, cx));
        vcx.run_until_parked();
        let reqs = emitted.borrow();
        assert!(
            matches!(&reqs[..], [AppRequest::Connect { bookmark_id, .. }] if *bookmark_id == beta),
            "Enter opens the search result"
        );
    }

    /// Enter pressed before the search answers acts on the result, not on the stale first row.
    #[gpui::test]
    fn enter_before_the_search_answers_opens_its_first_result(cx: &mut TestAppContext) {
        let (sb, vcx, beta, emitted) = search_sidebar(cx);
        sb.update_in(vcx, |s, window, cx| {
            s.search.update(cx, |f, cx| f.set_text("beta", cx));
            s.query_changed(cx);
            s.focus_list_first(window, cx);
            s.on_key(&press("enter"), window, cx);
        });
        vcx.run_until_parked();
        let reqs = emitted.borrow();
        assert!(
            matches!(&reqs[..], [AppRequest::Connect { bookmark_id, .. }] if *bookmark_id == beta),
            "Enter opens the search result, {} requests",
            reqs.len()
        );
    }

    /// A row the user chose stays chosen when the list rebuilds, and one that the filter hides is
    /// not replaced by another row behind the user's back.
    #[gpui::test]
    fn chosen_row_is_kept_across_a_search(cx: &mut TestAppContext) {
        let (sb, vcx, beta, _emitted) = search_sidebar(cx);
        sb.update_in(vcx, |s, window, cx| {
            s.focus_list_first(window, cx);
            s.on_key(&press("down"), window, cx);
            assert_eq!(s.selected_key.as_deref(), Some(beta.as_str()));
            s.search.update(cx, |f, cx| f.set_text("bet", cx));
            s.query_changed(cx);
        });
        vcx.run_until_parked();
        sb.read_with(vcx, |s, _| {
            assert_eq!(s.selected_key.as_deref(), Some(beta.as_str()));
        });
        sb.update_in(vcx, |s, _window, cx| {
            s.search.update(cx, |f, cx| f.set_text("alp", cx));
            s.query_changed(cx);
        });
        vcx.run_until_parked();
        sb.read_with(vcx, |s, _| {
            assert_eq!(s.rows.len(), 1);
            assert_eq!(s.selected_key, None, "hidden choice is dropped, not moved");
        });
    }

    /// Two windows open different folders (J4): each one's change is written as a change of
    /// that folder, not as the window's whole set, so both survive in the settings.
    #[gpui::test]
    fn two_windows_opening_different_folders_both_survive(cx: &mut TestAppContext) {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let services = crate::app::Services::new(store.clone());
        let themes = Arc::new(nekoterm_store::theme::builtin_themes());
        let palette = Palette::from_theme(&themes[0]);
        cx.update(|cx| {
            cx.set_global(services);
            cx.set_global(crate::app::SettingsGlobal(Arc::new(
                nekoterm_store::settings::AppSettings::default(),
            )));
            cx.set_global(crate::app::ThemesGlobal(themes));
            cx.set_global(palette);
            cx.set_global(crate::app::ProfilesGlobal(Arc::new(Vec::new())));
            cx.set_global(crate::app::KeymapGlobal(Default::default()));
        });
        let w1 = cx.add_window(Sidebar::new);
        let w2 = cx.add_window(Sidebar::new);
        cx.run_until_parked();
        let stored = || {
            let s = store.settings().expect("settings");
            let mut v = crate::app::extra_strings(&s, ui_keys::EXPANDED_GROUPS);
            v.sort();
            v
        };
        let _ = w1.update(cx, |s, _, cx| s.toggle("folder-a", Some(true), cx));
        let _ = w2.update(cx, |s, _, cx| s.toggle("folder-b", Some(true), cx));
        cx.executor().advance_clock(EXPANDED_SAVE_DELAY * 2);
        cx.run_until_parked();
        assert_eq!(
            stored(),
            vec!["folder-a", "folder-b"],
            "no last writer wins"
        );
        // Window 2 closes folder b and window 1 opens folder c: again both changes stay, and
        // folder a (window 2 never saw it opened) is not closed by window 2's write.
        let _ = w2.update(cx, |s, _, cx| s.toggle("folder-b", Some(false), cx));
        let _ = w1.update(cx, |s, _, cx| s.toggle("folder-c", Some(true), cx));
        cx.executor().advance_clock(EXPANDED_SAVE_DELAY * 2);
        cx.run_until_parked();
        assert_eq!(stored(), vec!["folder-a", "folder-c"]);
        // Every window follows the settings read that comes after the writes.
        let s = store.settings().expect("settings");
        for w in [w1, w2] {
            let _ = w.update(cx, |sb, _, cx| {
                sb.on_settings(&s, Some(1), cx);
                let mut open: Vec<String> = sb.expansion.user().iter().cloned().collect();
                open.sort();
                assert_eq!(open, vec!["folder-a", "folder-c"]);
            });
        }
    }

    /// Item 14 with item 17: window 1 opens a folder; window 2, which has not read that yet,
    /// shows the folder only because a search forced it open, and the user closes it there.
    /// That changes nothing saved: no "closed" change is written, so window 1's folder stays
    /// open on disk, and window 2 follows it once the search ends.
    #[gpui::test]
    fn closing_a_search_forced_folder_never_closes_another_windows_folder(cx: &mut TestAppContext) {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let g = store.create_group("servers", None).unwrap().id;
        let mut b = nekoterm_store::Bookmark::ssh("beta", "10.0.0.2", "ops");
        b.group_id = Some(g.clone());
        store.create_bookmark(b).unwrap();
        let services = crate::app::Services::new(store.clone());
        let themes = Arc::new(nekoterm_store::theme::builtin_themes());
        let palette = Palette::from_theme(&themes[0]);
        cx.update(|cx| {
            cx.set_global(services);
            cx.set_global(crate::app::SettingsGlobal(Arc::new(
                nekoterm_store::settings::AppSettings::default(),
            )));
            cx.set_global(crate::app::ThemesGlobal(themes));
            cx.set_global(palette);
            cx.set_global(crate::app::ProfilesGlobal(Arc::new(Vec::new())));
            cx.set_global(crate::app::KeymapGlobal(Default::default()));
        });
        let w1 = cx.add_window(Sidebar::new);
        let w2 = cx.add_window(Sidebar::new);
        cx.run_until_parked();
        let stored = || {
            let s = store.settings().expect("settings");
            crate::app::extra_strings(&s, ui_keys::EXPANDED_GROUPS)
        };
        let _ = w1.update(cx, |s, _, cx| s.toggle(&g, Some(true), cx));
        cx.executor().advance_clock(EXPANDED_SAVE_DELAY * 2);
        cx.run_until_parked();
        assert_eq!(stored(), vec![g.clone()]);
        let _ = w2.update(cx, |s, _, cx| {
            s.search.update(cx, |f, cx| f.set_text("beta", cx));
            s.query_changed(cx);
        });
        cx.run_until_parked();
        let _ = w2.update(cx, |s, _, cx| {
            assert!(s.expansion.open(&g).is_open(), "forced open by the search");
            assert!(!s.expansion.user().contains(&g));
            s.toggle(&g, None, cx);
            assert!(!s.expansion.open(&g).is_open(), "closed on screen");
        });
        cx.executor().advance_clock(EXPANDED_SAVE_DELAY * 2);
        cx.run_until_parked();
        assert_eq!(stored(), vec![g.clone()], "window 1's folder stays open");
        let s = store.settings().expect("settings");
        let _ = w2.update(cx, |sb, _, cx| {
            sb.on_settings(&s, Some(1), cx);
            assert!(sb.expansion.user().contains(&g), "window 2 follows");
        });
    }
}
