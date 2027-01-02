//! The tab strip's window side: the right-click menu of a tab (Move left, Move right, Close
//! tab), the hooks the strip uses for dragging a tab (`ui/tab_drag.rs`), and the move itself.

use super::tmux::TmuxRename;
use super::*;
use crate::tab_move::SplitRefusal;
use crate::ui::arrange::ArrangeMode;
use crate::ui::dock::{Docked, PaneDropZone};
use crate::ui::menu::MenuItem;
use crate::ui::panes::PaneMoveResult;
use crate::ui::tab_drag::{self, DropTarget, PaneDropTarget, TabDrag, TabHooks};
use crate::ui::tab_number;
use crate::ui::tiles::Dir;
use gpui::{Point, WindowId};

/// How long discovered shells stay fresh before re-probing in the background on menu open.
const SHELL_REFRESH_TTL: std::time::Duration = std::time::Duration::from_secs(30);

/// What a tab copy is: "Duplicate tab" opens a second tab like this one, "Save tab as layout"
/// writes the tab's panes down as a template.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TabCopy {
    Duplicate,
    SaveLayout,
}

impl TabCopy {
    /// The short note a disabled menu entry carries after its name.
    pub(super) fn menu_hint(self) -> &'static str {
        match self {
            TabCopy::Duplicate => "use New tmux window",
            TabCopy::SaveLayout => "not for tmux windows",
        }
    }
}

/// The one rule for copying a tab: a tmux window is never duplicated or captured. Its panes are
/// virtual (a local pane opened from the gateway's bookmark), so a copy would open the gateway's
/// plain SSH login or a new local shell, not the window. `Some(reason)` is the refusal, shown in
/// the menu and as a toast when the action is reached another way.
pub(super) fn tmux_window_copy_refusal(
    is_tmux_window: bool,
    copy: TabCopy,
) -> Option<&'static str> {
    if !is_tmux_window {
        return None;
    }
    Some(match copy {
        TabCopy::Duplicate => "A tmux window can't be duplicated; use New tmux window",
        TabCopy::SaveLayout => "A tmux window can't be saved to a layout",
    })
}

/// The menu of a tmux window tab: rename and close, with the copy items shown disabled and the
/// reason in their label.
/// One wording for "make a layout from this tab", in the tab menu, the "+" menu and the tmux
/// window menu. It ends in dots because it opens a window that asks for the layout's name.
pub(super) const SAVE_LAYOUT_LABEL: &str = crate::layouts_ui::SAVE_LAYOUT_LABEL;

/// The list "Arrange panes..." opens: the six layouts plus Rotate split and Equalize splits.
pub(super) fn arrange_items() -> Vec<MenuItem> {
    vec![
        MenuItem::new("arrange_columns", "Even columns"),
        MenuItem::new("arrange_rows", "Even rows"),
        MenuItem::new("arrange_grid", "Grid"),
        MenuItem::new("arrange_main_stack", "Main + stack"),
        MenuItem::new("arrange_cascade", "Cascade"),
        MenuItem::new("arrange_tile", "Tile all"),
        MenuItem::new("rotate_split", "Rotate split").separator(),
        MenuItem::new("equalize_splits", "Equalize splits"),
    ]
}

/// The submenu behind "Close & reopen...": batch close (skipping pinned tabs) and reopen closed.
pub(super) fn close_more_items(
    can_close_others: bool,
    can_close_right: bool,
    can_reopen_closed: bool,
    keymap: &Keymap,
) -> Vec<MenuItem> {
    let mut reopen = MenuItem::new("reopen_closed_tab", "Reopen closed tab")
        .separator()
        .enabled(can_reopen_closed);
    if let Some(sc) = keymap
        .label(&Action::ReopenClosedTab)
        .filter(|s| !s.is_empty())
    {
        reopen = reopen.shortcut(sc);
    }
    vec![
        MenuItem::new("close_others", "Close other tabs").enabled(can_close_others),
        MenuItem::new("close_right", "Close tabs to the right").enabled(can_close_right),
        reopen,
    ]
}

/// The submenu behind "Tab group...": create a group, assign to an existing group (up to 6 shown
/// so the submenu stays within `MAX_MENU_ROWS`; if `current_group` lies beyond the first 6, swap
/// it into the 6th slot so the tab's active group is always visible), or manage the current group.
pub(super) fn tab_group_items(
    groups: &[crate::ui::panes::TabGroup],
    current_group: Option<u64>,
) -> Vec<MenuItem> {
    let mut items = vec![MenuItem::new("group_new", "New tab group...")];
    let mut shown: Vec<&crate::ui::panes::TabGroup> = groups.iter().take(6).collect();
    if let Some(cid) = current_group
        && !shown.iter().any(|g| g.id == cid)
        && let Some(cur) = groups.iter().find(|g| g.id == cid)
    {
        if shown.len() == 6 {
            shown[5] = cur;
        } else {
            shown.push(cur);
        }
    }
    for (i, g) in shown.into_iter().enumerate() {
        let mark = if Some(g.id) == current_group {
            "\u{2713} "
        } else {
            "  "
        };
        let label = format!("{mark}{}", crate::ui::display::display_text(&g.name, 40));
        let mut item = MenuItem::new(format!("group_assign:{}", g.id), label);
        if i == 0 {
            item = item.separator();
        }
        items.push(item);
    }
    if current_group.is_some() {
        items.push(MenuItem::new("group_remove", "Remove from tab group").separator());
        items.push(MenuItem::new("group_rename", "Rename tab group..."));
        items.push(MenuItem::new("group_recolor", "Cycle tab group color"));
        items.push(MenuItem::new(
            "group_collapse",
            "Collapse / expand tab group",
        ));
    }
    items
}

fn tmux_window_menu_items() -> Vec<MenuItem> {
    let disabled = |id: &str, name: &str, copy: TabCopy| {
        let label = match tmux_window_copy_refusal(true, copy) {
            Some(_) => format!("{name} ({})", copy.menu_hint()),
            None => name.to_string(),
        };
        MenuItem::new(id, label).enabled(false)
    };
    vec![
        MenuItem::new("rename", "Rename tmux window..."),
        disabled("duplicate", "Duplicate tab", TabCopy::Duplicate),
        disabled("save_layout", SAVE_LAYOUT_LABEL, TabCopy::SaveLayout),
        MenuItem::new("close", "Close tmux window").separator(),
    ]
}

/// What `root/ui_map.rs` (the ways-in dump, test only) reads from this file's private menus.
#[cfg(test)]
pub(super) mod ui_map_hooks {
    use super::*;

    /// The tab right-click menu for tab `idx` of `len`, with other windows open and every
    /// optional entry on.
    pub(in crate::root) fn tab_items(idx: usize, len: usize, keymap: &Keymap) -> Vec<MenuItem> {
        menu_items(idx, len, 1, true, true, false, true, keymap)
    }

    /// The submenu behind "Close & reopen...".
    pub(in crate::root) fn close_more_list_items(keymap: &Keymap) -> Vec<MenuItem> {
        close_more_items(true, true, true, keymap)
    }

    /// The submenu behind "Tab group..." with one active group.
    pub(in crate::root) fn tab_group_list_items() -> Vec<MenuItem> {
        let sample = vec![crate::ui::panes::TabGroup {
            id: 1,
            name: "Work".into(),
            color_index: 0,
            collapsed: false,
        }];
        tab_group_items(&sample, Some(1))
    }

    /// The list "Move tab..." opens, with other windows open.
    pub(in crate::root) fn move_list_items(
        idx: usize,
        len: usize,
        keymap: &Keymap,
    ) -> Vec<MenuItem> {
        move_items(idx, len, 1, keymap)
    }

    /// The menu of a tmux window tab.
    pub(in crate::root) fn tmux_window_items() -> Vec<MenuItem> {
        tmux_window_menu_items()
    }

    /// What the "+" menu adds after the shells: saved layouts and "Save tab as layout...".
    pub(in crate::root) fn plus_layout_items(
        layouts: &[nekoterm_store::layouts::SavedLayout],
    ) -> Vec<MenuItem> {
        let mut items = vec![MenuItem::new("anchor", "x")];
        append_layout_items(&mut items, layouts, false);
        items.remove(0);
        items
    }
}

/// What an open tab-bar menu is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TabMenuKind {
    Tab(u64),
    Picker,
}

/// What a dragged tab is currently hovering over: either a strip insertion slot or a terminal-area
/// dock zone, never both at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TabDragHover {
    Strip {
        source_window: WindowId,
        tab_id: u64,
        slot: usize,
    },
    Dock {
        source_window: WindowId,
        tab_id: u64,
        pane: PaneId,
        dir: Dir,
        cue: tab_drag::DockCue,
    },
}

/// What a dragged pane header is currently hovering over: another tab in the strip, the `+`
/// button, or one of the 5 drop zones on a pane in the active tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PaneDragHover {
    Tab {
        pane: PaneId,
        tab_id: u64,
    },
    NewTab {
        pane: PaneId,
    },
    Pane {
        src: PaneId,
        dst: PaneId,
        zone: PaneDropZone,
        allowed: bool,
    },
}

/// The strip slot hovered by `(source_window, id)`, or `None` if nothing or a different tab/zone is hovered.
fn strip_drop_slot(hover: Option<TabDragHover>, source_window: WindowId, id: u64) -> Option<usize> {
    match hover {
        Some(TabDragHover::Strip {
            source_window: sw,
            tab_id,
            slot,
        }) if sw == source_window && tab_id == id => Some(slot),
        _ => None,
    }
}

/// The dock zone hovered by `(source_window, id)`, or `None` if nothing or a different tab/zone is hovered.
fn dock_drop_target(
    hover: Option<TabDragHover>,
    source_window: WindowId,
    id: u64,
) -> Option<(PaneId, Dir)> {
    match hover {
        Some(TabDragHover::Dock {
            source_window: sw,
            tab_id,
            pane,
            dir,
            ..
        }) if sw == source_window && tab_id == id => Some((pane, dir)),
        _ => None,
    }
}

/// Tab IDs to close for "Close other tabs", keeping `keep_tab_id`.
/// What a close question says about `tmux` attached tmux gateways among what closes: closing one
/// detaches tmux, and its session keeps running on the server (the toast after the close says
/// the same). It must not be counted among the sessions closing ends.
pub(super) fn tmux_close_sentence(tmux: usize) -> Option<String> {
    match tmux {
        0 => None,
        1 => Some("tmux is detached; its session keeps running on the server.".into()),
        n => Some(format!(
            "tmux is detached in {n} tabs; their sessions keep running on the server."
        )),
    }
}

/// The message of the question before closing a window: `live` sessions closing ends, and `tmux`
/// attached tmux gateways closing only detaches.
pub(super) fn window_close_message(live: usize, tmux: usize) -> String {
    let message = match live {
        0 => String::new(),
        1 => "One session is still running in this window. Closing it ends it.".to_string(),
        n => format!("{n} sessions are still running in this window. Closing it ends them."),
    };
    with_tmux_sentence(message, tmux)
}

fn with_tmux_sentence(message: String, tmux: usize) -> String {
    match tmux_close_sentence(tmux) {
        Some(s) => format!("{message} {s}").trim().to_string(),
        None => message,
    }
}

/// The message of the question before quitting: `live` sessions quitting ends, and `tmux`
/// attached tmux gateways quitting only detaches.
pub(crate) fn quit_message(live: usize, tmux: usize) -> String {
    let message = match live {
        0 => String::new(),
        1 => "One session is still running. Quitting ends it.".to_string(),
        n => format!("{n} sessions are still running. Quitting ends them."),
    };
    with_tmux_sentence(message, tmux)
}

/// The message of the question before closing `tabs` tabs: `live` sessions closing ends, and
/// `tmux` attached tmux gateways closing only detaches ([`tmux_close_sentence`]).
pub(super) fn close_tabs_message(tabs: usize, live: usize, tmux: usize) -> String {
    let noun = if tabs == 1 { "tab" } else { "tabs" };
    let mut message = match live {
        0 => format!("Closing {tabs} {noun}."),
        1 => format!("Closing {tabs} {noun}; 1 session is still running. Closing ends it."),
        n => format!("Closing {tabs} {noun}; {n} sessions are still running. Closing ends them."),
    };
    if let Some(s) = tmux_close_sentence(tmux) {
        message = format!("{message} {s}");
    }
    message
}

/// How many session titles a close or quit question lists before it says "and N more".
pub(crate) const DETAIL_LINES_MAX: usize = 8;

/// The longest a title is drawn in a detail line (the text is a program's or a server's).
const TITLE_MAX: usize = 120;

/// The detail lines of a close or quit question: the titles of the live sessions it ends (the
/// first `DETAIL_LINES_MAX`), then one line saying how many more there are.
pub(crate) fn running_detail_lines(titles: &[String]) -> Vec<crate::binding_trust::DetailLine> {
    let line = |text: String| crate::binding_trust::DetailLine {
        label: "Running".into(),
        text,
        danger: false,
    };
    let mut out: Vec<_> = titles
        .iter()
        .take(DETAIL_LINES_MAX)
        .map(|t| line(crate::ui::display::display_text(t, TITLE_MAX)))
        .collect();
    if titles.len() > DETAIL_LINES_MAX {
        out.push(line(format!(
            "and {} more",
            titles.len() - DETAIL_LINES_MAX
        )));
    }
    out
}

/// How many tabs have at least one pane the answer is true for (`tabs`: per tab, one flag per
/// pane). "tmux is detached in N tabs" counts tabs, not their panes.
pub(crate) fn tabs_with_any<I: IntoIterator<Item = bool>>(
    tabs: impl IntoIterator<Item = I>,
) -> usize {
    tabs.into_iter()
        .map(|t| t.into_iter().any(|b| b))
        .filter(|&b| b)
        .count()
}

/// The message of the question before closing one tab of `title` with `panes` panes, `live` of
/// them with a running session. A tab that holds a tmux window is worded as that: closing it
/// ends the window and what runs in it.
pub(super) fn tab_close_message(
    title: &str,
    panes: usize,
    live: usize,
    tmux_gateways: usize,
    tmux_window: bool,
) -> String {
    if tmux_window && live > 0 {
        if panes == 1 {
            format!(
                "\"{title}\" is a tmux window with a running program. Closing the tab ends the window."
            )
        } else {
            format!(
                "\"{title}\" is a tmux window with {panes} panes; {live} still have a running program. Closing the tab ends the window and them."
            )
        }
    } else if live == 0 && tmux_gateways > 0 {
        format!("Closing \"{title}\" detaches tmux; its session keeps running on the server.")
    } else if panes == 1 {
        format!("\"{title}\" still has a running session. Closing the tab ends it.")
    } else if live == 1 {
        format!(
            "\"{title}\" has {panes} panes; 1 session is still running. Closing the tab ends it."
        )
    } else {
        format!(
            "\"{title}\" has {panes} panes; {live} sessions are still running. Closing the tab ends them."
        )
    }
}

/// What the window is called in the Move-to-window menu: the title of the main-row entry that
/// holds the active tab (`main`, the titles the tab bar shows, and `active_main` its place), so a
/// tmux session is named by its title and not by the name of its active window; "NekoTerm" with
/// no tab at all.
pub(super) fn window_meta_title(main: &[String], active_main: usize) -> String {
    main.get(active_main)
        .cloned()
        .unwrap_or_else(|| "NekoTerm".into())
}

pub(super) fn other_tab_ids(tab_ids: &[u64], keep_tab_id: u64) -> Vec<u64> {
    tab_ids
        .iter()
        .copied()
        .filter(|&id| id != keep_tab_id)
        .collect()
}

/// Tab IDs to close for "Close tabs to the right" of `anchor_tab_id`.
pub(super) fn right_tab_ids(tab_ids: &[u64], anchor_tab_id: u64) -> Vec<u64> {
    match tab_ids.iter().position(|&id| id == anchor_tab_id) {
        Some(i) => tab_ids[i + 1..].to_vec(),
        None => Vec::new(),
    }
}

/// The tabs a batch-close entry of a tab's menu closes: `"close_others"` or `"close_right"` over
/// the tabs the main row shows (a tmux session's windows are not among them), kept or anchored at
/// `tab_id`; nothing for any other entry.
#[cfg(test)]
pub(super) fn batch_close_targets(
    action: &str,
    rows: &crate::ui::tmux_rows::Rows,
    ws_ids: &[u64],
    tab_id: u64,
) -> Vec<u64> {
    batch_close_targets_unpinned(action, rows, ws_ids, &[], tab_id)
}

/// Like [`batch_close_targets`], also excluding any pinned tab ids so batch close never closes
/// pinned tabs.
pub(super) fn batch_close_targets_unpinned(
    action: &str,
    rows: &crate::ui::tmux_rows::Rows,
    ws_ids: &[u64],
    pinned_ids: &[u64],
    tab_id: u64,
) -> Vec<u64> {
    let main = crate::ui::tmux_rows::main_tab_ids(rows, ws_ids);
    let raw = match action {
        "close_others" => other_tab_ids(&main, tab_id),
        "close_right" => right_tab_ids(&main, tab_id),
        _ => Vec::new(),
    };
    raw.into_iter()
        .filter(|id| !pinned_ids.contains(id))
        .collect()
}

/// The place and the count the tab menu is built with for the workspace tab `idx`: its place in
/// the main row and the row's length (the workspace's own when the tab is not in the row).
pub(super) fn menu_geometry(
    rows: &crate::ui::tmux_rows::Rows,
    idx: usize,
    ws_len: usize,
) -> (usize, usize) {
    crate::ui::tmux_rows::menu_place(rows, idx).unwrap_or((idx, ws_len))
}

/// The pane header's options menu (`Root::open_pane_header_menu`): watch only on or off, and the
/// opt-out from broadcast typing. `observe_key` is the chord bound to watch only, if any.
pub(super) fn pane_options_items(
    observe: bool,
    broadcast_opt_out: bool,
    observe_key: Option<String>,
) -> Vec<MenuItem> {
    let mut obs = MenuItem::new(
        "pane_toggle_observe",
        crate::watch_only::menu_label(observe),
    );
    if let Some(k) = observe_key {
        obs = obs.shortcut(k);
    }
    let bcast = if broadcast_opt_out {
        "Include in broadcast"
    } else {
        "Exclude from broadcast"
    };
    vec![
        obs,
        MenuItem::new("pane_toggle_broadcast_opt_out", bcast),
        MenuItem::new(
            "toggle_broadcast_tab",
            crate::term_menu::BROADCAST_TAB_LABEL,
        )
        .separator(),
        MenuItem::new(
            "toggle_broadcast_all",
            crate::term_menu::BROADCAST_ALL_LABEL,
        ),
    ]
}

/// The snap menu of a floating pane's header (`Root::open_snap_menu`): ids are `snap_<index>`
/// into `SnapZone::ALL`.
pub(super) fn snap_menu_items() -> Vec<MenuItem> {
    crate::ui::floating::SnapZone::ALL
        .iter()
        .enumerate()
        .map(|(i, z)| {
            let mut item = MenuItem::new(format!("snap_{i}"), z.label());
            if i == 4 || i == 8 || i == 11 {
                item = item.separator();
            }
            item
        })
        .collect()
}
/// The list "Move tab..." opens: one step left or right (with the keymap's shortcuts), to a new
/// window, and to another open window. An entry with nowhere to go is shown disabled.
pub(super) fn move_items(
    idx: usize,
    len: usize,
    other_windows: usize,
    keymap: &Keymap,
) -> Vec<MenuItem> {
    let mut left = MenuItem::new("move_left", "Move tab left")
        .enabled(tab_drag::step(idx, false, len).is_some());
    if let Some(k) = keymap.label(&Action::MoveTab {
        direction: crate::actions::TabMove::Left,
    }) {
        left = left.shortcut(k);
    }
    let mut right = MenuItem::new("move_right", "Move tab right")
        .enabled(tab_drag::step(idx, true, len).is_some());
    if let Some(k) = keymap.label(&Action::MoveTab {
        direction: crate::actions::TabMove::Right,
    }) {
        right = right.shortcut(k);
    }
    let mut move_new = MenuItem::new("move_new_window", "Move tab to new window")
        .separator()
        .enabled(len > 1);
    if let Some(sc) = keymap
        .label(&Action::MoveTabToNewWindow)
        .filter(|s| !s.is_empty())
    {
        move_new = move_new.shortcut(sc);
    }
    let mut items = vec![left, right, move_new];
    if other_windows > 0 {
        items.push(MenuItem::new("move_to_window", "Move tab to window..."));
    }
    items
}

/// The menu's entries for the tab at `idx` of `len`: move, split beside another tab, layout
/// arrangements, pin, tab group, rename, duplicate/reconnect, save layout, close, and the
/// "Close & reopen..." submenu. At most 12 rows even with `open_tmux_session` inserted (UI guard
/// `long-menu`).
#[allow(clippy::too_many_arguments)]
fn menu_items(
    idx: usize,
    len: usize,
    other_windows: usize,
    can_reconnect: bool,
    can_duplicate: bool,
    pinned: bool,
    can_close_more: bool,
    keymap: &Keymap,
) -> Vec<MenuItem> {
    let moves = move_items(idx, len, other_windows, keymap);
    let mut pin =
        MenuItem::new("toggle_pin", if pinned { "Unpin tab" } else { "Pin tab" }).separator();
    if let Some(sc) = keymap
        .label(&Action::TogglePinTab)
        .filter(|s| !s.is_empty())
    {
        pin = pin.shortcut(sc);
    }
    let mut group = MenuItem::new("tab_group", "Tab group...").enabled(!pinned);
    if let Some(sc) = keymap
        .label(&Action::AssignTabGroup)
        .filter(|s| !s.is_empty())
    {
        group = group.shortcut(sc);
    }
    vec![
        MenuItem::new("move_menu", "Move tab...").enabled(moves.iter().any(|m| m.enabled)),
        MenuItem::new("split_with_tab", "Split right with tab...").enabled(len > 1),
        MenuItem::new("arrange_panes", "Arrange panes...").separator(),
        pin,
        group,
        MenuItem::new("rename", "Rename tab...").separator(),
        MenuItem::new("duplicate", "Duplicate tab").enabled(can_duplicate),
        MenuItem::new("reconnect", "Reconnect").enabled(can_reconnect),
        MenuItem::new("save_layout", SAVE_LAYOUT_LABEL),
        MenuItem::new("close", "Close tab").separator(),
        MenuItem::new("close_more", "Close & reopen...").enabled(can_close_more),
    ]
}

/// A tab in the "Split right with tab..." list: its place on the strip, then its name.
fn split_with_label(place: usize, title: &str) -> String {
    format!("{place}  {}", crate::ui::display::display_text(title, 48))
}

/// The tab shown now and the one shown before it, as `Root::shown_tabs_seen` keeps them.
type ShownSeen = (Option<u64>, Option<u64>);

/// The tab `tab` goes beside when the choice is not asked: for a tab that is not shown, the tab
/// shown now; for the shown one, the tab shown before it (while the record is about it); then its
/// neighbour on the main row (right, then left). `ok`: the tab can be gone beside. None for the
/// only tab.
fn pick_partner(
    main: &[u64],
    shown: Option<u64>,
    seen: ShownSeen,
    tab: u64,
    ok: impl Fn(u64) -> bool,
) -> Option<u64> {
    let usable = |id: &u64| *id != tab && main.contains(id) && ok(*id);
    let first = if shown == Some(tab) {
        // The shown tab goes beside the one shown before it, while the record is about it.
        seen.1.filter(|_| seen.0 == Some(tab))
    } else {
        shown
    }
    .filter(usable);
    first.or_else(|| {
        let i = main.iter().position(|&id| id == tab)?;
        main[i + 1..]
            .iter()
            .chain(main[..i].iter().rev())
            .find(|id| usable(id))
            .copied()
    })
}

/// One tab of the main row as the "Split right with tab..." list shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SplitCandidate {
    pub(super) id: u64,
    /// Its place on the strip (1 = leftmost).
    place: usize,
    title: String,
    /// Why `tab` cannot go beside it; None when it can.
    pub(super) refusal: Option<SplitRefusal>,
}

/// The list for putting `tab` beside another: the tabs it can go beside, the default partner
/// first, then the ones that cannot be used (each with its reason). Computed once when the menu
/// opens; the menu entry and the list read the same answer.
fn split_candidates(
    main: &[(u64, String)],
    tab: u64,
    shown: Option<u64>,
    seen: ShownSeen,
    refusal_of: impl Fn(u64) -> Option<SplitRefusal>,
) -> Vec<SplitCandidate> {
    let ids: Vec<u64> = main.iter().map(|(id, _)| *id).collect();
    let first = pick_partner(&ids, shown, seen, tab, |id| refusal_of(id).is_none());
    let mut all: Vec<SplitCandidate> = main
        .iter()
        .enumerate()
        .filter(|(_, (id, _))| *id != tab)
        .map(|(i, (id, title))| SplitCandidate {
            id: *id,
            place: i + 1,
            title: title.clone(),
            refusal: refusal_of(*id),
        })
        .collect();
    all.sort_by_key(|c| (c.refusal.is_some(), Some(c.id) != first));
    all
}

/// Why "Split right with tab..." is disabled: the tab itself is refused, or no tab can take it.
fn split_menu_hint(source: Option<SplitRefusal>, cands: &[SplitCandidate]) -> Option<&'static str> {
    if let Some(why) = source {
        return Some(why.reason());
    }
    if cands.iter().all(|c| c.refusal.is_some()) {
        return Some("no tab to split with");
    }
    None
}

/// The list rows: a tab it can go beside is a row to choose; one it cannot is a disabled row that
/// says why.
fn split_with_items(cands: &[SplitCandidate]) -> Vec<MenuItem> {
    cands
        .iter()
        .map(|c| {
            let label = split_with_label(c.place, &c.title);
            match c.refusal {
                None => MenuItem::new(format!("beside:{}", c.id), label),
                Some(why) => MenuItem::new(
                    format!("beside:{}", c.id),
                    format!("{label} ({})", why.reason()),
                )
                .enabled(false),
            }
        })
        .collect()
}

/// Disable the menu's "Split right with tab..." with `hint` as its note.
fn apply_split_hint(items: &mut [MenuItem], hint: Option<&str>) {
    if let (Some(hint), Some(item)) = (hint, items.iter_mut().find(|i| i.id == "split_with_tab")) {
        item.label = format!("{} ({hint})", item.label);
        item.enabled = false;
    }
}

fn append_layout_items(
    items: &mut Vec<MenuItem>,
    layouts: &[nekoterm_store::layouts::SavedLayout],
    save_refused: bool,
) {
    let mut first = true;
    for l in layouts {
        let mut item = MenuItem::new(
            format!("layout:{}", l.id),
            format!("Layout: {}", crate::ui::display::display_text(&l.name, 48)),
        );
        if first && !items.is_empty() {
            item = item.separator();
        }
        first = false;
        items.push(item);
    }
    let mut save = MenuItem::new(
        "save_current",
        if save_refused {
            format!("{SAVE_LAYOUT_LABEL} ({})", TabCopy::SaveLayout.menu_hint())
        } else {
            SAVE_LAYOUT_LABEL.to_string()
        },
    )
    .enabled(!save_refused);
    if !items.is_empty() {
        save = save.separator();
    }
    items.push(save);
}

/// Like [`tab_drag::visible_drop_move`], also clamping the destination to the dragged tab's
/// pinned or unpinned partition (`0..pinned_count` vs `pinned_count..len`) so the insertion
/// indicator is suppressed whenever `Workspace::move_tab` would clamp to a no-op.
pub(super) fn partition_drop_move(
    from: usize,
    slot: usize,
    len: usize,
    pinned_count: usize,
    is_pinned: bool,
    shown: &[usize],
) -> Option<usize> {
    let raw_to = tab_drag::visible_drop_move(from, slot, len, shown)?;
    let clamped_to = if is_pinned {
        raw_to.min(pinned_count.saturating_sub(1))
    } else {
        raw_to.max(pinned_count).min(len.saturating_sub(1))
    };
    (clamped_to != from).then_some(clamped_to)
}

impl Root {
    /// The strip's hooks: what it needs from this window to drag and to open the menu.
    pub(super) fn tab_hooks(
        &mut self,
        titlebar: crate::ui::titlebar::TitlebarLayout,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> TabHooks {
        // The place is only meaningful while a drag is on: a drag that ended elsewhere (outside
        // the strip, Escape) leaves it behind and it is never drawn nor used.
        if !cx.has_active_drag() {
            self.tab_drag_hover = None;
            self.pane_drag_hover = None;
            self.active_tab_drag = None;
            self.tab_tear_off_hint.set(false);
        }
        let window_id = window.window_handle().window_id();
        let indicator = match self.tab_drag_hover {
            Some(TabDragHover::Strip {
                source_window,
                tab_id,
                slot,
            }) => {
                if source_window == window_id {
                    let pinned_count = self.ws.pinned_count();
                    let shown = self.shown_tab_places();
                    self.ws
                        .tab_index_by_id(tab_id)
                        .and_then(|from| {
                            let is_pinned = self.ws.tabs[from].pinned;
                            partition_drop_move(
                                from,
                                slot,
                                self.ws.tabs.len(),
                                pinned_count,
                                is_pinned,
                                &shown,
                            )
                        })
                        .map(|_| slot)
                } else {
                    (slot <= self.ws.tabs.len()).then_some(slot)
                }
            }
            _ => None,
        };
        let dock = match self.tab_drag_hover {
            Some(TabDragHover::Dock { pane, dir, cue, .. }) => Some((pane, dir, cue)),
            _ => None,
        };
        let pane_tab_highlight = match self.pane_drag_hover {
            Some(PaneDragHover::Tab { pane, tab_id })
                if self.ws.tab_index_of(pane) != self.ws.tab_index_by_id(tab_id) =>
            {
                Some(tab_id)
            }
            _ => None,
        };
        let pane_new_highlight = match self.pane_drag_hover {
            Some(PaneDragHover::NewTab { pane }) => {
                self.ws
                    .tab_index_of(pane)
                    .and_then(|i| self.ws.tabs.get(i))
                    .is_some_and(|t| t.pane_count() >= 2)
                    && !self.tmux_refuses_move(&[pane], &[])
            }
            _ => false,
        };
        let pane_drop = match self.pane_drag_hover {
            Some(PaneDragHover::Pane {
                dst, zone, allowed, ..
            }) => Some((dst, zone, allowed)),
            _ => None,
        };
        let content = self.measured.get();
        let (
            a,
            b_strip,
            b_dock,
            p_hover,
            p_tab,
            p_new,
            p_dock,
            c,
            d,
            e_unzoom,
            e_group,
            e_picker,
            e_new,
        ) = (
            cx.entity(),
            cx.entity(),
            cx.entity(),
            cx.entity(),
            cx.entity(),
            cx.entity(),
            cx.entity(),
            cx.entity(),
            cx.entity(),
            cx.entity(),
            cx.entity(),
            cx.entity(),
            cx.entity(),
        );
        TabHooks {
            window_id,
            indicator,
            dock,
            pane_tab_highlight,
            pane_new_highlight,
            pane_drop,
            content,
            numbers: tab_number::enabled(&self.settings),
            titlebar,
            tear_off_hint: self.tab_tear_off_hint.clone(),
            on_hover: Rc::new(move |drag, target, window, cx| {
                let drag = drag.clone();
                a.update(cx, |r, cx| {
                    r.active_tab_drag = Some(drag.clone());
                    let next = match target {
                        Some(DropTarget::Slot(slot)) => Some(TabDragHover::Strip {
                            source_window: drag.source_window,
                            tab_id: drag.tab_id,
                            slot,
                        }),
                        Some(DropTarget::Dock { pane, dir }) => {
                            let cue = r.dock_cue(&drag, pane, dir, window, cx);
                            Some(TabDragHover::Dock {
                                source_window: drag.source_window,
                                tab_id: drag.tab_id,
                                pane,
                                dir,
                                cue,
                            })
                        }
                        None => None,
                    };
                    if next.is_some() {
                        r.tab_tear_off_hint.set(false);
                    }
                    if r.tab_drag_hover != next {
                        r.tab_drag_hover = next;
                        cx.notify();
                    }
                })
            }),
            on_strip_drop: Rc::new(move |drag, window, cx| {
                let drag = drag.clone();
                b_strip.update(cx, |r, cx| r.drop_on_strip(&drag, window, cx))
            }),
            on_dock_drop: Rc::new(move |drag, window, cx| {
                let drag = drag.clone();
                b_dock.update(cx, |r, cx| r.drop_on_dock(&drag, window, cx))
            }),
            on_pane_hover: Rc::new(move |pane, target, window, cx| {
                p_hover.update(cx, |r, cx| {
                    let next = match target {
                        // A pane dropped back on its own tab leaves it as a tab of its own
                        // (as on `+` or the empty end of the strip).
                        Some(PaneDropTarget::Tab(tab_id)) if r.pane_in_tab(pane, tab_id) => {
                            Some(PaneDragHover::NewTab { pane })
                        }
                        Some(PaneDropTarget::Tab(tab_id)) => {
                            Some(PaneDragHover::Tab { pane, tab_id })
                        }
                        Some(PaneDropTarget::NewTab) => Some(PaneDragHover::NewTab { pane }),
                        Some(PaneDropTarget::Pane { pane: dst, zone }) => {
                            let allowed = r.pane_drag_allowed(pane, dst, zone, window, cx);
                            Some(PaneDragHover::Pane {
                                src: pane,
                                dst,
                                zone,
                                allowed,
                            })
                        }
                        None => None,
                    };
                    if r.pane_drag_hover != next {
                        r.pane_drag_hover = next;
                        cx.notify();
                    }
                })
            }),
            on_pane_tab_drop: Rc::new(move |pane, tab_id, window, cx| {
                p_tab.update(cx, |r, cx| r.drop_pane_on_tab(pane, tab_id, window, cx))
            }),
            on_pane_new_drop: Rc::new(move |pane, window, cx| {
                p_new.update(cx, |r, cx| r.drop_pane_on_new_tab(pane, window, cx))
            }),
            on_pane_dock_drop: Rc::new(move |pane, window, cx| {
                p_dock.update(cx, |r, cx| r.drop_pane_on_pane(pane, window, cx))
            }),
            on_rename: Rc::new(move |id, window, cx| {
                d.update(cx, |r, cx| {
                    if let Some(i) = r.ws.tab_index_by_id(id) {
                        r.rename_tab_prompt(i, window, cx);
                    }
                })
            }),
            on_unzoom: Rc::new(move |id, window, cx| {
                e_unzoom.update(cx, |r, cx| {
                    if r.focus_state(window, cx).blocks_content() {
                        return;
                    }
                    if r.ws.tab_index_by_id(id) == Some(r.ws.active)
                        && r.ws
                            .tabs
                            .get(r.ws.active)
                            .is_some_and(|t| t.zoomed.is_some())
                    {
                        r.toggle_zoom(window, cx);
                    }
                })
            }),
            on_toggle_group: Rc::new(move |group_id, window, cx| {
                e_group.update(cx, |r, cx| {
                    if r.focus_state(window, cx).blocks_content() {
                        return;
                    }
                    r.toggle_tab_group_collapsed(group_id, cx);
                })
            }),
            on_picker: Rc::new(move |at, window, cx| {
                e_picker.update(cx, |r, cx| r.open_tab_picker(at, window, cx))
            }),
            on_menu: Rc::new(move |id, at, window, cx| {
                c.update(cx, |r, cx| r.open_tab_menu(id, at, window, cx))
            }),
            on_new_menu: Rc::new(move |button, at, window, cx| {
                e_new.update(cx, |r, cx| r.open_shell_menu(button, at, window, cx))
            }),
            // The "+" opens the menu; the new-tab key is shown on its first item.
            new_tip: "New tab or connection".into(),
            close_tip: crate::discover::action_tip(&self.keymap, "Close tab", &Action::CloseTab),
            unzoom_tip: crate::discover::action_tip(
                &self.keymap,
                "Unzoom pane",
                &Action::ToggleZoom,
            ),
        }
    }

    /// A dragged tab was released over the strip: move it within this window or transfer it from
    /// another window when the active hover is a strip slot for this drag.
    fn drop_on_strip(&mut self, drag: &TabDrag, window: &mut Window, cx: &mut Context<Self>) {
        self.active_tab_drag = None;
        self.tab_tear_off_hint.set(false);
        let Some(slot) =
            strip_drop_slot(self.tab_drag_hover.take(), drag.source_window, drag.tab_id)
        else {
            cx.notify();
            return;
        };
        if self.focus_state(window, cx).blocks_content() || !self.modals.is_empty() {
            cx.notify();
            return;
        }
        let here = window.window_handle().window_id();
        if drag.source_window == here {
            if let Some(from) = self.ws.tab_index_by_id(drag.tab_id)
                && let Some(to) = tab_drag::visible_drop_move(
                    from,
                    slot,
                    self.ws.tabs.len(),
                    &self.shown_tab_places(),
                )
            {
                self.move_tab_to(from, to, window, cx);
            }
        } else {
            let tab_id = drag.tab_id;
            let src = drag.source_window;
            cx.defer(move |cx| {
                crate::window_hub::transfer_tab_to_window(src, tab_id, here, Some(slot), None, cx);
            });
        }
        cx.notify();
    }

    /// A dragged tab was released over the terminal dock area: dock it within this window or
    /// transfer and dock it from another window when the active hover is a dock target for it.
    fn drop_on_dock(&mut self, drag: &TabDrag, window: &mut Window, cx: &mut Context<Self>) {
        self.active_tab_drag = None;
        self.tab_tear_off_hint.set(false);
        let Some((pane, dir)) =
            dock_drop_target(self.tab_drag_hover.take(), drag.source_window, drag.tab_id)
        else {
            cx.notify();
            return;
        };
        if self.focus_state(window, cx).blocks_content() || !self.modals.is_empty() {
            cx.notify();
            return;
        }
        let here = window.window_handle().window_id();
        if drag.source_window == here {
            self.dock_tab_onto(drag.tab_id, pane, dir, window, cx);
        } else {
            let tab_id = drag.tab_id;
            let src = drag.source_window;
            cx.defer(move |cx| {
                crate::window_hub::transfer_tab_to_window(
                    src,
                    tab_id,
                    here,
                    None,
                    Some((pane, dir)),
                    cx,
                );
            });
        }
        cx.notify();
    }

    pub(super) fn finish_pane_move(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.intent = Some(Intent::ActivePane);
        self.sync_pane_visibility(cx);
        self.broadcast_reconcile(true, cx);
        self.apply_sizes(window, cx);
        self.apply_to_panes(window, cx);
        self.refresh_titles(window, cx);
        self.schedule_session_save(cx);
    }

    fn pane_drag_allowed(
        &self,
        src: PaneId,
        dst: PaneId,
        zone: PaneDropZone,
        window: &Window,
        cx: &gpui::App,
    ) -> bool {
        if src == dst || self.tmux_refuses_move(&[src, dst], &[]) {
            return false;
        }
        match zone {
            PaneDropZone::Center => true,
            PaneDropZone::Side(dir) => {
                let heads = self.dock_headers(cx);
                let header = |p: PaneId| heads.get(&p).copied().unwrap_or(0.0);
                self.ws
                    .move_pane_refusal(src, dst, dir, self.tile_box(window), &header)
                    .is_none()
            }
        }
    }

    pub(super) fn drop_pane_on_tab(
        &mut self,
        pane: PaneId,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pane_drag_hover = None;
        self.float_drag = None;
        self.snap_preview = None;
        if self.focus_state(window, cx).blocks_content()
            || !self.modals.is_empty()
            || self.tmux_refuses_move(&[pane], &[tab_id])
        {
            cx.notify();
            return;
        }
        if self.pane_in_tab(pane, tab_id) {
            self.drop_pane_on_new_tab(pane, window, cx);
            return;
        }
        if self.tmux_gateways.contains_key(&pane) && self.tab_has_tmux_gateway(tab_id) {
            cx.notify();
            return;
        }
        let from_tab_id = self
            .ws
            .tab_index_of(pane)
            .and_then(|i| self.ws.tabs.get(i))
            .map(|t| t.id);
        let shown_before = self.shown_tab();
        if self.ws.move_pane_to_tab(pane, tab_id) {
            if self.tmux_gateways.contains_key(&pane)
                && let Some(from) = from_tab_id
            {
                crate::ui::tmux_rows::rekey_last(&mut self.tmux_last_window, from, tab_id);
            }
            self.on_shown_tab_changed(shown_before, window, cx);
            self.finish_pane_move(window, cx);
        }
        cx.notify();
    }

    pub(super) fn drop_pane_on_new_tab(
        &mut self,
        pane: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pane_drag_hover = None;
        self.float_drag = None;
        self.snap_preview = None;
        if self.focus_state(window, cx).blocks_content()
            || !self.modals.is_empty()
            || self.tmux_refuses_move(&[pane], &[])
        {
            cx.notify();
            return;
        }
        let title = self
            .ws
            .pane(pane)
            .map(|p| p.title.clone())
            .unwrap_or_else(|| "Shell".into());
        let from_tab_id = self
            .ws
            .tab_index_of(pane)
            .and_then(|i| self.ws.tabs.get(i))
            .map(|t| t.id);
        let id = panes::alloc_tab_id();
        let shown_before = self.shown_tab();
        if self.ws.detach_pane_to_new_tab(pane, id, title).is_some() {
            if self.tmux_gateways.contains_key(&pane)
                && let Some(from) = from_tab_id
            {
                crate::ui::tmux_rows::rekey_last(&mut self.tmux_last_window, from, id);
            }
            self.on_shown_tab_changed(shown_before, window, cx);
            self.finish_pane_move(window, cx);
        }
        cx.notify();
    }

    fn drop_pane_on_pane(&mut self, pane: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(PaneDragHover::Pane { src, dst, zone, .. }) = self.pane_drag_hover.take() else {
            cx.notify();
            return;
        };
        if self.focus_state(window, cx).blocks_content()
            || !self.modals.is_empty()
            || self.tmux_refuses_move(&[src, dst], &[])
        {
            cx.notify();
            return;
        }
        if src != pane {
            cx.notify();
            return;
        }
        match zone {
            PaneDropZone::Center => {
                if self.ws.swap_panes(src, dst) {
                    self.finish_pane_move(window, cx);
                }
            }
            PaneDropZone::Side(dir) => {
                let area = self.tile_box(window);
                let heads = self.dock_headers(cx);
                let header = |p: PaneId| heads.get(&p).copied().unwrap_or(0.0);
                match self
                    .ws
                    .move_pane_to_split_checked(src, dst, dir, area, &header)
                {
                    PaneMoveResult::Done => self.finish_pane_move(window, cx),
                    PaneMoveResult::NoRoom => self.toast(
                        ToastLevel::Info,
                        "There is not enough room to move this pane here.".into(),
                        cx,
                    ),
                    PaneMoveResult::SamePane | PaneMoveResult::Gone => {}
                }
            }
        }
        cx.notify();
    }

    /// The strip a pane gets above it once its tab is split, for every pane: what a dock or pane
    /// split must leave room for (`ui/mark_bar.rs`).
    pub(super) fn dock_headers(&self, _cx: &gpui::App) -> std::collections::HashMap<PaneId, f32> {
        self.ws
            .panes()
            .map(|(id, _)| (id, crate::ui::mark_bar::header_height(true)))
            .collect()
    }

    /// Header heights that each pane of `tab_id` will need once docked into a multi-pane split.
    pub(crate) fn tab_dock_headers(
        &self,
        tab_id: u64,
        _cx: &gpui::App,
    ) -> std::collections::HashMap<PaneId, f32> {
        let Some(idx) = self.ws.tab_index_by_id(tab_id) else {
            return std::collections::HashMap::new();
        };
        self.ws.tabs[idx]
            .all_panes()
            .into_iter()
            .map(|id| (id, crate::ui::mark_bar::header_height(true)))
            .collect()
    }

    /// True if tab `tab_id` contains at least one pane registered in `self.tmux_gateways`.
    pub(super) fn tab_has_tmux_gateway(&self, tab_id: u64) -> bool {
        self.ws
            .tab_index_by_id(tab_id)
            .and_then(|i| self.ws.tabs.get(i))
            .is_some_and(|t| {
                t.all_panes()
                    .iter()
                    .any(|p| self.tmux_gateways.contains_key(p))
            })
    }

    /// True when merging `src_tab` into `dst_tab` would put two tmux gateways in one tab.
    fn merge_has_two_tmux_gateways(&self, src_tab: u64, dst_tab: u64) -> bool {
        src_tab != dst_tab
            && self.tab_has_tmux_gateway(src_tab)
            && self.tab_has_tmux_gateway(dst_tab)
    }

    /// The tab the shown tab `shown` goes beside when it is dragged over its own terminal area,
    /// or put beside another tab from its menu without a choice: the tab shown before it, else
    /// its neighbour on the main row (right, then left). None for the only tab.
    pub(super) fn drag_partner_tab(&self, tab: u64) -> Option<u64> {
        if self.split_refusal(tab).is_some() {
            return None;
        }
        pick_partner(
            &self.main_row_tab_ids(),
            self.ws.tabs.get(self.ws.active).map(|t| t.id),
            self.shown_tabs_seen,
            tab,
            |id| self.split_target_refusal(tab, id).is_none(),
        )
    }

    /// Why the tab `tab_id` may not be put into another tab's split (inside this window): the one
    /// rule the drag, the menu, the palette and the drop share. A tab hosting a tmux gateway may
    /// (its tmux windows stay where they are); a tmux window may not. A move to another window is
    /// decided by [`Root::tab_move_refusal`] instead.
    pub(super) fn split_refusal(&self, tab_id: u64) -> Option<SplitRefusal> {
        let panes = self
            .ws
            .tab_index_by_id(tab_id)
            .and_then(|i| self.ws.tabs.get(i))
            .map(|t| t.all_panes())
            .unwrap_or_default();
        crate::tab_move::split_refusal(self.tmux_refuses_move(&panes, &[tab_id]))
    }

    /// Why tab `src` cannot be put beside the tab `id`: as [`Root::split_refusal`], it needs
    /// tiled panes to go beside, and two tmux gateways cannot share one tab.
    pub(super) fn split_target_refusal(&self, src: u64, id: u64) -> Option<SplitRefusal> {
        let tab = self
            .ws
            .tab_index_by_id(id)
            .and_then(|i| self.ws.tabs.get(i))
            .map(|t| {
                (
                    self.tmux_refuses_move(&t.all_panes(), &[id])
                        || self.merge_has_two_tmux_gateways(src, id),
                    t.layout.is_some(),
                )
            });
        crate::tab_move::split_target_refusal_of(tab)
    }

    /// Why tab `tab_id` may not be docked on a side of `pane` (a tmux pane is no place for a
    /// split either, and two tmux gateways cannot share one tab).
    pub(super) fn dock_refusal_of(&self, tab_id: u64, pane: PaneId) -> Option<SplitRefusal> {
        let two_gateways = self
            .ws
            .tab_index_of(pane)
            .and_then(|i| self.ws.tabs.get(i))
            .is_some_and(|t| self.merge_has_two_tmux_gateways(tab_id, t.id));
        self.split_refusal(tab_id).or_else(|| {
            crate::tab_move::split_refusal(self.tmux_refuses_move(&[pane], &[]) || two_gateways)
        })
    }

    /// The tabs the tab `tab_id` can go beside, computed once for the menu entry and the list
    /// (`split_candidates`), with the tab's own refusal.
    pub(super) fn split_choices(&self, tab_id: u64) -> (Option<SplitRefusal>, Vec<SplitCandidate>) {
        let main: Vec<(u64, String)> = self
            .main_row_tab_ids()
            .into_iter()
            .filter_map(|id| {
                let t = self.ws.tabs.get(self.ws.tab_index_by_id(id)?)?;
                Some((id, t.title.clone()))
            })
            .collect();
        let cands = split_candidates(
            &main,
            tab_id,
            self.ws.tabs.get(self.ws.active).map(|t| t.id),
            self.shown_tabs_seen,
            |id| self.split_target_refusal(tab_id, id),
        );
        (self.split_refusal(tab_id), cands)
    }

    /// [`Root::drag_partner_tab`] laid out in the tiles' box `boxed`, for the dock overlay.
    pub(super) fn drag_partner(&self, shown: u64, boxed: Rect) -> Option<tab_drag::DockPartner> {
        let id = self.drag_partner_tab(shown)?;
        let t = self.ws.tabs.get(self.ws.tab_index_by_id(id)?)?;
        let panes = t.layout.as_ref()?.rects(boxed);
        Some(tab_drag::DockPartner {
            title: t.title.clone(),
            panes,
        })
    }

    /// What the overlay shows for docking the dragged tab on that side of `pane`: allowed, or a
    /// refused side with its reason (a rule, or not enough room).
    fn dock_cue(
        &self,
        drag: &TabDrag,
        pane: PaneId,
        dir: Dir,
        window: &Window,
        cx: &gpui::App,
    ) -> tab_drag::DockCue {
        use tab_drag::DockCue;
        let same_window = drag.source_window == window.window_handle().window_id();
        // The target pane is checked in every case; the dragged tab's own rule is this window's
        // when it comes from here (a tab from another window is checked by its own window).
        let refusal = if same_window {
            self.dock_refusal_of(drag.tab_id, pane)
        } else {
            crate::tab_move::split_refusal(self.tmux_refuses_move(&[pane], &[]))
        };
        if let Some(why) = refusal {
            return DockCue::Refused(why.reason());
        }
        let fits = if same_window {
            let heads = self.dock_headers(cx);
            let header = |p: PaneId| heads.get(&p).copied().unwrap_or(0.0);
            self.ws
                .dock_refusal(drag.tab_id, pane, dir, self.tile_box(window), &header)
                .is_none()
        } else {
            let Some((src_layout, src_headers)) =
                crate::window_hub::tab_layout_and_headers_in_window(
                    drag.source_window,
                    drag.tab_id,
                    cx,
                )
            else {
                // Its window refuses to let it go (`tab_move_refusal`, a dialog, a closing window).
                return DockCue::Refused("it cannot leave its window");
            };
            self.can_accept_transferred_tab(
                &src_layout,
                &src_headers,
                Some((pane, dir)),
                window,
                cx,
            )
        };
        if fits {
            DockCue::Allowed
        } else {
            DockCue::NoRoom
        }
    }

    /// Move all panes of the tab `id` into the tab holding `pane` as a split on its `dir` side (the
    /// shown tab, or, when `id` is the shown tab, the tab it goes beside, which is then shown).
    /// A zoomed target is unzoomed (by the move); with no room nothing changes and a toast says
    /// so. Sessions are not touched: only the layout moves, then every pane gets its new size.
    pub(super) fn dock_tab_onto(
        &mut self,
        id: u64,
        pane: PaneId,
        dir: Dir,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let shown_before = self.shown_tab();
        self.dock_tab_onto_from(shown_before, id, pane, dir, window, cx)
    }

    /// [`Root::dock_tab_onto`] for a tab that was just inserted (`adopt_detached_tab`):
    /// `shown_before` is the tab shown before the insert, not the inserted one.
    pub(super) fn dock_tab_onto_from(
        &mut self,
        shown_before: Option<ShownTab>,
        id: u64,
        pane: PaneId,
        dir: Dir,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.dock_refusal_of(id, pane).is_some() {
            return false;
        }
        let area = self.tile_box(window);
        let heads = self.dock_headers(cx);
        let header = |p: PaneId| heads.get(&p).copied().unwrap_or(0.0);
        let docked = match self.ws.dock_tab(id, pane, dir, area, &header) {
            Docked::Done { .. } => {
                // A gateway tab that went into another tab: that tab is the session's gateway
                // tab now, and the window shown last for it goes along (before the hook, which
                // forgets what belongs to a tab that is gone).
                if let Some(to) = self.ws.tab_index_of(pane).map(|i| self.ws.tabs[i].id) {
                    crate::ui::tmux_rows::rekey_last(&mut self.tmux_last_window, id, to);
                }
                // When the shown tab went into another tab, that one is shown now: a tab change
                // like `select`'s.
                self.on_shown_tab_changed(shown_before, window, cx);
                self.intent = Some(Intent::ActivePane);
                self.sync_pane_visibility(cx);
                self.broadcast_reconcile(true, cx);
                self.apply_sizes(window, cx);
                // The moved panes may come from a tab with another look (profile picture, effect,
                // theme): the window and every pane follow the panes it has now, as on a tab switch.
                self.apply_to_panes(window, cx);
                self.refresh_titles(window, cx);
                self.schedule_session_save(cx);
                true
            }
            Docked::NoRoom => {
                self.toast(
                    ToastLevel::Info,
                    "There is not enough room to dock this tab here.".into(),
                    cx,
                );
                false
            }
            Docked::SameTab | Docked::Gone => false,
        };
        cx.notify();
        docked
    }

    /// Move the tab at `from` to index `to`. The shown tab stays the same tab and the keyboard
    /// stays in its pane.
    pub(super) fn move_tab_to(
        &mut self,
        from: usize,
        to: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.ws.move_tab(from, to) {
            self.intent = Some(Intent::ActivePane);
            self.refresh_titles(window, cx);
            self.schedule_session_save(cx);
            cx.notify();
        }
    }

    /// Ask for a new name for the tab at `idx` (a modal prompt with the field filled with what the
    /// tab shows now). An empty answer gives the tab its automatic label back. The tab is found
    /// again by id when the answer comes: it may have moved or closed meanwhile.
    pub(super) fn rename_tab_prompt(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.ws.tabs.get(idx) else {
            return;
        };
        // A tmux window's tab and a session's entry are renamed on the tmux server.
        if let Some(target) = self.tmux_rename_target(tab.id) {
            self.tmux_rename_prompt(target, window, cx);
            return;
        }
        // Only a name the person gave is put in the field: the automatic label is not a name.
        let (tab_id, initial) = (tab.id, tab.name.clone().unwrap_or_default());
        let this = cx.entity();
        let spec = app::PromptSpec {
            title: "Rename tab".into(),
            label: "Tab name (leave empty for the automatic name)".into(),
            initial,
            allow_empty: true,
            shown: None,
            confirm_label: "Rename".into(),
            then: Rc::new(move |name, window, cx| {
                this.update(cx, |r, cx| r.set_tab_name(tab_id, &name, window, cx))
            }),
        };
        self.open_dialog(DialogKind::Prompt(spec), window, cx);
    }

    /// The name the user gave the tab that holds `pane`, if any.
    pub(super) fn tab_name_of_pane(&self, pane: PaneId) -> Option<String> {
        let i = self.ws.tab_index_of(pane)?;
        self.ws.tabs.get(i).and_then(|t| t.name.clone())
    }

    /// Name the tab that holds `pane` (a Reconnect tab's name moves to the tab that replaces it,
    /// and an update restart brings names back). No-op when the pane is gone.
    pub(super) fn name_tab_of_pane(
        &mut self,
        pane: PaneId,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(i) = self.ws.tab_index_of(pane) {
            let id = self.ws.tabs[i].id;
            self.set_tab_name(id, name, window, cx);
        }
    }

    /// Give the tab `tab_id` the name `answer`. An empty answer, or one equal to the tab's
    /// automatic label (or a "…" cut of it), restores the automatic label (`name_to_store`).
    pub(super) fn set_tab_name(
        &mut self,
        tab_id: u64,
        answer: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let auto = self.ws.auto_label(tab_id).unwrap_or_default();
        let name = crate::tab_label::name_to_store(answer, &auto);
        if self.ws.set_tab_name(tab_id, name) {
            self.refresh_titles(window, cx);
            self.schedule_session_save(cx);
            cx.notify();
        }
    }

    /// The action: move the shown tab one place; the ends stop.
    pub(super) fn move_active_tab(
        &mut self,
        right: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A session is one entry of the row: with one of its windows shown the entry moves, and
        // a hidden tab is never the one that is moved.
        let rows = self.tmux_rows();
        let Some(from) = rows.active_main.map(|m| rows.main[m].tab_index) else {
            return;
        };
        if let Some(to) = crate::ui::tmux_rows::move_target(&rows, from, right) {
            self.move_tab_to(from, to, window, cx);
        }
    }

    /// Why tab `tab_id` cannot be copied (duplicated or saved as a layout), if it cannot: the one
    /// rule ([`tmux_window_copy_refusal`]) the menu, the actions and the capture all ask.
    /// [`Self::tab_copy_refusal`] for the active tab: what the "+" menu and the sidebar ask.
    pub(super) fn active_tab_copy_refusal(&self, copy: TabCopy) -> Option<&'static str> {
        let id = self.ws.tabs.get(self.ws.active)?.id;
        self.tab_copy_refusal(id, copy)
    }

    pub(super) fn tab_copy_refusal(&self, tab_id: u64, copy: TabCopy) -> Option<&'static str> {
        tmux_window_copy_refusal(self.is_tmux_tab(tab_id), copy)
    }

    pub(super) fn tab_menu_caps(&self, idx: usize, cx: &gpui::App) -> (bool, bool) {
        let Some(t) = self.ws.tabs.get(idx) else {
            return (false, false);
        };
        let Some(ps) = self.ws.pane(t.active) else {
            return (false, false);
        };
        let can_reconnect = matches!(ps.view, Pane::Ssh(_) | Pane::Stream(_));
        let can_duplicate = self.tab_copy_refusal(t.id, TabCopy::Duplicate).is_none()
            && match &ps.view {
                Pane::Local(_) => true,
                Pane::Ssh(v) if v.read(cx).is_files_pane() => {
                    !ps.private && !ps.is_edited(cx) && ps.live_bookmark_id(cx).is_some()
                }
                Pane::Ssh(_) | Pane::Stream(_) => {
                    !ps.private
                        && !ps.is_edited(cx)
                        && (ps.live_bookmark_id(cx).is_some() || ps.quick_text.is_some())
                }
                Pane::RemoteDesktop(_) | Pane::Notice(_) | Pane::CastReplay(_) => false,
            };
        (can_reconnect, can_duplicate)
    }

    fn show_tab_popup(
        &mut self,
        kind: TabMenuKind,
        items: Vec<MenuItem>,
        at: Point<gpui::Pixels>,
        // The parent row's name when this is one of its lists: a back row, Escape and Left return.
        parent: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if items.is_empty() {
            return;
        }
        let stale = match kind {
            TabMenuKind::Tab(tab_id) => MenuStaleRule::TabPresent(tab_id),
            TabMenuKind::Picker => MenuStaleRule::AnyTabPresent,
        };
        self.show_context_menu(
            ContextMenuSpec::new(
                MenuKind::Tab,
                stale,
                MenuFocusPolicy::RestoreActivePane,
                at,
                items,
            )
            .with_parent(parent),
            window,
            cx,
            move |this, id, _, window, cx| {
                this.tab_popup_chosen(id, kind, at, window, cx);
            },
        );
    }

    pub(super) fn show_tab_group_popup(
        &mut self,
        tab_id: u64,
        items: Vec<MenuItem>,
        at: Point<gpui::Pixels>,
        parent: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_tab_popup(TabMenuKind::Tab(tab_id), items, at, parent, window, cx);
    }

    pub(super) fn open_tab_menu(
        &mut self,
        tab_id: u64,
        at: Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.focus_state(window, cx).blocks_content() {
            return;
        }
        let Some(idx) = self.ws.tab_index_by_id(tab_id) else {
            return;
        };
        let rename = self.tmux_rename_target(tab_id);
        // A tmux window (its item in the session's second row): what makes sense for the window.
        if let Some(TmuxRename::Window { .. }) = rename {
            self.show_tab_popup(
                TabMenuKind::Tab(tab_id),
                tmux_window_menu_items(),
                at,
                None,
                window,
                cx,
            );
            return;
        }
        let other_windows =
            crate::window_hub::other_windows(window.window_handle().window_id(), cx).len();
        let (can_reconnect, can_duplicate) = self.tab_menu_caps(idx, cx);
        let rows = self.tmux_rows();
        let (place, entries) = menu_geometry(&rows, idx, self.ws.tabs.len());
        let pinned = self.ws.tabs[idx].pinned;
        let ids: Vec<u64> = self.ws.tabs.iter().map(|t| t.id).collect();
        let pinned_ids: Vec<u64> = self
            .ws
            .tabs
            .iter()
            .filter(|t| t.pinned)
            .map(|t| t.id)
            .collect();
        let can_close_others =
            !batch_close_targets_unpinned("close_others", &rows, &ids, &pinned_ids, tab_id)
                .is_empty();
        let can_close_right =
            !batch_close_targets_unpinned("close_right", &rows, &ids, &pinned_ids, tab_id)
                .is_empty();
        let can_close_more = can_close_others || can_close_right || !self.closed_tabs.is_empty();
        let mut items = menu_items(
            place,
            entries,
            other_windows,
            can_reconnect,
            can_duplicate,
            pinned,
            can_close_more,
            &self.keymap,
        );
        let (split_source, split_cands) = self.split_choices(tab_id);
        apply_split_hint(&mut items, split_menu_hint(split_source, &split_cands));
        if self.tab_offers_tmux_entry(idx, cx)
            && let Some(at) = items.iter().position(|i| i.id == "save_layout")
        {
            let item = MenuItem::new("open_tmux_session", "Open tmux session as tabs");
            let item = if self
                .ws
                .tabs
                .get(idx)
                .is_some_and(|t| self.is_mosh_pane(t.active, cx))
            {
                MenuItem::new(
                    "open_tmux_session",
                    "Open tmux session as tabs (not in a Mosh session)",
                )
                .disabled()
            } else {
                item
            };
            items.insert(at, item);
        }
        if matches!(
            rename,
            Some(TmuxRename::Session { .. } | TmuxRename::SessionUnnamed)
        ) && let Some(item) = items.iter_mut().find(|i| i.id == "rename")
        {
            item.label = "Rename tmux session...".into();
        }
        self.show_tab_popup(TabMenuKind::Tab(tab_id), items, at, None, window, cx);
    }

    /// Is `pane` in the tab `tab_id` (both known)?
    fn pane_in_tab(&self, pane: PaneId, tab_id: u64) -> bool {
        matches!(
            (self.ws.tab_index_of(pane), self.ws.tab_index_by_id(tab_id)),
            (Some(a), Some(b)) if a == b
        )
    }

    /// "Split right with tab...": the tabs `tab_id` can go beside. With one other tab it goes
    /// there at once; with several, a list of them (the one shown before first) asks which.
    pub(super) fn open_split_with_menu(
        &mut self,
        tab_id: u64,
        at: Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (source, cands) = self.split_choices(tab_id);
        if let Some(why) = source {
            self.toast(ToastLevel::Info, why.message(), cx);
            return;
        }
        let usable: Vec<u64> = cands
            .iter()
            .filter(|c| c.refusal.is_none())
            .map(|c| c.id)
            .collect();
        match usable.as_slice() {
            [] => self.toast(
                ToastLevel::Info,
                "There is no other tab to split with.".into(),
                cx,
            ),
            // The only other tab goes at once; with tabs that cannot take it the list says why.
            [only] if cands.len() == 1 => self.split_tab_beside(tab_id, *only, window, cx),
            _ => {
                // Each tab with its place on the strip (1 = leftmost), so two tabs with the same
                // name can be told apart.
                self.show_tab_popup(
                    TabMenuKind::Tab(tab_id),
                    split_with_items(&cands),
                    at,
                    Some("Split right with tab"),
                    window,
                    cx,
                );
            }
        }
    }

    /// Put the tab `tab_id` on the right of the tab `dst` (beside its active pane) and show `dst`:
    /// the menu and palette way to what dragging a tab into the right half of the window does.
    pub(super) fn split_tab_beside(
        &mut self,
        tab_id: u64,
        dst: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if tab_id == dst {
            return;
        }
        if let Some(why) = self
            .split_refusal(tab_id)
            .or(self.split_target_refusal(tab_id, dst))
        {
            self.toast(ToastLevel::Info, why.message(), cx);
            return;
        }
        // Beside the tab's active pane when it is tiled, else its last tiled one (a floating
        // pane is not in the layout a tab docks into).
        let Some(pane) = self
            .ws
            .tab_index_by_id(dst)
            .and_then(|i| self.ws.tabs.get(i))
            .and_then(|t| {
                let l = t.layout.as_ref()?;
                Some(if l.contains(t.active) {
                    t.active
                } else {
                    l.last_leaf()
                })
            })
        else {
            return;
        };
        if self.dock_tab_onto(tab_id, pane, Dir::Right, window, cx)
            && let Some(i) = self.ws.tab_index_by_id(dst)
            && i != self.ws.active
        {
            self.select(i, window, cx);
        }
    }

    fn open_move_to_window_menu(
        &mut self,
        tab_id: u64,
        at: Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let others = crate::window_hub::other_windows(window.window_handle().window_id(), cx);
        if others.is_empty() {
            self.toast(
                ToastLevel::Info,
                "There are no other open windows to move this tab to.".into(),
                cx,
            );
            return;
        }
        let items: Vec<MenuItem> = others
            .iter()
            .map(|w| {
                MenuItem::new(
                    format!("win:{}", w.id.as_u64()),
                    crate::window_hub::format_window_label(w),
                )
            })
            .collect();
        self.show_tab_popup(
            TabMenuKind::Tab(tab_id),
            items,
            at,
            Some("Move tab to window"),
            window,
            cx,
        );
    }

    pub(super) fn open_tab_picker(
        &mut self,
        at: Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.focus_state(window, cx).blocks_content() || self.ws.tabs.is_empty() {
            return;
        }
        // The main row's entries only: the list the button counts and the strip draws.
        let (specs, active, numbers) = self.picker_list(cx);
        let items = crate::ui::tabs::tab_picker_items_numbered(&specs, active, &numbers);
        self.show_tab_popup(TabMenuKind::Picker, items, at, None, window, cx);
    }

    fn tab_popup_chosen(
        &mut self,
        id: &str,
        kind: TabMenuKind,
        at: Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match kind {
            TabMenuKind::Picker => {
                if let Some(tab_id) = id
                    .strip_prefix("pick_tab:")
                    .and_then(|s| s.parse::<u64>().ok())
                    && self.ws.tab_index_by_id(tab_id).is_some()
                {
                    self.select_main_entry(tab_id, window, cx);
                    self.tab_reveal = TAB_REVEAL_FRAMES;
                }
            }
            TabMenuKind::Tab(tab_id) => self.tab_menu_chosen(id, tab_id, at, window, cx),
        }
    }

    fn tab_menu_chosen(
        &mut self,
        id: &str,
        tab_id: u64,
        at: Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.focus_state(window, cx).blocks_content() || !self.modals.is_empty() {
            return;
        }
        let Some(idx) = self.ws.tab_index_by_id(tab_id) else {
            return;
        };
        if id == crate::ui::menu::BACK_ID {
            self.open_tab_menu(tab_id, at, window, cx);
            return;
        }
        match id {
            "move_left" | "move_right" => {
                if let Some(to) =
                    crate::ui::tmux_rows::move_target(&self.tmux_rows(), idx, id == "move_right")
                {
                    self.move_tab_to(idx, to, window, cx);
                }
            }
            "move_new_window" => self.tear_off_tab_by_id(tab_id, window, cx),
            "move_menu" => {
                let other_windows =
                    crate::window_hub::other_windows(window.window_handle().window_id(), cx).len();
                let (place, entries) = menu_geometry(&self.tmux_rows(), idx, self.ws.tabs.len());
                let items = move_items(place, entries, other_windows, &self.keymap);
                self.show_tab_popup(
                    TabMenuKind::Tab(tab_id),
                    items,
                    at,
                    Some("Move tab"),
                    window,
                    cx,
                )
            }
            "move_to_window" => self.open_move_to_window_menu(tab_id, at, window, cx),
            "split_with_tab" => self.open_split_with_menu(tab_id, at, window, cx),
            "arrange_panes" => self.show_tab_popup(
                TabMenuKind::Tab(tab_id),
                arrange_items(),
                at,
                Some("Arrange panes"),
                window,
                cx,
            ),
            "arrange_columns" => self.arrange_tab(idx, ArrangeMode::EvenColumns, window, cx),
            "arrange_rows" => self.arrange_tab(idx, ArrangeMode::EvenRows, window, cx),
            "arrange_grid" => self.arrange_tab(idx, ArrangeMode::Grid, window, cx),
            "arrange_main_stack" => self.arrange_tab(idx, ArrangeMode::MainStack, window, cx),
            "arrange_cascade" => self.arrange_tab(idx, ArrangeMode::Cascade, window, cx),
            "arrange_tile" => self.arrange_tab(idx, ArrangeMode::Tile, window, cx),
            "rotate_split" => self.rotate_tab_split(idx, window, cx),
            "equalize_splits" => self.equalize_tab_splits(idx, window, cx),
            "toggle_pin" => self.toggle_pin_tab(tab_id, window, cx),
            "tab_group" => self.open_tab_group_menu(tab_id, at, Some("Tab group"), window, cx),
            "group_new" => self.prompt_new_tab_group(tab_id, window, cx),
            "group_remove" => self.assign_tab_to_group(tab_id, None, cx),
            "group_rename" => {
                if let Some(gid) = self.ws.tabs.get(idx).and_then(|t| t.group_id) {
                    self.prompt_rename_tab_group(gid, window, cx);
                }
            }
            "group_recolor" => {
                if let Some(gid) = self.ws.tabs.get(idx).and_then(|t| t.group_id) {
                    self.cycle_tab_group_color(gid, cx);
                }
            }
            "group_collapse" => {
                if let Some(gid) = self.ws.tabs.get(idx).and_then(|t| t.group_id) {
                    self.toggle_tab_group_collapsed(gid, cx);
                }
            }
            "close_more" => {
                let rows = self.tmux_rows();
                let ids: Vec<u64> = self.ws.tabs.iter().map(|t| t.id).collect();
                let pinned_ids: Vec<u64> = self
                    .ws
                    .tabs
                    .iter()
                    .filter(|t| t.pinned)
                    .map(|t| t.id)
                    .collect();
                let can_others =
                    !batch_close_targets_unpinned("close_others", &rows, &ids, &pinned_ids, tab_id)
                        .is_empty();
                let can_right =
                    !batch_close_targets_unpinned("close_right", &rows, &ids, &pinned_ids, tab_id)
                        .is_empty();
                let items = close_more_items(
                    can_others,
                    can_right,
                    !self.closed_tabs.is_empty(),
                    &self.keymap,
                );
                self.show_tab_popup(
                    TabMenuKind::Tab(tab_id),
                    items,
                    at,
                    Some("Close & reopen"),
                    window,
                    cx,
                );
            }
            "rename" => self.rename_tab_prompt(idx, window, cx),
            "save_layout" => self.save_tab_as_layout(Some(idx), window, cx),
            "duplicate" => self.duplicate_tab(idx, window, cx),
            "reconnect" => self.reconnect_tab(idx, window, cx),
            "open_tmux_session" => {
                if let Some(pane) = self.ws.tabs.get(idx).map(|t| t.active) {
                    self.open_tmux_session_in(pane, Some(idx), window, cx);
                }
            }
            "close" => self.request_close_tab(idx, window, cx),
            "close_others" => {
                let ids: Vec<u64> = self.ws.tabs.iter().map(|t| t.id).collect();
                let pinned_ids: Vec<u64> = self
                    .ws
                    .tabs
                    .iter()
                    .filter(|t| t.pinned)
                    .map(|t| t.id)
                    .collect();
                let targets =
                    batch_close_targets_unpinned(id, &self.tmux_rows(), &ids, &pinned_ids, tab_id);
                self.request_close_tabs(tab_id, targets, "Close other tabs", window, cx);
            }
            "close_right" => {
                let ids: Vec<u64> = self.ws.tabs.iter().map(|t| t.id).collect();
                let pinned_ids: Vec<u64> = self
                    .ws
                    .tabs
                    .iter()
                    .filter(|t| t.pinned)
                    .map(|t| t.id)
                    .collect();
                let targets =
                    batch_close_targets_unpinned(id, &self.tmux_rows(), &ids, &pinned_ids, tab_id);
                self.request_close_tabs(tab_id, targets, "Close tabs to the right", window, cx);
            }
            "reopen_closed_tab" => self.reopen_closed_tab(window, cx),
            other if other.starts_with("group_assign:") => {
                if let Some(gid) = other
                    .strip_prefix("group_assign:")
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    self.assign_tab_to_group(tab_id, Some(gid), cx);
                }
            }
            other if other.starts_with("beside:") => {
                if let Some(dst) = other
                    .strip_prefix("beside:")
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    self.split_tab_beside(tab_id, dst, window, cx);
                }
            }
            other => {
                if let Some(raw) = other
                    .strip_prefix("win:")
                    .and_then(|s| s.parse::<u64>().ok())
                    && let Some(dest) =
                        crate::window_hub::other_windows(window.window_handle().window_id(), cx)
                            .into_iter()
                            .find(|w| w.id.as_u64() == raw)
                {
                    let src = window.window_handle().window_id();
                    let dest_id = dest.id;
                    cx.defer(move |cx| {
                        crate::window_hub::transfer_tab_to_window(
                            src, tab_id, dest_id, None, None, cx,
                        );
                    });
                }
            }
        }
    }

    /// Re-probe shells in the background when empty or past [`SHELL_REFRESH_TTL`].
    pub(super) fn ensure_shells_fresh(&mut self, cx: &mut Context<Self>) {
        let stale = self.discovered_shells.is_empty()
            || self
                .shells_refreshed_at
                .is_none_or(|t| t.elapsed() >= SHELL_REFRESH_TTL);
        if stale {
            self.refresh_shells(cx);
        }
    }

    /// Discover available shells off the UI thread (once at startup, and on menu/palette open when stale).
    pub(super) fn refresh_shells(&mut self, cx: &mut Context<Self>) {
        if self.shells_discovering {
            return;
        }
        self.shells_discovering = true;
        self.shells_gen = self.shells_gen.wrapping_add(1);
        let generation = self.shells_gen;
        app::bg(
            cx,
            nekoterm_core::shell::discover,
            move |this, profiles, cx| {
                if generation != this.shells_gen {
                    return;
                }
                this.apply_discovered_shells(profiles, cx);
            },
        );
    }

    pub(super) fn apply_discovered_shells(
        &mut self,
        profiles: Vec<nekoterm_core::shell::ShellProfile>,
        cx: &mut Context<Self>,
    ) {
        self.shells_discovering = false;
        self.shells_refreshed_at = Some(std::time::Instant::now());
        self.discovered_shells = profiles.clone();
        if let Some((p, _)) = &self.palette_view {
            p.update(cx, |p, cx| p.set_shells(profiles.clone(), cx));
        }
        let layouts = self.layouts.clone();
        let save_refused = self.active_tab_copy_refusal(TabCopy::SaveLayout).is_some();
        if let Some(ActiveMenu {
            kind: MenuKind::Shell { plan },
            menu,
            ..
        }) = &mut self.active_menu
        {
            let keys = crate::shell_picker::MenuKeys::from_labels(|a| self.keymap.label(a));
            let new_plan = crate::shell_picker::build_menu(&profiles, &keys);
            if *plan != new_plan {
                let mut items = new_plan.items.clone();
                append_layout_items(&mut items, &layouts, save_refused);
                *plan = new_plan;
                menu.update(cx, |m, cx| m.set_items(items, cx));
            }
        }
        cx.notify();
    }

    /// Open the new-tab menu for a click whose press went down at `click` on the "+" painted at
    /// `button` (empty bounds:
    /// not from the button, the menu opens at `click`), never blocking the UI thread. If the menu
    /// is already open, or the click on "+" is the one that just closed it, closes it instead of
    /// re-opening: the same rule as the bookmarks header's "+" (`menu::toggle_click_closed_menu`).
    pub(super) fn open_shell_menu(
        &mut self,
        button: gpui::Bounds<gpui::Pixels>,
        click: Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(
            self.active_menu,
            Some(ActiveMenu {
                kind: MenuKind::Shell { .. },
                ..
            })
        ) {
            self.active_menu = None;
            self.intent = Some(Intent::ActivePane);
            self.sync_focus(window, cx);
            cx.notify();
            return;
        }
        if let Some((when, pos)) = self.shell_menu_dismissed.take()
            && crate::ui::menu::toggle_click_closed_menu(when.elapsed(), pos, click, button)
        {
            return;
        }
        let at = crate::ui::menu::menu_anchor_under(button, click);
        if self.focus_state(window, cx).blocks_content() {
            return;
        }
        self.ensure_shells_fresh(cx);
        let fallback;
        let profiles = if self.discovered_shells.is_empty() {
            fallback = vec![nekoterm_core::shell::default_profile()];
            &fallback[..]
        } else {
            &self.discovered_shells[..]
        };
        let keys = crate::shell_picker::MenuKeys::from_labels(|a| self.keymap.label(a));
        let plan = crate::shell_picker::build_menu(profiles, &keys);
        let mut items = plan.items.clone();
        let save_refused = self.active_tab_copy_refusal(TabCopy::SaveLayout).is_some();
        append_layout_items(&mut items, &self.layouts, save_refused);
        self.show_context_menu(
            ContextMenuSpec::new(
                MenuKind::Shell { plan },
                MenuStaleRule::WindowAndOverlays,
                MenuFocusPolicy::RestoreActivePane,
                at,
                items,
            )
            .with_dismiss_slot(MenuDismissSlot::ShellMenu),
            window,
            cx,
            |this, id, kind, window, cx| {
                if let MenuKind::Shell { plan } = kind {
                    this.shell_menu_chosen(id, &plan, window, cx);
                }
            },
        );
    }

    fn shell_menu_chosen(
        &mut self,
        id: &str,
        plan: &crate::shell_picker::ShellMenuPlan,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match id {
            crate::shell_picker::NEW_TAB_ID => return self.new_local_tab(window, cx),
            crate::shell_picker::QUICK_CONNECT_ID => {
                return self.open_quick_connect(None, window, cx);
            }
            crate::shell_picker::CONTAINERS_ID => {
                return self.run_action(Action::Containers, window, cx);
            }
            crate::shell_picker::DISCOVER_HOSTS_ID => {
                return self.run_action(Action::DiscoverHosts, window, cx);
            }
            crate::shell_picker::OPEN_CAST_REPLAY_ID => {
                return self.run_action(Action::OpenCastReplay, window, cx);
            }
            crate::shell_picker::TOGGLE_VISOR_ID => {
                return self.run_action(Action::ToggleVisor, window, cx);
            }
            _ => {}
        }
        if id == "save_current" {
            self.save_tab_as_layout(None, window, cx);
            return;
        }
        if let Some(layout_id) = id.strip_prefix("layout:") {
            self.open_layout_by_id(layout_id.to_string(), window, cx);
            return;
        }
        if let Some(profile) = crate::shell_picker::chosen_profile(plan, id) {
            self.new_local_tab_with_profile(profile, window, cx);
        }
    }

    pub(super) fn duplicate_tab(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(t) = self.ws.tabs.get(idx) else {
            return;
        };
        if let Some(why) = self.tab_copy_refusal(t.id, TabCopy::Duplicate) {
            self.toast(ToastLevel::Info, why.into(), cx);
            return;
        }
        let Some(ps) = self.ws.pane(t.active) else {
            return;
        };
        let bookmark_id = ps.live_bookmark_id(cx).map(str::to_string);
        let quick_text = ps.quick_text.clone();
        let private = ps.private;
        let edited = ps.is_edited(cx);
        match &ps.view {
            Pane::Local(v) => {
                if let Some(bm) = bookmark_id {
                    self.connect_bookmark(bm, Dest::NewTab, window, cx);
                } else {
                    let start_dir = if crate::shell_ui::new_in_cwd(&self.settings) {
                        v.read(cx).start_dir().map(|d| d.into_path())
                    } else {
                        None
                    };
                    self.new_local_with(
                        None,
                        None,
                        Layers::default(),
                        None,
                        None,
                        start_dir,
                        window,
                        cx,
                    );
                }
            }
            Pane::Ssh(v) if v.read(cx).is_files_pane() => {
                if !private
                    && !edited
                    && let Some(bm) = bookmark_id
                {
                    self.connect_bookmark(bm, Dest::Files(Placement::NewTab), window, cx);
                }
            }
            Pane::Ssh(v) if !private && !edited => {
                if let Some(bm) = bookmark_id {
                    let dest = if v.read(cx).is_plain_override() {
                        Dest::NewTabPlain
                    } else {
                        Dest::NewTab
                    };
                    self.connect_bookmark(bm, dest, window, cx);
                } else if let Some(qt) = quick_text {
                    let kind = v.read(cx).wanted_kind();
                    if let Err(r) = self.connect_quick_text_as(&qt, false, kind, false, window, cx)
                    {
                        self.toast(ToastLevel::Warning, r.message, cx);
                    }
                }
            }
            Pane::Stream(_) if !private && !edited => {
                if let Some(bm) = bookmark_id {
                    self.connect_bookmark(bm, Dest::NewTab, window, cx);
                } else if let Some(qt) = quick_text
                    && let Err(r) = self.connect_quick_text(&qt, false, false, window, cx)
                {
                    self.toast(ToastLevel::Warning, r.message, cx);
                }
            }
            _ => {}
        }
    }

    fn reconnect_tab(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(t) = self.ws.tabs.get(idx) else {
            return;
        };
        self.reconnect_pane(t.active, window, cx);
    }

    pub(super) fn reconnect_pane(
        &mut self,
        pane: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ps) = self.ws.pane(pane) else {
            return;
        };
        if !matches!(
            ps.view,
            Pane::Ssh(_) | Pane::Stream(_) | Pane::RemoteDesktop(_)
        ) {
            return;
        }
        let title = ps.title.clone();
        let (is_files_pane, files_failed_or_ended, term_live) = match &ps.view {
            Pane::Ssh(v) => {
                let s = v.read(cx);
                (
                    s.is_files_pane(),
                    s.is_failed_or_ended(),
                    ps.view.is_live(cx),
                )
            }
            Pane::Stream(_) | Pane::RemoteDesktop(_) => (false, true, ps.view.is_live(cx)),
            Pane::Local(_) | Pane::Notice(_) | Pane::CastReplay(_) => return,
        };
        let transfers = self.transfers_note(&[pane], cx);
        let tmux = self.tmux_detaches_on_close(pane);
        let needs_confirm = pane_needs_reconnect_confirm(
            is_files_pane,
            files_failed_or_ended,
            term_live,
            transfers.is_some(),
        );
        if needs_confirm {
            let live = if is_files_pane {
                !files_failed_or_ended
            } else {
                term_live
            };
            let asked = self.reconnect_connection_facts(pane, cx);
            let (session_only, shared) = (asked.session_only.clone(), asked.shared);
            let can_save = self
                .ws
                .pane(pane)
                .is_some_and(|ps| ps.live_bookmark_id(cx).is_some());
            let question = reconnect_question(&ReconnectFacts {
                title: &title,
                live,
                transfers_note: transfers.as_deref(),
                tmux,
                session_only: &session_only,
                can_save,
                shared,
            })
            .unwrap_or_else(|| ReconnectQuestion {
                message: format!("\"{title}\": Reconnecting ends the current session."),
                offers_separate: false,
            });
            let message = question.message;
            // "Use a separate connection": this one reconnect dials its own transport (the
            // pane's other tabs keep theirs); nothing is left set on the pane afterwards.
            let alt = question.offers_separate.then(|| {
                let this = cx.entity();
                let asked = asked.clone();
                app::ConfirmAlt {
                    label: "Use a separate connection".into(),
                    then: std::rc::Rc::new(move |window, cx| {
                        this.update(cx, |r, cx| {
                            r.answer_reconnect_question(pane, &asked, true, window, cx)
                        })
                    }),
                }
            });
            let this = cx.entity();
            let spec = app::ConfirmSpec {
                title: "Reconnect?".into(),
                message,
                confirm_label: "Reconnect".into(),
                cancel_label: None,
                danger: true,
                starts_on_confirm: transfers.is_none(),
                unattended: false,
                quiet_period: false,
                alt,
                details: Vec::new(),
                require_phrase: None,
                then: std::rc::Rc::new(move |window, cx| {
                    this.update(cx, |r, cx| {
                        r.answer_reconnect_question(pane, &asked, false, window, cx)
                    })
                }),
            };
            self.open_dialog(DialogKind::Confirm(spec), window, cx);
        } else {
            self.connect_pane_again(pane, false, window, cx);
        }
    }

    /// The user answered the Reconnect question. It was worded from the connection's facts when
    /// it opened; if they changed while it was open (another tab joined or left, a forward was
    /// added) nothing is done on the old words: the question opens again with the new ones.
    fn answer_reconnect_question(
        &mut self,
        pane: PaneId,
        asked: &ConnFacts,
        separate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.ws.pane(pane).is_none() {
            return;
        }
        let now = self.reconnect_connection_facts(pane, cx);
        if !facts_still_hold(asked, &now) {
            self.reconnect_pane(pane, window, cx);
        } else if separate {
            self.connect_pane_again_fresh(pane, window, cx);
        } else {
            self.connect_pane_again(pane, false, window, cx);
        }
    }

    /// What the Reconnect question needs to know about the pane's SSH connection: the forwards
    /// that end with it (named as the Port forwards dialog shows them), and who else uses it.
    fn reconnect_connection_facts(&self, pane: PaneId, cx: &gpui::App) -> ConnFacts {
        let Some(ps) = self.ws.pane(pane) else {
            return ConnFacts::default();
        };
        let Pane::Ssh(v) = &ps.view else {
            return ConnFacts::default();
        };
        let view = v.read(cx);
        // The bookmark as it is now (an editor may have changed it since this pane connected).
        let current = ps.live_bookmark_id(cx).and_then(|id| {
            let store = cx.try_global::<Services>()?.store().clone();
            store
                .get_bookmark(id)
                .ok()
                .map(|b| crate::forwards_ui::saved_specs(&b))
        });
        let session_only = view
            .session_only_forwards(current.as_deref())
            .iter()
            .map(crate::forwards_ui::forward_line)
            .collect();
        // One source for "shared": the pool's holder count (the same fact that decides whether
        // the tunnels end with this pane); the roster only supplies the numbers for the words.
        let shared = view.shares_connection().then(|| {
            let me = v.entity_id().as_u64();
            match view.share_conn_id() {
                Some(conn) => SharedWith {
                    tabs: crate::share_chip::tabs_for_view(conn, me, cx)
                        .len()
                        .saturating_sub(1),
                    siblings: crate::share_chip::siblings_for_view(conn, me, cx),
                },
                None => SharedWith::default(),
            }
        });
        ConnFacts {
            session_only,
            shared,
        }
    }
    pub(super) fn request_close_tabs(
        &mut self,
        keep_tab_id: u64,
        tab_ids: Vec<u64>,
        confirm_label: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.ws.tab_index_by_id(keep_tab_id).is_none() {
            return;
        }
        let mut existing = 0usize;
        let mut all_panes = Vec::new();
        let mut places = Vec::new();
        let mut closing = Vec::new();
        for &tid in &tab_ids {
            if tid == keep_tab_id {
                continue;
            }
            let Some(idx) = self.ws.tab_index_by_id(tid) else {
                continue;
            };
            existing += 1;
            all_panes.extend(self.ws.tabs[idx].all_panes());
            places.push(idx);
            closing.push(tid);
        }
        let live = self.live_session_titles(Some(&places), cx);
        let tmux = self.tmux_detached_tabs(&closing);
        if existing == 0 {
            return;
        }
        let transfers = self.transfers_note(&all_panes, cx);
        if (self.settings.confirm_on_close && (!live.is_empty() || tmux > 0)) || transfers.is_some()
        {
            let this = cx.entity();
            let noun = if existing == 1 { "tab" } else { "tabs" };
            let mut message = close_tabs_message(existing, live.len(), tmux);
            if let Some(note) = &transfers {
                message = format!("{message} {note}");
            }
            let spec = app::ConfirmSpec {
                title: format!("Close {existing} {noun}?"),
                message,
                confirm_label: confirm_label.into(),
                cancel_label: None,
                danger: true,
                starts_on_confirm: transfers.is_none(),
                unattended: false,
                quiet_period: false,
                alt: None,
                details: running_detail_lines(&live),
                require_phrase: None,
                then: std::rc::Rc::new(move |window, cx| {
                    this.update(cx, |r, cx| {
                        r.close_tabs_by_id(keep_tab_id, &tab_ids, window, cx)
                    })
                }),
            };
            self.open_dialog(DialogKind::Confirm(spec), window, cx);
        } else {
            self.close_tabs_by_id(keep_tab_id, &tab_ids, window, cx);
        }
    }

    fn close_tabs_by_id(
        &mut self,
        keep_tab_id: u64,
        tab_ids: &[u64],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current: Vec<u64> = self.ws.tabs.iter().map(|t| t.id).collect();
        if !can_batch_close(&current, keep_tab_id, tab_ids) {
            self.toast(
                ToastLevel::Info,
                "That tab closed before confirmation; remaining tabs were kept.".into(),
                cx,
            );
            return;
        }
        // Showing the kept entry is not needed when it is already shown: a tmux session's entry
        // is shown while any of its windows is, and selecting its gateway tab would replace the
        // window with the Overview.
        let kept_is_shown = {
            let rows = self.tmux_rows();
            rows.active_main
                .and_then(|p| rows.main.get(p))
                .and_then(|e| self.ws.tabs.get(e.tab_index))
                .is_some_and(|t| t.id == keep_tab_id)
        };
        if let Some(keep_idx) = self.ws.tab_index_by_id(keep_tab_id)
            && self.ws.active != keep_idx
            && !kept_is_shown
        {
            self.select(keep_idx, window, cx);
        }
        let protected_gateway_tab = self.tmux_gateway_tab_id_for_virtual_tab(keep_tab_id);
        for &tid in tab_ids.iter().rev() {
            if tid != keep_tab_id
                && Some(tid) != protected_gateway_tab
                && let Some(i) = self.ws.tab_index_by_id(tid)
            {
                self.close_tab(i, window, cx);
            }
        }
    }
}

pub(super) fn pane_needs_reconnect_confirm(
    is_files_pane: bool,
    files_failed_or_ended: bool,
    term_live: bool,
    has_transfers: bool,
) -> bool {
    let live = if is_files_pane {
        !files_failed_or_ended
    } else {
        term_live
    };
    reconnect_asks(live) || has_transfers
}

pub(super) fn reconnect_confirm_message(
    title: &str,
    live: bool,
    transfers_note: Option<&str>,
    tmux: bool,
) -> Option<String> {
    if tmux {
        // The same words as the close question: tmux is detached, its session keeps running.
        let base = format!(
            "\"{title}\" has tmux attached. Reconnecting detaches tmux and connects again; its session keeps running on the server."
        );
        return Some(match transfers_note {
            Some(note) => format!("{base} {note}"),
            None => base,
        });
    }
    match (live, transfers_note) {
        (false, None) => None,
        (true, None) => Some(format!(
            "\"{title}\" still has a running session. Reconnecting ends it and starts a new one."
        )),
        (true, Some(note)) => Some(format!(
            "\"{title}\" still has a running session. Reconnecting ends it and starts a new one. {note}"
        )),
        (false, Some(note)) => Some(format!("\"{title}\": {note}")),
    }
}

/// How many other users the connection of a pane has: tabs besides the pane's own, and other
/// panes of its own tab (a split, a Files pane).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SharedWith {
    pub tabs: usize,
    pub siblings: usize,
}

/// The facts about a pane's connection the Reconnect question is worded from, read when it opens
/// and again when it is answered.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ConnFacts {
    pub session_only: Vec<String>,
    pub shared: Option<SharedWith>,
}

/// Whether the question that was asked on `asked` is still true on `now`.
pub(super) fn facts_still_hold(asked: &ConnFacts, now: &ConnFacts) -> bool {
    asked == now
}

/// What the Reconnect question is decided from.
pub(super) struct ReconnectFacts<'a> {
    pub title: &'a str,
    pub live: bool,
    pub transfers_note: Option<&'a str>,
    pub tmux: bool,
    /// Live forwards the bookmark does not list, as shown in the Port forwards dialog (empty
    /// when the connection goes on without this pane).
    pub session_only: &'a [String],
    /// The pane was opened from a bookmark, so a forward can be saved to it.
    pub can_save: bool,
    /// `Some` when other tabs or panes use this pane's SSH connection: Reconnect rejoins it.
    pub shared: Option<SharedWith>,
}

/// The Reconnect question: its words, and whether it has the "Use a separate connection" button.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ReconnectQuestion {
    pub message: String,
    pub offers_separate: bool,
}

/// At most this many forwards are named in the question; the rest are counted.
const FORWARDS_NAMED: usize = 3;

/// The words and buttons of the Reconnect question, or `None` when nothing needs asking. A pane
/// on a shared connection rejoins it (the tunnels stay with that connection, so nothing is named
/// as lost) and may leave it; a pane that is the last user of its connection ends the forwards
/// added in this session only, and the question names them.
pub(super) fn reconnect_question(f: &ReconnectFacts) -> Option<ReconnectQuestion> {
    let mut message = reconnect_confirm_message(f.title, f.live, f.transfers_note, f.tmux)?;
    let shared = f.shared;
    if let Some(s) = shared {
        let mut users = Vec::new();
        if s.tabs > 0 {
            users.push(format!(
                "{} other tab{}",
                s.tabs,
                if s.tabs == 1 { "" } else { "s" }
            ));
        }
        if s.siblings > 0 {
            users.push(format!(
                "{} other pane{} of this tab",
                s.siblings,
                if s.siblings == 1 { "" } else { "s" }
            ));
        }
        let users = if users.is_empty() {
            "other tabs or panes".to_string()
        } else {
            users.join(" and ")
        };
        message.push_str(&format!(
            " It rejoins the SSH connection it shares with {users}, and the port forwards on that connection stay. \"Use a separate connection\" gives this pane a connection of its own, now and for its later reconnects; the others keep the shared one."
        ));
    } else if !f.session_only.is_empty() {
        let shown = f.session_only.iter().take(FORWARDS_NAMED);
        let mut list = shown.cloned().collect::<Vec<_>>().join(", ");
        let more = f.session_only.len().saturating_sub(FORWARDS_NAMED);
        if more > 0 {
            list.push_str(&format!(" and {more} more"));
        }
        message.push_str(&format!(
            " These port forwards were added in this session only and will not come back: {list}."
        ));
        if f.can_save {
            message.push_str(" Save them to the bookmark in Port forwards first to keep them.");
        }
    }
    Some(ReconnectQuestion {
        message,
        offers_separate: shared.is_some(),
    })
}

pub(super) fn can_batch_close(current_tab_ids: &[u64], keep_tab_id: u64, targets: &[u64]) -> bool {
    current_tab_ids.contains(&keep_tab_id) && current_tab_ids.iter().any(|id| !targets.contains(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Audit 3 U9: a tmux session's window is named after the session's entry, as the tab bar
    /// shows it, not after its active tmux window.
    #[test]
    fn the_window_meta_title_is_the_main_row_entry_title() {
        let main = vec!["web".to_string(), "tmux@g".to_string()];
        // The active tab is the tmux window "1 editor"; the entry shown is the session's.
        assert_eq!(window_meta_title(&main, 1), "tmux@g");
        assert_eq!(window_meta_title(&main, 0), "web");
        assert_eq!(window_meta_title(&[], 0), "NekoTerm");
    }

    /// Audit 3 N1: the detail lines of a question are the titles it counts, capped, with the rest
    /// said in one line.
    #[test]
    fn the_detail_lines_list_the_titles_and_say_how_many_more() {
        let t = |n: usize| (1..=n).map(|i| format!("s{i}")).collect::<Vec<_>>();
        let three = running_detail_lines(&t(3));
        assert_eq!(three.len(), 3);
        assert_eq!(three[0].text, "s1");
        let ten = running_detail_lines(&t(10));
        assert_eq!(ten.len(), 9, "8 titles and the rest in one line");
        assert_eq!(ten[7].text, "s8");
        assert_eq!(ten[8].text, "and 2 more");
        assert!(running_detail_lines(&[]).is_empty());
    }

    /// Audit 3 N8: "detached in N tabs" counts tabs; a tab with two gateway panes is one.
    #[test]
    fn the_detach_count_counts_tabs_not_panes() {
        assert_eq!(
            tabs_with_any([vec![true, true], vec![false], vec![true]]),
            2
        );
        assert_eq!(tabs_with_any([vec![false, false]]), 0);
        assert_eq!(tabs_with_any(Vec::<Vec<bool>>::new()), 0);
    }

    /// Audit 3 U10: closing the tab of a tmux window says it ends the tmux window, not "sessions".
    #[test]
    fn a_tmux_window_tab_is_worded_as_a_tmux_window() {
        let m = tab_close_message("1 editor", 3, 3, 0, true);
        assert!(m.contains("tmux window"), "{m}");
        assert!(m.contains("3 panes"), "{m}");
        assert!(!m.contains("sessions are still running"), "{m}");
        let one = tab_close_message("1 editor", 1, 1, 0, true);
        assert!(one.contains("tmux window"), "{one}");
        // Other tabs keep their wording.
        let plain = tab_close_message("web", 3, 2, 0, false);
        assert_eq!(
            plain,
            "\"web\" has 3 panes; 2 sessions are still running. Closing the tab ends them."
        );
    }

    #[test]
    fn closing_a_window_or_quitting_with_tmux_attached_is_said_to_detach_not_end() {
        // After PR 297 the window-close and quit questions still counted an attached tmux
        // gateway among the sessions they end.
        for msg in [window_close_message(0, 1), quit_message(0, 1)] {
            assert!(!msg.contains("ends"), "{msg}");
            assert!(msg.contains("keeps running on the server"), "{msg}");
        }
        let mixed = window_close_message(1, 2);
        assert!(
            mixed.starts_with("One session is still running in this window. Closing it ends it."),
            "{mixed}"
        );
        assert!(
            mixed.contains("their sessions keep running on the server"),
            "{mixed}"
        );
        let mixed = quit_message(2, 1);
        assert!(
            mixed.starts_with("2 sessions are still running. Quitting ends them."),
            "{mixed}"
        );
        assert!(mixed.contains("keeps running on the server"), "{mixed}");
        assert_eq!(window_close_message(0, 0), "");
        assert_eq!(
            quit_message(1, 0),
            "One session is still running. Quitting ends it."
        );
    }

    #[test]
    fn closing_an_attached_tmux_gateway_is_said_to_detach_not_end() {
        // rc.4 on-screen run: "Close tabs to the right" over a session entry said "Closing ends
        // it", but closing the gateway only detaches tmux; the session kept running.
        let gateway_only = close_tabs_message(1, 0, 1);
        assert!(!gateway_only.contains("ends"), "{gateway_only}");
        assert!(
            gateway_only.contains("keeps running on the server"),
            "{gateway_only}"
        );
        let mixed = close_tabs_message(2, 1, 1);
        assert!(mixed.contains("1 session is still running"), "{mixed}");
        assert!(mixed.contains("keeps running on the server"), "{mixed}");
        assert_eq!(
            close_tabs_message(2, 2, 0),
            "Closing 2 tabs; 2 sessions are still running. Closing ends them."
        );
    }

    #[test]
    fn split_with_entries_start_with_the_tabs_place() {
        assert_eq!(split_with_label(2, "PowerShell"), "2  PowerShell");
        assert_eq!(split_with_label(10, "ssh host"), "10  ssh host");
    }

    #[test]
    fn a_move_with_nowhere_to_go_is_disabled() {
        let km = Keymap::from_overrides(&std::collections::BTreeMap::new());
        let enabled = |v: &[MenuItem]| v.iter().map(|i| i.enabled).collect::<Vec<_>>();
        // [move_menu, split_with_tab, arrange_panes, toggle_pin, tab_group, rename, duplicate, reconnect, save_layout, close, close_more]
        assert_eq!(
            enabled(&menu_items(0, 3, 0, true, true, false, true, &km)),
            [true; 11]
        );
        assert_eq!(
            enabled(&menu_items(1, 3, 0, false, true, false, true, &km)),
            [
                true, true, true, true, true, true, true, false, true, true, true
            ]
        );
        assert_eq!(
            enabled(&menu_items(2, 3, 0, true, false, true, true, &km)),
            [
                true, true, true, true, false, true, false, true, true, true, true
            ]
        );
        assert_eq!(
            enabled(&menu_items(0, 1, 0, false, true, false, false, &km)),
            [
                false, false, true, true, true, true, true, false, true, true, false
            ]
        );
        // The list behind "Move tab...": left, right, new window, (another window). With nowhere
        // to go every entry is off, and the row that opens it is off too (above).
        assert_eq!(enabled(&move_items(0, 1, 0, &km)), [false, false, false]);
        assert_eq!(
            enabled(&move_items(0, 1, 1, &km)),
            [false, false, false, true]
        );
        assert!(
            enabled(&menu_items(0, 1, 1, false, true, false, false, &km))[0],
            "another window to move to keeps the row on"
        );
    }

    #[test]
    fn a_tmux_window_is_never_copied() {
        for copy in [TabCopy::Duplicate, TabCopy::SaveLayout] {
            let reason = tmux_window_copy_refusal(true, copy).expect("refused");
            assert!(reason.contains("tmux window"), "{reason}");
            assert_eq!(tmux_window_copy_refusal(false, copy), None);
        }
        assert!(
            tmux_window_copy_refusal(true, TabCopy::Duplicate)
                .expect("refused")
                .contains("New tmux window")
        );
    }

    #[test]
    fn the_plus_menus_save_entry_is_off_on_a_tmux_window_with_the_reason() {
        let mut on = Vec::new();
        append_layout_items(&mut on, &[], false);
        let save = on.iter().find(|i| i.id == "save_current").expect("save");
        assert!(save.enabled);
        assert_eq!(save.label, SAVE_LAYOUT_LABEL);
        let mut off = Vec::new();
        append_layout_items(&mut off, &[], true);
        let save = off.iter().find(|i| i.id == "save_current").expect("save");
        assert!(!save.enabled);
        assert!(
            save.label.contains(TabCopy::SaveLayout.menu_hint()),
            "{}",
            save.label
        );
    }

    #[test]
    fn arrange_is_one_row_that_opens_a_list_of_the_six_layouts() {
        let km = Keymap::from_overrides(&std::collections::BTreeMap::new());
        let items = menu_items(0, 2, 0, true, true, false, true, &km);
        let rows: Vec<&MenuItem> = items
            .iter()
            .filter(|i| i.label.contains("Arrange"))
            .collect();
        assert_eq!(rows.len(), 1, "one Arrange row, not six");
        assert_eq!(rows[0].id, "arrange_panes");
        assert_eq!(rows[0].label, "Arrange panes...");
        let list: Vec<(String, String)> = arrange_items()
            .into_iter()
            .map(|i| (i.id, i.label))
            .collect();
        let want = [
            ("arrange_columns", "Even columns"),
            ("arrange_rows", "Even rows"),
            ("arrange_grid", "Grid"),
            ("arrange_main_stack", "Main + stack"),
            ("arrange_cascade", "Cascade"),
            ("arrange_tile", "Tile all"),
            ("rotate_split", "Rotate split"),
            ("equalize_splits", "Equalize splits"),
        ];
        assert_eq!(
            list,
            want.map(|(a, b)| (a.to_string(), b.to_string())).to_vec()
        );
    }

    #[test]
    fn save_as_layout_is_worded_the_same_in_the_tab_menu_the_plus_menu_and_the_tmux_menu() {
        let km = Keymap::from_overrides(&std::collections::BTreeMap::new());
        let tab = menu_items(0, 2, 0, true, true, false, true, &km);
        let label = |items: &[MenuItem], id: &str| {
            items.iter().find(|i| i.id == id).map(|i| i.label.clone())
        };
        assert_eq!(
            label(&tab, "save_layout").as_deref(),
            Some(SAVE_LAYOUT_LABEL)
        );
        let mut plus = Vec::new();
        append_layout_items(&mut plus, &[], false);
        assert_eq!(
            label(&plus, "save_current").as_deref(),
            Some(SAVE_LAYOUT_LABEL)
        );
        let tmux = tmux_window_menu_items();
        assert!(
            label(&tmux, "save_layout")
                .unwrap_or_default()
                .starts_with(SAVE_LAYOUT_LABEL)
        );
        assert_eq!(SAVE_LAYOUT_LABEL, "Save tab as layout...");
    }

    #[test]
    fn the_tmux_window_menu_shows_copy_items_disabled_with_the_reason() {
        let items = tmux_window_menu_items();
        let by_id = |id: &str| items.iter().find(|i| i.id == id).expect(id).clone();
        for (id, copy) in [
            ("duplicate", TabCopy::Duplicate),
            ("save_layout", TabCopy::SaveLayout),
        ] {
            let item = by_id(id);
            assert!(!item.enabled, "{id}");
            let reason = tmux_window_copy_refusal(true, copy).expect("refused");
            assert!(item.label.contains(copy.menu_hint()), "{}", item.label);
            assert!(reason.contains("tmux window"));
        }
        assert!(by_id("rename").enabled && by_id("close").enabled);
    }

    #[test]
    fn the_longest_tab_menu_shows_every_row_in_a_normal_window() {
        // rc.4: right-clicking a tab cut "Close tab" and the rows under it off at the bottom.
        let km = Keymap::from_overrides(&std::collections::BTreeMap::new());
        let mut items = menu_items(1, 3, 1, true, true, false, true, &km);
        let at = items.iter().position(|i| i.id == "save_layout").unwrap();
        items.insert(
            at,
            MenuItem::new("open_tmux_session", "Open tmux session as tabs"),
        );
        let need = crate::ui::menu::menu_content_height(&items);
        for h in [600.0, 720.0, 1000.0] {
            assert!(
                crate::ui::menu::menu_max_height(gpui::px(h)) >= need,
                "the tab menu ({need:?}) scrolls its last rows out of a {h} px window"
            );
        }
    }

    #[test]
    fn the_menu_lists_all_entries_in_expected_order() {
        let km = Keymap::from_overrides(&std::collections::BTreeMap::new());
        let single_win: Vec<String> = menu_items(0, 2, 0, true, true, false, true, &km)
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(
            single_win,
            [
                "move_menu",
                "split_with_tab",
                "arrange_panes",
                "toggle_pin",
                "tab_group",
                "rename",
                "duplicate",
                "reconnect",
                "save_layout",
                "close",
                "close_more",
            ]
        );

        let multi_win: Vec<String> = menu_items(0, 2, 1, true, true, true, true, &km)
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(
            multi_win,
            [
                "move_menu",
                "split_with_tab",
                "arrange_panes",
                "toggle_pin",
                "tab_group",
                "rename",
                "duplicate",
                "reconnect",
                "save_layout",
                "close",
                "close_more",
            ]
        );

        // Close & reopen submenu holds close_others, close_right, and reopen_closed_tab.
        let close_sub: Vec<String> = close_more_items(true, true, true, &km)
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(
            close_sub,
            ["close_others", "close_right", "reopen_closed_tab"]
        );
    }

    #[test]
    fn close_others_and_close_right_select_expected_tab_ids() {
        let ids = [10, 20, 30, 40];
        assert_eq!(other_tab_ids(&ids, 20), vec![10, 30, 40]);
        assert_eq!(other_tab_ids(&[10], 10), Vec::<u64>::new());
        assert_eq!(right_tab_ids(&ids, 20), vec![30, 40]);
        assert_eq!(right_tab_ids(&ids, 40), Vec::<u64>::new());
        assert_eq!(right_tab_ids(&ids, 99), Vec::<u64>::new());

        // Pinned tabs are always filtered out of batch close targets.
        let rows = crate::ui::tmux_rows::build_rows(&ids, 0, &[]);
        assert_eq!(
            batch_close_targets_unpinned("close_others", &rows, &ids, &[10, 30], 20),
            vec![40]
        );
        assert_eq!(
            batch_close_targets_unpinned("close_right", &rows, &ids, &[30], 20),
            vec![40]
        );
        assert_eq!(
            batch_close_targets_unpinned("close_right", &rows, &ids, &[30, 40], 20),
            Vec::<u64>::new()
        );
    }

    #[test]
    fn partition_drop_move_suppresses_cross_partition_no_op_indicator() {
        // 4 tabs: 0..2 pinned, 2..4 unpinned; all shown.
        let shown = [0, 1, 2, 3];
        // Pinned tab 1 dragged to slot 3 or 4 (unpinned area) clamps back to 1 -> None.
        assert_eq!(partition_drop_move(1, 3, 4, 2, true, &shown), None);
        assert_eq!(partition_drop_move(1, 4, 4, 2, true, &shown), None);
        // Pinned tab 1 dragged before pinned tab 0 -> Some(0).
        assert_eq!(partition_drop_move(1, 0, 4, 2, true, &shown), Some(0));
        // Unpinned tab 2 dragged into pinned area (slot 0 or 1) clamps back to 2 -> None.
        assert_eq!(partition_drop_move(2, 0, 4, 2, false, &shown), None);
        assert_eq!(partition_drop_move(2, 1, 4, 2, false, &shown), None);
        // Unpinned tab 3 dragged to slot 0 clamps to start of unpinned partition (2) -> Some(2).
        assert_eq!(partition_drop_move(3, 0, 4, 2, false, &shown), Some(2));
    }

    #[test]
    fn tab_group_items_always_includes_current_group_past_six() {
        let groups: Vec<crate::ui::panes::TabGroup> = (1..=8)
            .map(|i| crate::ui::panes::TabGroup {
                id: i,
                name: format!("Group {i}"),
                color_index: i as usize,
                collapsed: false,
            })
            .collect();
        let items = tab_group_items(&groups, Some(8));
        assert!(items.len() <= 12, "len={}", items.len());
        assert!(
            items.iter().any(|it| it.id == "group_assign:8"),
            "current group #8 must be visible even when >6 groups exist"
        );
    }

    #[test]
    fn tmux_close_others_and_close_right_leave_out_a_sessions_windows() {
        use crate::tab_activity::Activity;
        use crate::ui::tmux_rows::{Session, WindowItem, build_rows, main_tab_ids};
        let win = |tab_id| WindowItem {
            tab_id,
            label: format!("w{tab_id}"),
            attention: false,
            activity: Activity::None,
        };
        // Tabs: a plain tab, a session's gateway (2) with windows 3 and 4, another plain tab.
        let all = [1, 2, 3, 4, 5];
        let sessions = [Session {
            gateway_tab: 2,
            gateway_pane: crate::ui::panes::PaneId::alloc(),
            title: "main".into(),
            color_index: 0,
            windows: vec![win(3), win(4)],
        }];
        let rows = build_rows(&all, 0, &sessions);
        let shown = main_tab_ids(&rows, &all);
        assert_eq!(shown, vec![1, 2, 5]);
        // From the session's entry: the tabs to its right are just the last plain tab, and the
        // others are the two plain tabs; its own windows are never targets.
        assert_eq!(right_tab_ids(&shown, 2), vec![5]);
        assert_eq!(other_tab_ids(&shown, 2), vec![1, 5]);
        // (Counting every workspace tab would have closed the windows under the kept entry.)
        assert_eq!(right_tab_ids(&all, 2), vec![3, 4, 5]);
    }

    #[test]
    fn tmux_the_menu_of_a_session_entry_counts_and_closes_main_row_tabs_only() {
        use crate::tab_activity::Activity;
        use crate::ui::panes::PaneId;
        use crate::ui::tmux_rows::{Session, WindowItem, build_rows};
        let win = |tab_id| WindowItem {
            tab_id,
            label: format!("w{tab_id}"),
            attention: false,
            activity: Activity::None,
        };
        // Tabs by place: 0 plain, 1 session entry, 2 and 3 its windows, 4 plain.
        let all = [10, 11, 12, 13, 14];
        let sessions = [Session {
            gateway_tab: 11,
            gateway_pane: PaneId::alloc(),
            title: "main".into(),
            color_index: 0,
            windows: vec![win(12), win(13)],
        }];
        let rows = build_rows(&all, 1, &sessions);
        // The entry is place 1 of 3 (not 1 of 5): "Move right" is possible, and the menu built
        // from this geometry enables it and "Move left".
        assert_eq!(menu_geometry(&rows, 1, all.len()), (1, 3));
        assert_eq!(
            menu_geometry(&rows, 4, all.len()),
            (2, 3),
            "the last entry is the last place"
        );
        // The batch entries close what the row shows: never a window of the kept session.
        assert_eq!(
            batch_close_targets("close_others", &rows, &all, 11),
            vec![10, 14]
        );
        assert_eq!(
            batch_close_targets("close_right", &rows, &all, 11),
            vec![14]
        );
        assert_eq!(
            batch_close_targets("close_right", &rows, &all, 14),
            Vec::<u64>::new()
        );
        assert_eq!(
            batch_close_targets("rename", &rows, &all, 11),
            Vec::<u64>::new()
        );
        // The menu items agree: the last entry cannot move right, the session entry can.
        let km = Keymap::from_overrides(&std::collections::BTreeMap::new());
        let enabled = |p: (usize, usize)| {
            let items = move_items(p.0, p.1, 0, &km);
            let on = |id: &str| items.iter().find(|i| i.id == id).map(|i| i.enabled);
            (on("move_left"), on("move_right"))
        };
        assert_eq!(
            enabled(menu_geometry(&rows, 1, 5)),
            (Some(true), Some(true))
        );
        assert_eq!(
            enabled(menu_geometry(&rows, 4, 5)),
            (Some(true), Some(false))
        );
    }
    #[test]
    fn drop_helpers_enforce_zone_and_tab_id() {
        let w1 = WindowId::from(1);
        let w2 = WindowId::from(2);
        let pane = PaneId::alloc();
        let strip = Some(TabDragHover::Strip {
            source_window: w1,
            tab_id: 7,
            slot: 2,
        });
        let dock = Some(TabDragHover::Dock {
            source_window: w1,
            tab_id: 7,
            pane,
            dir: Dir::Right,
            cue: tab_drag::DockCue::Allowed,
        });
        assert_eq!(strip_drop_slot(strip, w1, 7), Some(2));
        assert_eq!(strip_drop_slot(strip, w2, 7), None);
        assert_eq!(strip_drop_slot(strip, w1, 8), None);
        assert_eq!(strip_drop_slot(dock, w1, 7), None);
        assert_eq!(strip_drop_slot(None, w1, 7), None);

        assert_eq!(dock_drop_target(dock, w1, 7), Some((pane, Dir::Right)));
        assert_eq!(dock_drop_target(dock, w2, 7), None);
        assert_eq!(dock_drop_target(dock, w1, 8), None);
        assert_eq!(dock_drop_target(strip, w1, 7), None);
        assert_eq!(dock_drop_target(None, w1, 7), None);
    }

    #[test]
    fn move_items_use_custom_keybindings_and_omit_when_unbound() {
        let mut overrides = std::collections::BTreeMap::new();
        overrides.insert("move_tab_left".to_string(), "ctrl-alt-h".to_string());
        overrides.insert("move_tab_right".to_string(), "ctrl-alt-l".to_string());
        let custom = Keymap::from_overrides(&overrides);
        let items = move_items(1, 3, 0, &custom);
        assert_eq!(items[0].shortcut.as_deref(), Some("Ctrl+Alt+H"));
        assert_eq!(items[1].shortcut.as_deref(), Some("Ctrl+Alt+L"));

        let mut unbound_map = std::collections::BTreeMap::new();
        unbound_map.insert("move_tab_left".to_string(), String::new());
        unbound_map.insert("move_tab_right".to_string(), String::new());
        let unbound = Keymap::from_overrides(&unbound_map);
        let items = move_items(1, 3, 0, &unbound);
        assert_eq!(items[0].shortcut, None);
        assert_eq!(items[1].shortcut, None);
    }

    #[test]
    fn reconnect_confirm_covers_files_panes_and_transfers() {
        assert!(pane_needs_reconnect_confirm(true, false, false, false));
        assert!(pane_needs_reconnect_confirm(true, true, false, true));
        assert!(pane_needs_reconnect_confirm(true, false, false, true));
        assert!(!pane_needs_reconnect_confirm(true, true, false, false));

        let msg_live =
            reconnect_confirm_message("files", true, Some("2 transfers running."), false)
                .expect("live with transfers");
        assert!(msg_live.contains("running session"));
        assert!(msg_live.contains("2 transfers running."));

        let msg_dead_transfers =
            reconnect_confirm_message("files", false, Some("1 transfer running."), false)
                .expect("disconnected with transfers");
        assert!(msg_dead_transfers.contains("1 transfer running."));

        assert_eq!(reconnect_confirm_message("files", false, None, false), None);
    }

    /// U6: reconnecting a tmux session's entry detaches tmux first, and the question says so in
    /// the words of the close question (the session keeps running), not "ends it".
    #[test]
    fn reconnecting_a_tmux_entry_is_worded_like_closing_it() {
        let msg = reconnect_confirm_message("tmux@web", true, None, true).expect("asks");
        assert!(!msg.contains("ends it"), "{msg}");
        assert!(msg.contains("detach"), "{msg}");
        assert!(msg.contains("keeps running on the server"), "{msg}");
        let with_transfers =
            reconnect_confirm_message("tmux@web", true, Some("2 transfers running."), true)
                .expect("asks");
        assert!(
            with_transfers.contains("2 transfers running."),
            "{with_transfers}"
        );
        // Not tmux: the words do not change.
        let plain = reconnect_confirm_message("web", true, None, false).expect("asks");
        assert!(plain.contains("ends it"), "{plain}");
    }

    fn facts(title: &str) -> ReconnectFacts<'_> {
        ReconnectFacts {
            title,
            live: true,
            transfers_note: None,
            tmux: false,
            session_only: &[],
            can_save: true,
            shared: None,
        }
    }

    /// F4: forwards added in the Port forwards dialog (not in the bookmark) end with the
    /// connection; the question names them instead of letting them vanish.
    #[test]
    fn reconnect_question_names_session_only_forwards() {
        let names = vec!["127.0.0.1:8080 -> db:5432".to_string()];
        let q = reconnect_question(&ReconnectFacts {
            session_only: &names,
            ..facts("web")
        })
        .expect("asks");
        assert!(q.message.contains("will not come back"), "{}", q.message);
        assert!(
            q.message.contains("127.0.0.1:8080 -> db:5432"),
            "{}",
            q.message
        );
        assert!(
            q.message.contains("Save them to the bookmark"),
            "{}",
            q.message
        );
        assert!(!q.offers_separate);
        // A quick connect has no bookmark to save to: no advice that cannot be followed.
        let q = reconnect_question(&ReconnectFacts {
            session_only: &names,
            can_save: false,
            ..facts("web")
        })
        .expect("asks");
        assert!(q.message.contains("will not come back"), "{}", q.message);
        assert!(!q.message.contains("Save them"), "{}", q.message);
        // None to lose: the words do not change.
        let plain = reconnect_question(&facts("web")).expect("asks");
        assert!(
            !plain.message.contains("port forwards"),
            "{}",
            plain.message
        );
        // Long lists are cut, with a count.
        let many: Vec<String> = (0..6).map(|i| format!("127.0.0.1:{i} -> h:1")).collect();
        let q = reconnect_question(&ReconnectFacts {
            session_only: &many,
            ..facts("web")
        })
        .expect("asks");
        assert!(q.message.contains("and 3 more"), "{}", q.message);
        assert!(!q.message.contains("127.0.0.1:5 "), "{}", q.message);
    }

    /// F5: on a pane that shares its SSH connection Reconnect rejoins that connection; the
    /// question says so and offers the separate connection. Its tunnels stay with the others.
    #[test]
    fn reconnect_question_on_a_shared_pane_says_it_rejoins() {
        let q = reconnect_question(&ReconnectFacts {
            shared: Some(SharedWith {
                tabs: 2,
                siblings: 0,
            }),
            ..facts("web")
        })
        .expect("asks");
        assert!(q.message.contains("rejoins"), "{}", q.message);
        assert!(q.message.contains("2 other tabs"), "{}", q.message);
        assert!(
            q.message.contains("Use a separate connection"),
            "{}",
            q.message
        );
        assert!(q.offers_separate);
        let q = reconnect_question(&ReconnectFacts {
            shared: Some(SharedWith {
                tabs: 1,
                siblings: 1,
            }),
            ..facts("web")
        })
        .expect("asks");
        assert!(q.message.contains("1 other tab and"), "{}", q.message);
        assert!(q.message.contains("other pane"), "{}", q.message);
        // Not shared: nothing about rejoining, no second button.
        let q = reconnect_question(&facts("web")).expect("asks");
        assert!(!q.message.contains("rejoin"), "{}", q.message);
        assert!(!q.offers_separate);
        // Shared: the tunnels stay on the connection, so nothing is named as lost.
        let names = vec!["x".to_string()];
        let q = reconnect_question(&ReconnectFacts {
            shared: Some(SharedWith {
                tabs: 1,
                siblings: 0,
            }),
            session_only: &names,
            ..facts("web")
        })
        .expect("asks");
        assert!(!q.message.contains("will not come back"), "{}", q.message);
        // A pane that is not live and has nothing running asks nothing.
        assert!(
            reconnect_question(&ReconnectFacts {
                live: false,
                ..facts("web")
            })
            .is_none()
        );
    }

    /// The palette, keybinding and toolbar Reconnect (`Action::Reconnect`) go through the same
    /// builder as the tab menu's (`reconnect_pane`): no second copy of the question.
    #[test]
    fn the_reconnect_action_uses_the_one_question_builder() {
        let src = include_str!("../root.rs");
        let from = src.find("Action::Reconnect => {").expect("arm");
        let to = src[from..]
            .find("Action::ReconnectFresh => {")
            .expect("next arm");
        let arm = &src[from..from + to];
        assert!(arm.contains("self.reconnect_pane("), "{arm}");
        assert!(!arm.contains("Reconnect?"), "{arm}");
        assert!(!arm.contains("ConfirmSpec"), "{arm}");
    }

    /// The question is worded from facts read when it opened; an answer on old words is not acted on.
    #[test]
    fn a_reconnect_answer_on_facts_that_changed_asks_again() {
        let asked = ConnFacts {
            session_only: vec!["a".into()],
            shared: None,
        };
        assert!(facts_still_hold(&asked, &asked.clone()));
        let joined = ConnFacts {
            shared: Some(SharedWith {
                tabs: 1,
                siblings: 0,
            }),
            ..asked.clone()
        };
        assert!(!facts_still_hold(&asked, &joined));
        let more = ConnFacts {
            session_only: vec!["a".into(), "b".into()],
            ..asked.clone()
        };
        assert!(!facts_still_hold(&asked, &more));
    }

    /// Shared by the pool's count, with no tab known to the roster: still says so, without numbers.
    #[test]
    fn a_shared_pane_the_roster_does_not_know_is_still_worded_as_shared() {
        let q = reconnect_question(&ReconnectFacts {
            shared: Some(SharedWith::default()),
            ..facts("web")
        })
        .expect("asks");
        assert!(q.message.contains("other tabs or panes"), "{}", q.message);
        assert!(q.offers_separate);
        assert!(q.message.contains("later reconnects"), "{}", q.message);
    }
    #[test]
    fn batch_close_aborts_if_anchor_gone_or_all_tabs_would_close() {
        assert!(can_batch_close(&[1, 2, 3], 1, &[2, 3]));
        assert!(!can_batch_close(&[2, 3], 1, &[2, 3]));
        assert!(!can_batch_close(&[1, 2], 1, &[1, 2]));
    }

    // ------------------------------------------------ split with tab (audit 4 D1, D2, D5)

    fn strip(n: u64) -> Vec<(u64, String)> {
        (1..=n).map(|i| (i, format!("tab {i}"))).collect()
    }

    fn refused(ids: &'static [u64]) -> impl Fn(u64) -> Option<SplitRefusal> {
        move |id| ids.contains(&id).then_some(SplitRefusal::TmuxWindow)
    }

    #[test]
    fn a_gateway_tab_and_a_plain_tab_are_both_fine_to_split_but_a_tmux_window_is_not() {
        // D1: the one rule, in-window wording; a gateway tab is not a tmux window here.
        assert_eq!(crate::tab_move::split_refusal(false), None);
        assert_eq!(
            crate::tab_move::split_refusal(true),
            Some(SplitRefusal::TmuxWindow)
        );
        assert_eq!(crate::tab_move::split_target_refusal(false, true), None);
        assert_eq!(
            crate::tab_move::split_target_refusal(false, false),
            Some(SplitRefusal::OnlyFloating)
        );
        // R4: a tab closed meanwhile is "gone", not "only floating panes".
        assert_eq!(
            crate::tab_move::split_target_refusal_of(None),
            Some(SplitRefusal::Gone)
        );
        assert_eq!(
            crate::tab_move::split_target_refusal_of(Some((false, false))),
            Some(SplitRefusal::OnlyFloating)
        );
        assert_eq!(
            crate::tab_move::split_target_refusal_of(Some((false, true))),
            None
        );
        for r in [
            SplitRefusal::TmuxWindow,
            SplitRefusal::OnlyFloating,
            SplitRefusal::Gone,
        ] {
            let m = r.message();
            assert!(
                !m.contains("close its") && !m.contains("Detach tmux first"),
                "{m}"
            );
            assert!(!r.reason().is_empty());
        }
    }

    #[test]
    fn a_tab_not_shown_goes_beside_the_shown_tab() {
        // D5: three tabs, C shown then A shown: the list for B starts with A (the shown tab).
        let main = [1, 2, 3];
        let (a, b, c) = (1, 2, 3);
        let seen = (Some(a), Some(c));
        assert_eq!(pick_partner(&main, Some(a), seen, b, |_| true), Some(a));
        // The shown tab goes beside the one shown before it.
        assert_eq!(pick_partner(&main, Some(a), seen, a, |_| true), Some(c));
        // A record that is not about the shown tab (it changed some other way) is not used.
        assert_eq!(
            pick_partner(&main, Some(a), (Some(b), Some(c)), a, |_| true),
            Some(b)
        );
        // A partner that cannot be used is skipped, then the neighbour is taken.
        assert_eq!(pick_partner(&main, Some(a), seen, b, |id| id != a), Some(c));
        assert_eq!(
            pick_partner(&[1], Some(1), (Some(1), None), 1, |_| true),
            None
        );
    }

    #[test]
    fn the_split_list_puts_the_partner_first_and_refused_tabs_last_with_reasons() {
        let cands = split_candidates(&strip(4), 2, Some(4), (Some(4), Some(1)), refused(&[3]));
        let ids: Vec<u64> = cands.iter().map(|c| c.id).collect();
        assert_eq!(ids, vec![4, 1, 3]);
        assert_eq!(cands[2].refusal, Some(SplitRefusal::TmuxWindow));
        assert_eq!(cands[0].place, 4);
    }

    #[test]
    fn split_with_list_shows_ineligible_tabs_disabled() {
        // D2: tabs that cannot take the split used to be left out without a word.
        let mut main = strip(4);
        main[2].1 = "tmux main".into();
        let cands = split_candidates(&main, 1, Some(1), (Some(1), None), |id| match id {
            3 => Some(SplitRefusal::TmuxWindow),
            4 => Some(SplitRefusal::OnlyFloating),
            _ => None,
        });
        let items = split_with_items(&cands);
        assert_eq!(items.len(), 3, "every other tab is a row");
        assert_eq!(items[0].id, "beside:2");
        assert!(items[0].enabled);
        let by_id = |id: &str| items.iter().find(|i| i.id == id).expect(id).clone();
        let t = by_id("beside:3");
        assert!(!t.enabled);
        assert!(
            t.label.contains("tmux main") && t.label.ends_with("(tmux window)"),
            "{}",
            t.label
        );
        let f = by_id("beside:4");
        assert!(!f.enabled);
        assert!(f.label.ends_with("(only floating panes)"), "{}", f.label);
    }

    #[test]
    fn the_split_entry_is_disabled_with_a_reason_when_nothing_can_be_chosen() {
        let km = Keymap::from_overrides(&std::collections::BTreeMap::new());
        let entry = |source: Option<SplitRefusal>, refused_ids: &'static [u64]| {
            let cands =
                split_candidates(&strip(3), 1, Some(1), (Some(1), None), refused(refused_ids));
            let mut items = menu_items(0, 3, 0, true, true, false, true, &km);
            apply_split_hint(&mut items, split_menu_hint(source, &cands));
            items
                .into_iter()
                .find(|i| i.id == "split_with_tab")
                .expect("entry")
        };
        let ok = entry(None, &[]);
        assert!(ok.enabled && !ok.label.contains('('), "{}", ok.label);
        // One usable tab among refused ones keeps it enabled.
        assert!(entry(None, &[2]).enabled);
        // No usable tab: disabled with the reason.
        let none = entry(None, &[2, 3]);
        assert!(
            !none.enabled && none.label.ends_with("(no tab to split with)"),
            "{}",
            none.label
        );
        // The tab itself is refused: its own reason.
        let own = entry(Some(SplitRefusal::TmuxWindow), &[]);
        assert!(
            !own.enabled && own.label.ends_with("(tmux window)"),
            "{}",
            own.label
        );
        // A tab alone on the strip has nobody to go beside.
        let lone = split_candidates(&strip(1), 1, Some(1), (Some(1), None), |_| None);
        assert_eq!(split_menu_hint(None, &lone), Some("no tab to split with"));
    }
}

#[cfg(all(test, not(windows)))]
mod gpui_tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext, size};
    use nekoterm_core::shell::{ShellKind, ShellProfile};

    #[gpui::test]
    fn shell_menu_gates_terminal_clicks_on_open_and_restores_on_escape(cx: &mut TestAppContext) {
        let (root, vcx): (_, &mut VisualTestContext) = cx.add_window_view(Root::new_for_test);
        vcx.update(|w, _| w.activate_window());
        vcx.simulate_resize(size(gpui::px(800.0), gpui::px(600.0)));
        vcx.run_until_parked();

        // Initially terminal accepts clicks.
        assert!(vcx.update(|w, cx| crate::ui::focus::terminal_accepts_click(w, cx)));

        // Open shell_menu via Action::NewTabWithShell.
        root.update_in(vcx, |r, window, cx| {
            r.run_action(Action::NewTabWithShell, window, cx);
        });
        assert!(root.read_with(vcx, |r, _| matches!(
            r.active_menu,
            Some(ActiveMenu {
                kind: MenuKind::Shell { .. },
                ..
            })
        )));
        assert!(
            !vcx.update(|w, cx| crate::ui::focus::terminal_accepts_click(w, cx)),
            "terminal_accepts_click must be false while shell_menu is open"
        );

        // Render so ContextMenu takes focus, then dismiss with Escape.
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();

        assert!(root.read_with(vcx, |r, _| r.active_menu.is_none()));
        assert!(
            vcx.update(|w, cx| crate::ui::focus::terminal_accepts_click(w, cx)),
            "terminal_accepts_click must be true after Escape dismisses shell_menu"
        );
    }

    #[gpui::test]
    fn open_shell_menu_updates_when_discovery_results_arrive(cx: &mut TestAppContext) {
        let (root, vcx): (_, &mut VisualTestContext) = cx.add_window_view(Root::new_for_test);
        vcx.update(|w, _| w.activate_window());
        vcx.simulate_resize(size(gpui::px(800.0), gpui::px(600.0)));
        vcx.run_until_parked();

        // Open shell menu while discovered_shells is empty (uses fallback profile).
        root.update_in(vcx, |r, window, cx| {
            r.shells_discovering = true;
            r.open_shell_menu(
                gpui::Bounds::default(),
                gpui::point(gpui::px(200.0), gpui::px(30.0)),
                window,
                cx,
            );
        });
        let initial_len = root.read_with(vcx, |r, _| match &r.active_menu {
            Some(ActiveMenu {
                kind: MenuKind::Shell { plan },
                ..
            }) => plan.profiles.len(),
            _ => panic!("expected shell menu open"),
        });
        assert_eq!(initial_len, 1);

        // Simulate background shell discovery arriving while the menu is still open.
        let discovered = vec![
            ShellProfile {
                id: "shell".into(),
                name: "zsh".into(),
                exec: "/bin/zsh".into(),
                args: vec![],
                kind: ShellKind::Posix,
            },
            ShellProfile {
                id: "unix:/opt/fish".into(),
                name: "fish".into(),
                exec: "/opt/fish".into(),
                args: vec![],
                kind: ShellKind::Posix,
            },
        ];
        root.update(vcx, |r, cx| {
            r.apply_discovered_shells(discovered, cx);
        });
        vcx.run_until_parked();

        let ids: Vec<String> = root.read_with(vcx, |r, _| match &r.active_menu {
            Some(ActiveMenu {
                kind: MenuKind::Shell { plan },
                ..
            }) => plan.profiles.iter().map(|p| p.id.clone()).collect(),
            _ => panic!("expected shell menu still open"),
        });
        assert_eq!(ids, vec!["shell", "unix:/opt/fish"]);
    }

    #[gpui::test]
    fn clicking_plus_while_shell_menu_is_open_closes_instead_of_reopening(cx: &mut TestAppContext) {
        let (root, vcx): (_, &mut VisualTestContext) = cx.add_window_view(Root::new_for_test);
        vcx.update(|w, _| w.activate_window());
        vcx.simulate_resize(size(gpui::px(800.0), gpui::px(600.0)));
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        let plus = vcx.debug_bounds("tab-new").expect("tab-new rendered");

        // First click opens shell_menu.
        vcx.simulate_mouse_move(plus.center(), None, gpui::Modifiers::default());
        vcx.simulate_mouse_down(
            plus.center(),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vcx.simulate_mouse_up(
            plus.center(),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();
        assert!(root.read_with(vcx, |r, _| matches!(
            r.active_menu,
            Some(ActiveMenu {
                kind: MenuKind::Shell { .. },
                ..
            })
        )));

        // Second click on + toggles it closed rather than reopening.
        vcx.simulate_mouse_down(
            plus.center(),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vcx.simulate_mouse_up(
            plus.center(),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vcx.run_until_parked();
        assert!(root.read_with(vcx, |r, _| r.active_menu.is_none()));

        // Third click on + re-opens it.
        vcx.simulate_mouse_down(
            plus.center(),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vcx.simulate_mouse_up(
            plus.center(),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vcx.run_until_parked();
        assert!(root.read_with(vcx, |r, _| matches!(
            r.active_menu,
            Some(ActiveMenu {
                kind: MenuKind::Shell { .. },
                ..
            })
        )));
    }
}
