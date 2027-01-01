//! The two tab rows of a tmux session.
//!
//! A `tmux -CC` session is ONE entry in the main tab row (its gateway tab, titled `tmux@<host>`,
//! with a "tmux" badge and the number of windows). Its windows are ordinary tabs of the
//! workspace (so each keeps its own panes and size) but are not drawn in the main row: while the
//! active tab belongs to a session, a second row under the main row lists "Overview" (the gateway
//! tab itself), one item per tmux window and a "+" that makes a new window.
//!
//! Everything that decides what is shown is a pure function of the workspace's tab ids, the active
//! tab and the sessions, so it is tested without a window (`build_rows`). The colour of a session
//! (the earmark, a folded top-left corner, on its main-row tab and on each item of its second
//! row) is one palette index worked out once per session; every earmark takes its colour from it.

use crate::tab_activity::Activity;
use crate::tab_mark::{fnv1a, hsl};
use crate::ui::palette::{Palette, hsla};
use crate::ui::panes::PaneId;
use crate::ui::scale::{R_CONTROL, T_SMALL, srem};
use crate::ui::tabs::{TMUX_ROW_HEIGHT, earmark};
use gpui::{
    App, ClickEvent, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use nekoterm_store::Color;

/// Hue (degrees) and saturation of the six session colours: teal, cyan, sky blue, blue, pink and a
/// slate grey. None is near the colours that already mean something: red, amber and green (the
/// environment labels) and purple (a private tab).
pub const SESSION_PALETTE: [(f32, f32); 6] = [
    (168.0, 0.60),
    (188.0, 0.62),
    (208.0, 0.62),
    (228.0, 0.60),
    (330.0, 0.58),
    (210.0, 0.16),
];

/// The palette entry a session identity gets: a stable hash (the same in every run).
pub fn session_palette_index(identity: &str) -> usize {
    // The high half: FNV-1a's lowest bits only follow how many odd bytes there are.
    ((fnv1a(identity) >> 32) % SESSION_PALETTE.len() as u64) as usize
}

/// A palette entry as drawn on a dark or a light theme.
pub fn session_color(index: usize, dark_theme: bool) -> Color {
    let (hue, sat) = SESSION_PALETTE[index % SESSION_PALETTE.len()];
    hsl(hue, sat, if dark_theme { 0.60 } else { 0.40 })
}

/// What the connection a gateway runs over is told apart by, besides its label: the host and port
/// it is connected to (`SshView::endpoint`, which "Edit and retry" moves), else the address the
/// pane was opened with (`PaneState::history_target`, for the other protocols), else nothing (a
/// local shell). Not the bookmark: saving a quick connect as a bookmark, or retrying an edited
/// bookmark against the same host, does not make another connection. Two bookmarks to different
/// hosts with one title are two.
pub fn connection_identity(endpoint: Option<(&str, u16)>, target: Option<&str>) -> String {
    match (endpoint, target) {
        (Some((host, port)), _) => format!("ssh:{}:{port}", host.to_ascii_lowercase()),
        (None, Some(t)) => format!("target:{t}"),
        (None, None) => String::new(),
    }
}

/// What a session is told apart by: the gateway's host label, the connection it runs over
/// (`connection_identity`) and the session name; the gateway tab's id while the name is not known
/// yet.
pub fn session_identity(
    host: &str,
    connection: &str,
    name: Option<&str>,
    gateway_tab: u64,
) -> String {
    match name {
        Some(n) if !n.is_empty() => format!("{host}\u{1f}{connection}\u{1f}{n}"),
        _ => format!("{host}\u{1f}{connection}\u{1f}#{gateway_tab}"),
    }
}

/// The palette entry of a gateway's session, and whether it is final. `current` is what the
/// gateway had before (`None` the first time). The colour is the session's own: host label, connection and session
/// name, so the same session attached again from another tab looks the same. It is derived the
/// first time the name is known and then stays (a rename keeps it); until then the gateway tab
/// stands in and the entry is not final. A gateway that switches to another session passes
/// `None` for `current` and settles again.
pub fn settle_color(
    host: &str,
    connection: &str,
    name: Option<&str>,
    gateway_tab: u64,
    current: Option<(usize, bool)>,
) -> (usize, bool) {
    if let Some((index, true)) = current {
        return (index, true);
    }
    if name.is_some_and(|n| !n.is_empty()) {
        return (
            session_palette_index(&session_identity(host, connection, name, gateway_tab)),
            true,
        );
    }
    match current {
        Some(unsettled) => unsettled,
        None => (
            session_palette_index(&session_identity(host, connection, None, gateway_tab)),
            false,
        ),
    }
}

/// The host part of a gateway's label: what follows the last `@` (`user@web-01` gives `web-01`),
/// so the title reads `tmux@web-01`, not `tmux@user@web-01`. A label with nothing after its `@`
/// stays whole.
pub fn host_of_label(label: &str) -> &str {
    match label.rsplit_once('@') {
        Some((_, host)) if !host.trim().is_empty() => host,
        _ => label,
    }
}

/// The main-row title of a session: `tmux@<host>`. When `with_name` (another attached session
/// of this window has the same host, so the titles would be the same) and the session's name is
/// known, the name follows: `tmux@<host> \u{b7} <session>`.
pub fn session_title(host_label: &str, name: Option<&str>, with_name: bool) -> String {
    let base = format!("tmux@{}", host_of_label(host_label));
    match name {
        Some(n) if with_name && !n.is_empty() => format!("{base} \u{b7} {n}"),
        _ => base,
    }
}

/// What a session's entry in the main row shows: its title (`tmux@<host>`), or, when the person
/// named the tab (before tmux attached, or since), their name followed by the title in brackets,
/// so both the name they chose and where the session runs are in view.
pub fn entry_title(tab_name: Option<&str>, session_title: &str) -> String {
    match tab_name.map(str::trim) {
        Some(n) if !n.is_empty() => format!("{n} ({session_title})"),
        _ => session_title.to_string(),
    }
}

/// One tmux window of a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowItem {
    pub tab_id: u64,
    pub label: String,
    /// The window's tab waits for the user (a prompt) / has output or a bell while not shown.
    pub attention: bool,
    pub activity: Activity,
}

/// One attached tmux session: its gateway tab and its windows (each already a tab of the
/// workspace), in tmux order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub gateway_tab: u64,
    /// The gateway pane that speaks for the session (what "+" asks for a new window).
    pub gateway_pane: PaneId,
    pub title: String,
    /// The palette entry, fixed when the session attached (renames and a late name never change it).
    pub color_index: usize,
    pub windows: Vec<WindowItem>,
}

/// The session marks on a main-row entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionBadge {
    pub windows: usize,
    pub color_index: usize,
    pub title: String,
}

/// One tab of the main row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MainEntry {
    /// The tab's place in the workspace (not in the main row).
    pub tab_index: usize,
    pub session: Option<SessionBadge>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemKind {
    Overview,
    Window,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowItem {
    pub tab_id: u64,
    pub label: String,
    pub kind: ItemKind,
    pub attention: bool,
    pub activity: Activity,
}

/// The second row of the active session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecondRow {
    pub gateway_tab: u64,
    pub gateway_pane: PaneId,
    pub color_index: usize,
    /// "Overview" first, then the windows.
    pub items: Vec<RowItem>,
    /// The item of the active tab.
    pub active: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Rows {
    pub main: Vec<MainEntry>,
    /// The main-row entry that holds the active tab (a window of a session counts as its session).
    pub active_main: Option<usize>,
    pub second: Option<SecondRow>,
}

/// What the tab strips show for the workspace's tabs (`tab_ids`, in order), the active tab's place
/// (`active`) and the attached `sessions`. A session whose gateway tab is not among the tabs is
/// ignored, so a window tab never becomes unreachable.
pub fn build_rows(tab_ids: &[u64], active: usize, sessions: &[Session]) -> Rows {
    let sessions: Vec<(usize, &Session)> = sessions
        .iter()
        .filter_map(|s| {
            tab_ids
                .iter()
                .position(|&t| t == s.gateway_tab)
                .map(|_| (s.color_index, s))
        })
        .collect();
    let hidden = |tab: u64| {
        sessions
            .iter()
            .any(|(_, s)| s.windows.iter().any(|w| w.tab_id == tab))
    };
    let owner = |tab: u64| {
        sessions
            .iter()
            .find(|(_, s)| s.gateway_tab == tab || s.windows.iter().any(|w| w.tab_id == tab))
    };
    let mut rows = Rows::default();
    for (i, &id) in tab_ids.iter().enumerate() {
        if hidden(id) {
            continue;
        }
        let session = sessions
            .iter()
            .find(|(_, s)| s.gateway_tab == id)
            .map(|(color_index, s)| SessionBadge {
                windows: s.windows.len(),
                color_index: *color_index,
                title: s.title.clone(),
            });
        rows.main.push(MainEntry {
            tab_index: i,
            session,
        });
    }
    let Some(&active_id) = tab_ids.get(active) else {
        return rows;
    };
    match owner(active_id) {
        Some((color_index, s)) => {
            rows.active_main = rows
                .main
                .iter()
                .position(|e| tab_ids[e.tab_index] == s.gateway_tab);
            let mut items = vec![RowItem {
                tab_id: s.gateway_tab,
                label: "Overview".into(),
                kind: ItemKind::Overview,
                attention: false,
                activity: Activity::None,
            }];
            items.extend(s.windows.iter().map(|w| RowItem {
                tab_id: w.tab_id,
                label: w.label.clone(),
                kind: ItemKind::Window,
                attention: w.attention,
                activity: w.activity,
            }));
            let active_item = items.iter().position(|it| it.tab_id == active_id);
            rows.second = active_item.map(|active| SecondRow {
                gateway_tab: s.gateway_tab,
                gateway_pane: s.gateway_pane,
                color_index: *color_index,
                items,
                active,
            });
        }
        None => {
            rows.active_main = rows.main.iter().position(|e| e.tab_index == active);
        }
    }
    rows
}

/// The place in the main row `delta` entries from the active one (wrapping); None when there is
/// nothing to step to.
pub fn step_main(rows: &Rows, delta: isize) -> Option<usize> {
    let n = rows.main.len();
    let from = rows.active_main?;
    if n < 2 {
        return None;
    }
    Some((from as isize + delta).rem_euclid(n as isize) as usize)
}

/// The tab `delta` items from the active one in the second row (wrapping, Overview included);
/// None when the row has a single item.
pub fn step_row(row: &SecondRow, delta: isize) -> Option<u64> {
    let n = row.items.len();
    if n < 2 {
        return None;
    }
    let to = (row.active as isize + delta).rem_euclid(n as isize) as usize;
    row.items.get(to).map(|it| it.tab_id)
}

/// The tab a click on a session's main-row entry shows: the window last shown, while it is still a
/// window of the session, else the gateway's Overview.
pub fn landing(session: &Session, last: Option<u64>) -> u64 {
    last.filter(|id| session.windows.iter().any(|w| w.tab_id == *id))
        .unwrap_or(session.gateway_tab)
}

/// The sessions to draw when several gateways may share a tab: candidates come with their attach
/// order, and the first-attached gateway of a tab owns the tab's entry. A later gateway in the
/// same tab is dropped, so its windows stay ordinary tabs in the main row.
pub fn pick_sessions(mut candidates: Vec<(u64, Session)>) -> Vec<Session> {
    candidates.sort_by_key(|(seq, _)| *seq);
    let mut out: Vec<Session> = Vec::new();
    for (_, s) in candidates {
        if out.iter().all(|o| o.gateway_tab != s.gateway_tab) {
            out.push(s);
        }
    }
    out
}

/// The ids of the tabs the main row shows, in order.
pub fn main_tab_ids(rows: &Rows, tab_ids: &[u64]) -> Vec<u64> {
    rows.main
        .iter()
        .filter_map(|e| tab_ids.get(e.tab_index).copied())
        .collect()
}

/// The number key each workspace tab has (index `i`: the tab at workspace place `i`), as the main
/// row numbers them: by its place among the main-row entries, None for a tab the row leaves out
/// (a session's window) and for the middle tabs of a long row (`tab_number::label`).
pub fn numbers_by_tab_index(rows: &Rows, total: usize) -> Vec<Option<u8>> {
    let n = rows.main.len();
    let mut out = vec![None; total];
    for (pos, e) in rows.main.iter().enumerate() {
        if let Some(slot) = out.get_mut(e.tab_index) {
            *slot = crate::ui::tab_number::label(pos, n);
        }
    }
    out
}

/// The place of the workspace tab `tab_index` in the main row and the length of the row.
pub fn menu_place(rows: &Rows, tab_index: usize) -> Option<(usize, usize)> {
    rows.main
        .iter()
        .position(|e| e.tab_index == tab_index)
        .map(|p| (p, rows.main.len()))
}

/// Where "Move tab left / right" puts the tab at `tab_index`: the workspace place of the
/// neighbouring main-row entry, so a session's hidden windows are stepped over. None at the ends.
pub fn move_target(rows: &Rows, tab_index: usize, right: bool) -> Option<usize> {
    let (pos, len) = menu_place(rows, tab_index)?;
    let to = if right {
        (pos + 1 < len).then_some(pos + 1)?
    } else {
        pos.checked_sub(1)?
    };
    Some(rows.main[to].tab_index)
}

/// A tiled area's height measured while the second row was `seen` tall, as it is with the row
/// `now` tall (the area gives its height to the row and takes it back).
pub fn corrected_height(measured: f32, seen: f32, now: f32) -> f32 {
    (measured + seen - now).max(1.0)
}

/// The height the second row takes in `rows`: its own while the active tab belongs to a tmux
/// session, else nothing. The one rule: `Root::tmux_row_height` and the frame's render both read
/// it, so neither works the height out again.
pub fn row_height(rows: &Rows) -> f32 {
    if rows.second.is_some() {
        TMUX_ROW_HEIGHT
    } else {
        0.0
    }
}

/// The second row's height as of the last frame (`seen`) against `now`: the height it had before,
/// when the row came or went since (`None` when it did not). The caller writes `now` as the new
/// `seen` and fixes the area it measured under the old height.
pub fn row_height_change(seen: f32, now: f32) -> Option<f32> {
    ((seen - now).abs() > 0.01).then_some(seen)
}

/// The title of a session's card (the tmux gateway pane's overlay): the title its main-row entry
/// has (`Session::title`, with the session name when two sessions share a host), taken from the
/// session list so the card and the row say the same; `fallback` while the session is not in the
/// list (still attaching).
pub fn card_title(sessions: &[Session], gateway_pane: PaneId, fallback: &str) -> String {
    sessions
        .iter()
        .find(|s| s.gateway_pane == gateway_pane)
        .map_or_else(|| fallback.to_string(), |s| s.title.clone())
}

/// The health line of a session's card: the connection's state and nothing else. Counts and the
/// window list are the second row's (one source), so none is repeated here.
pub fn card_health(synchronizing: bool, paused_panes: usize) -> String {
    let mut s = if synchronizing {
        "Connected \u{00b7} synchronizing tmux windows\u{2026}".to_string()
    } else {
        "Connected".to_string()
    };
    if paused_panes > 0 {
        s.push_str(&format!(" \u{00b7} {paused_panes} paused"));
    }
    s
}

/// The tab to show after the active main-row entry closes (with the other tabs of `closing`): the
/// next entry of the main row that stays, else the previous one (the workspace's own rule for
/// plain tabs: the neighbour on the right, the one on the left at the end). A session entry shows
/// its `landing`, so a hidden window tab is never picked by vector order. None when the active
/// entry is not closing or nothing stays.
pub fn main_successor(
    rows: &Rows,
    tab_ids: &[u64],
    sessions: &[Session],
    last: &std::collections::HashMap<u64, u64>,
    closing: &[u64],
) -> Option<u64> {
    let active = rows.active_main?;
    let id_of = |pos: usize| {
        rows.main
            .get(pos)
            .and_then(|e| tab_ids.get(e.tab_index).copied())
    };
    if !closing.contains(&id_of(active)?) {
        return None;
    }
    let stays = |pos: &usize| id_of(*pos).is_some_and(|id| !closing.contains(&id));
    let pos = (active + 1..rows.main.len())
        .find(stays)
        .or_else(|| (0..active).rev().find(stays))?;
    let id = id_of(pos)?;
    Some(
        sessions
            .iter()
            .find(|s| s.gateway_tab == id)
            .map_or(id, |s| landing(s, last.get(&id).copied())),
    )
}

/// The tab to show after the active window tab closes (with the other tabs of `closing`): the next
/// item of the second row, else the previous one, else Overview; None when the active tab is not
/// among `closing`.
pub fn successor_after_close(row: &SecondRow, closing: &[u64]) -> Option<u64> {
    let active = row.items.get(row.active)?;
    if !closing.contains(&active.tab_id) {
        return None;
    }
    let open = |it: &&RowItem| !closing.contains(&it.tab_id);
    row.items[row.active + 1..]
        .iter()
        .find(open)
        .or_else(|| row.items[..row.active].iter().rev().find(open))
        .map(|it| it.tab_id)
}

/// What the session's main-row entry shows: the strongest attention and activity of the gateway tab
/// and all of its windows.
pub fn merged_marks(own: (bool, Activity), windows: &[(bool, Activity)]) -> (bool, Activity) {
    windows
        .iter()
        .fold(own, |(a, m), &(wa, wm)| (a || wa, m.max(wm)))
}

/// Remember which tab of its session is shown (by gateway tab), and forget sessions whose gateway
/// tab is gone. Overview counts: it is the gateway tab itself.
pub fn record_last(last: &mut std::collections::HashMap<u64, u64>, rows: &Rows, tab_ids: &[u64]) {
    last.retain(|gateway, _| tab_ids.contains(gateway));
    if let Some(row) = &rows.second
        && let Some(item) = row.items.get(row.active)
    {
        last.insert(row.gateway_tab, item.tab_id);
    }
}

/// A gateway tab was docked into the tab `to`: that tab is the session's gateway tab now, so the
/// window remembered for `from` goes with it (unless `to` already has an entry of its own).
pub fn rekey_last(last: &mut std::collections::HashMap<u64, u64>, from: u64, to: u64) {
    if from == to {
        return;
    }
    if let Some(window) = last.remove(&from) {
        last.entry(to).or_insert(window);
    }
}

/// The windows of a session in the order its tab row lists them. `owned` are every tab the
/// session shows as a window (whether or not the controller's summary has them yet), `summary`
/// the summary's tabs in tmux order. Summary order first, the others after, by tab id: a tab
/// the summary lacks (not yet listed, or just closed) is still a window, so it is never shown
/// as a tab of the main row.
pub fn order_window_tabs(owned: &[u64], summary: &[u64]) -> Vec<u64> {
    let mut out: Vec<u64> = summary
        .iter()
        .copied()
        .filter(|t| owned.contains(t))
        .collect();
    let mut rest: Vec<u64> = owned.iter().copied().filter(|t| !out.contains(t)).collect();
    rest.sort_unstable();
    out.extend(rest);
    out
}

/// The sort key of a window: its tmux index while known (those not yet known come after, by id).
pub fn window_sort_key(index: Option<u32>, window_id: u64) -> (u32, u64) {
    (index.unwrap_or(u32::MAX), window_id)
}

/// A window's label: "<tmux index> <name>", just the name while the index is not known.
pub fn window_label(index: Option<u32>, title: &str) -> String {
    match index {
        Some(i) => format!("{i} {title}"),
        None => title.to_string(),
    }
}

/// The height a tmux pane gets: the area's `base_height` less the second row where the area does
/// not have it yet (`row_now` is what the area has taken for it, `row_full` the row's height).
pub fn tmux_pane_height(base_height: f32, row_now: f32, row_full: f32) -> f32 {
    (base_height - (row_full - row_now)).max(1.0)
}

/// The second row, drawn under the main row. `color` is the session's colour (the same value the
/// main-row entry's earmark has); Overview and each window item carry an earmark, "+" does not.
#[allow(clippy::too_many_arguments)]
pub fn second_row_view(
    row: &SecondRow,
    color: Color,
    p: &Palette,
    on_select: impl Fn(u64, &mut Window, &mut App) + Clone + 'static,
    on_close: impl Fn(u64, &mut Window, &mut App) + Clone + 'static,
    on_rename: impl Fn(u64, &mut Window, &mut App) + Clone + 'static,
    on_menu: impl Fn(u64, gpui::Point<gpui::Pixels>, &mut Window, &mut App) + Clone + 'static,
    scroll: &gpui::ScrollHandle,
    on_new: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let p = *p;
    let mut items = div()
        .id("tmux-row-items")
        .flex()
        .flex_row()
        .items_end()
        .flex_1()
        .min_w_0()
        .h_full()
        .overflow_x_scroll()
        .track_scroll(scroll);
    for (i, it) in row.items.iter().enumerate() {
        let is_active = i == row.active;
        let tid = it.tab_id;
        let (sel, close) = (on_select.clone(), on_close.clone());
        let (rename, menu) = (on_rename.clone(), on_menu.clone());
        let mut item = div()
            .id(("tmux-row-item", tid))
            .relative()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .flex_none()
            .h_full()
            .px_3()
            .max_w(px(220.0))
            .text_size(srem(T_SMALL))
            .cursor_pointer()
            .border_b_2()
            .text_color(hsla(if is_active { p.text } else { p.text_dim }))
            .bg(if is_active {
                hsla(p.raised)
            } else {
                p.chrome_inner(p.panel)
            })
            .border_color(if is_active {
                hsla(p.accent)
            } else {
                p.chrome_inner(p.panel)
            })
            .hover(move |s| s.bg(hsla(if is_active { p.raised } else { p.hover })))
            .on_click(move |e: &ClickEvent, w, cx| {
                sel(tid, w, cx);
                // A double click renames the window (or, on Overview, the session) in tmux.
                if e.click_count() == 2 {
                    rename(tid, w, cx);
                }
            })
            .on_mouse_down(MouseButton::Right, move |ev, w, cx| {
                menu(tid, ev.position, w, cx);
                cx.stop_propagation();
            })
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(it.label.clone()),
            );
        if it.attention {
            item = item.child(
                div()
                    .id(("tmux-row-attention", tid))
                    .flex_none()
                    .text_color(hsla(p.warn))
                    .child("\u{25cf}")
                    .tooltip(crate::ui::tooltip::chrome_tooltip(
                        crate::ui::tabs::ATTENTION_TIP,
                        p,
                    )),
            );
        }
        if let Some(tip) = it.activity.tooltip() {
            let ground = if is_active { p.raised } else { p.panel };
            item = item.child(crate::ui::tabs::activity_mark(
                tid,
                it.activity,
                tip,
                ground,
                &p,
            ));
        }
        if it.kind == ItemKind::Window {
            item = item.child(
                div()
                    .id(("tmux-row-close", tid))
                    .flex_none()
                    .px_1()
                    .rounded(px(R_CONTROL))
                    .text_color(hsla(p.text_dim))
                    .hover(move |s| s.bg(hsla(p.hover)).text_color(hsla(p.text)))
                    .child("\u{00d7}")
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, w, cx| {
                        close(tid, w, cx);
                        cx.stop_propagation();
                    }),
            );
        }
        items = items.child(item.child(earmark(color)));
    }
    let plus = div()
        .id("tmux-row-new")
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .w(px(TMUX_ROW_HEIGHT))
        .h_full()
        .cursor_pointer()
        .text_size(px(14.0))
        .text_color(hsla(p.text_dim))
        .hover(move |s| s.bg(hsla(p.hover)).text_color(hsla(p.text)))
        .tooltip(crate::ui::tooltip::chrome_tooltip("New tmux window", p))
        .child("+")
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, w, cx| {
            on_new(w, cx);
            cx.stop_propagation();
        });
    div()
        .id("tmux-row")
        .relative()
        .flex()
        .flex_row()
        .w_full()
        .h(px(TMUX_ROW_HEIGHT))
        .flex_none()
        .bg(p.chrome(p.panel))
        .child(items)
        .child(plus)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tab_mark::hue_of;

    #[test]
    fn an_entry_the_person_named_shows_the_name_and_the_session_title() {
        assert_eq!(entry_title(None, "tmux@web"), "tmux@web");
        assert_eq!(
            entry_title(Some("deploys"), "tmux@web"),
            "deploys (tmux@web)"
        );
        assert_eq!(
            entry_title(Some("deploys"), "tmux@web \u{b7} work"),
            "deploys (tmux@web \u{b7} work)"
        );
        // A blank name is no name.
        assert_eq!(entry_title(Some("  "), "tmux@web"), "tmux@web");
    }

    fn win(tab_id: u64, label: &str) -> WindowItem {
        WindowItem {
            tab_id,
            label: label.into(),
            attention: false,
            activity: Activity::None,
        }
    }

    fn session(gateway_tab: u64, windows: &[(u64, &str)]) -> Session {
        Session {
            gateway_tab,
            gateway_pane: PaneId::alloc(),
            title: format!("main \u{b7} web-01 #{gateway_tab}"),
            color_index: session_palette_index(&session_identity(
                "web-01",
                "",
                Some("main"),
                gateway_tab,
            )),
            windows: windows.iter().map(|(t, l)| win(*t, l)).collect(),
        }
    }

    /// Workspace tabs: 1 plain, 2 gateway, 10 and 11 its windows, 3 plain.
    const TABS: [u64; 5] = [1, 2, 10, 11, 3];

    fn one_session() -> Vec<Session> {
        vec![session(2, &[(10, "1 editor"), (11, "2 logs")])]
    }

    fn main_ids(rows: &Rows) -> Vec<u64> {
        rows.main.iter().map(|e| TABS[e.tab_index]).collect()
    }

    #[test]
    fn windows_of_a_session_are_not_in_the_main_row_and_the_session_counts_them() {
        let rows = build_rows(&TABS, 0, &one_session());
        assert_eq!(main_ids(&rows), vec![1, 2, 3]);
        let badge = rows.main[1].session.as_ref().expect("session badge");
        assert_eq!(badge.windows, 2);
        assert!(rows.main[0].session.is_none() && rows.main[2].session.is_none());
        assert_eq!(
            rows.main[1].tab_index, 1,
            "the gateway's place in the workspace"
        );
    }

    #[test]
    fn the_second_row_carries_the_gateway_pane_of_the_session_shown() {
        let (a, b) = (session(2, &[(3, "1 x")]), session(5, &[(6, "1 y")]));
        let (pane_a, pane_b) = (a.gateway_pane, b.gateway_pane);
        assert_ne!(pane_a, pane_b);
        let ids = [1, 2, 3, 5, 6];
        let sessions = [a, b];
        let on_a = build_rows(&ids, 2, &sessions).second.expect("row");
        let on_b = build_rows(&ids, 4, &sessions).second.expect("row");
        assert_eq!(on_a.gateway_pane, pane_a);
        assert_eq!(on_b.gateway_pane, pane_b);
    }

    #[test]
    fn a_window_tab_the_summary_lacks_is_still_a_window_and_comes_last() {
        // 9 and 4 are listed (in tmux order); 7 and 8 are tabs of the session not in the summary.
        assert_eq!(order_window_tabs(&[4, 7, 8, 9], &[9, 4]), vec![9, 4, 7, 8]);
        // A summary entry that is no window of this session is ignored.
        assert_eq!(order_window_tabs(&[4], &[2, 4]), vec![4]);
        assert_eq!(order_window_tabs(&[], &[1]), Vec::<u64>::new());
    }
    #[test]
    fn no_sessions_means_no_change_and_no_second_row() {
        let rows = build_rows(&TABS, 3, &[]);
        assert_eq!(main_ids(&rows), vec![1, 2, 10, 11, 3]);
        assert_eq!(rows.active_main, Some(3));
        assert!(rows.second.is_none());
    }

    #[test]
    fn the_second_row_shows_only_while_the_active_tab_belongs_to_a_session() {
        let s = one_session();
        assert!(build_rows(&TABS, 0, &s).second.is_none(), "a plain tab");
        assert!(build_rows(&TABS, 4, &s).second.is_none(), "a plain tab");
        for active in [1, 2, 3] {
            let row = build_rows(&TABS, active, &s).second.expect("second row");
            assert_eq!(row.gateway_tab, 2);
            let ids: Vec<u64> = row.items.iter().map(|i| i.tab_id).collect();
            assert_eq!(ids, vec![2, 10, 11], "Overview, then the windows in order");
            assert_eq!(row.items[0].kind, ItemKind::Overview);
            assert_eq!(row.items[1].kind, ItemKind::Window);
            assert_eq!(row.items[1].label, "1 editor");
            assert_eq!(row.items[row.active].tab_id, TABS[active]);
        }
    }

    #[test]
    fn a_window_tab_selects_its_session_in_the_main_row() {
        let s = one_session();
        let rows = build_rows(&TABS, 2, &s);
        assert_eq!(rows.active_main, Some(1));
        let rows = build_rows(&TABS, 4, &s);
        assert_eq!(rows.active_main, Some(2), "the plain tab after the session");
    }

    #[test]
    fn a_session_without_its_gateway_tab_hides_nothing() {
        let orphan = vec![session(99, &[(10, "1 editor")])];
        let rows = build_rows(&TABS, 2, &orphan);
        assert_eq!(main_ids(&rows), vec![1, 2, 10, 11, 3]);
        assert!(rows.second.is_none());
    }

    #[test]
    fn the_main_row_earmark_and_the_second_row_earmarks_have_the_same_colour() {
        let s = one_session();
        let rows = build_rows(&TABS, 2, &s);
        let parent = rows.main[1].session.as_ref().expect("badge").color_index;
        let row = rows.second.as_ref().expect("row").color_index;
        assert_eq!(parent, row);
        assert_eq!(parent, s[0].color_index);
        for dark in [true, false] {
            assert_eq!(session_color(parent, dark), session_color(row, dark));
        }
    }

    #[test]
    fn main_row_stepping_counts_a_session_once_and_skips_its_windows() {
        let s = one_session();
        let at = |active: usize, delta: isize| {
            let rows = build_rows(&TABS, active, &s);
            step_main(&rows, delta).map(|p| TABS[rows.main[p].tab_index])
        };
        assert_eq!(
            at(0, 1),
            Some(2),
            "plain -> the session (its gateway entry)"
        );
        assert_eq!(at(1, 1), Some(3), "the session -> the next tab");
        assert_eq!(at(2, 1), Some(3), "from one of its windows");
        assert_eq!(at(3, 1), Some(3));
        assert_eq!(at(2, -1), Some(1), "back from a window");
        assert_eq!(at(1, -1), Some(1));
        assert_eq!(at(4, 1), Some(1), "wraps");
        assert_eq!(at(0, -1), Some(3), "wraps");
        let single = build_rows(&[7], 0, &[]);
        assert_eq!(step_main(&single, 1), None);
    }

    #[test]
    fn numbers_follow_the_main_row_place_not_the_workspace_place() {
        // Workspace [1, G=2, w10, w11, 3]: the row is [1, G, 3]; the windows have no number.
        let rows = build_rows(&TABS, 0, &one_session());
        assert_eq!(
            numbers_by_tab_index(&rows, TABS.len()),
            vec![Some(1), Some(2), None, None, Some(3)]
        );
        let plain = build_rows(&[1, 2, 3], 0, &[]);
        assert_eq!(
            numbers_by_tab_index(&plain, 3),
            vec![Some(1), Some(2), Some(3)]
        );
    }

    #[test]
    fn a_number_key_counts_main_row_entries() {
        let rows = build_rows(&TABS, 0, &one_session());
        assert_eq!(rows.main.len(), 3);
        assert_eq!(crate::ui::tab_number::target(3, rows.main.len()), Some(2));
        assert_eq!(crate::ui::tab_number::target(4, rows.main.len()), None);
        assert_eq!(crate::ui::tab_number::target(9, rows.main.len()), Some(2));
    }

    #[test]
    fn stepping_the_second_row_includes_overview_and_wraps() {
        let s = one_session();
        let at = |active: usize, delta: isize| {
            let row = build_rows(&TABS, active, &s).second.expect("row");
            step_row(&row, delta)
        };
        assert_eq!(at(1, 1), Some(10), "Overview -> first window");
        assert_eq!(at(2, 1), Some(11));
        assert_eq!(at(3, 1), Some(2), "last window -> Overview");
        assert_eq!(at(1, -1), Some(11), "Overview back -> last window");
        assert_eq!(at(3, -1), Some(10));
        let lone = build_rows(&[2], 0, &[session(2, &[])]).second.expect("row");
        assert_eq!(lone.items.len(), 1);
        assert_eq!(
            step_row(&lone, 1),
            None,
            "only Overview: nothing to step to"
        );
    }

    #[test]
    fn closing_a_plain_tab_shows_its_main_row_neighbour_not_a_hidden_window() {
        // Workspace [G=2, w1=10, A=1, w2=11, B=3]: the gateway's windows sit around plain tabs.
        let tabs = [2u64, 10, 1, 11, 3];
        let sessions = vec![session(2, &[(10, "1 a"), (11, "2 b")])];
        let last = std::collections::HashMap::new();
        let mk = |active: usize| build_rows(&tabs, active, &sessions);
        // A (index 2) is active: main row G, A, B; the neighbour on the right is B.
        assert_eq!(
            main_successor(&mk(2), &tabs, &sessions, &last, &[1]),
            Some(3)
        );
        // B at the end: the neighbour on the left is A.
        assert_eq!(
            main_successor(&mk(4), &tabs, &sessions, &last, &[3]),
            Some(1)
        );
        // A with B also closing: left is the session, shown at Overview, or at its last window.
        assert_eq!(
            main_successor(&mk(2), &tabs, &sessions, &last, &[1, 3]),
            Some(2)
        );
        let last = std::collections::HashMap::from([(2u64, 11u64)]);
        assert_eq!(
            main_successor(&mk(2), &tabs, &sessions, &last, &[1, 3]),
            Some(11)
        );
        // Not the active entry, or nothing left: no answer.
        assert_eq!(main_successor(&mk(2), &tabs, &sessions, &last, &[3]), None);
        assert_eq!(
            main_successor(&mk(2), &tabs, &sessions, &last, &[2, 1, 3]),
            None
        );
    }

    #[test]
    fn a_measured_area_follows_the_second_row_coming_and_going() {
        assert_eq!(corrected_height(642.5, 0.0, 26.0), 616.5);
        assert_eq!(corrected_height(616.5, 26.0, 0.0), 642.5);
        assert_eq!(corrected_height(500.0, 26.0, 26.0), 500.0);
        assert_eq!(
            corrected_height(10.0, 0.0, 26.0),
            1.0,
            "never below one pixel"
        );
    }

    #[test]
    fn clicking_a_session_shows_its_last_window_else_overview() {
        let s = session(2, &[(10, "1 a"), (11, "2 b")]);
        assert_eq!(landing(&s, Some(11)), 11);
        assert_eq!(landing(&s, None), 2);
        assert_eq!(landing(&s, Some(77)), 2, "a window that is gone");
    }

    #[test]
    fn a_session_keeps_its_colour_and_two_sessions_may_differ() {
        let a = session_identity("web-01", "c1", Some("main"), 2);
        assert_eq!(session_palette_index(&a), session_palette_index(&a));
        assert_eq!(
            session_palette_index(&a),
            session_palette_index(&session_identity("web-01", "c1", Some("main"), 40)),
            "the tab id is only used while the name is unknown"
        );
        let unnamed = session_identity("web-01", "c1", None, 2);
        assert_ne!(unnamed, session_identity("web-01", "c1", None, 3));
        // Fixed by the hash's definition, so it never changes between builds.
        assert_eq!(
            session_palette_index("x"),
            ((fnv1a("x") >> 32) % 6) as usize
        );
        let used: std::collections::HashSet<usize> = (0..200)
            .map(|i| session_palette_index(&format!("host{i}\u{1f}s{}", i * 7 + 1)))
            .collect();
        assert_eq!(used.len(), SESSION_PALETTE.len(), "every entry gets used");
    }

    #[test]
    fn a_session_colour_follows_host_and_name_and_a_rename_never_changes_it() {
        // Same host and session name from two different gateway tabs: the same colour.
        let (a, a_fixed) = settle_color("web-01", "c1", Some("main"), 2, None);
        let (b, b_fixed) = settle_color("web-01", "c1", Some("main"), 40, None);
        assert_eq!(a, b);
        assert!(a_fixed && b_fixed);
        // Name unknown at first: the tab-based fallback, not fixed; learning the name fixes it.
        let (early, early_fixed) = settle_color("web-01", "c1", None, 2, None);
        assert!(!early_fixed);
        let (learned, learned_fixed) =
            settle_color("web-01", "c1", Some("main"), 2, Some((early, early_fixed)));
        assert!(learned_fixed);
        assert_eq!(
            learned, a,
            "the same session as one that knew its name at attach"
        );
        // A rename afterwards leaves it alone, whatever the new name hashes to.
        for new_name in ["work", "build", "x", "y"] {
            assert_eq!(
                settle_color("web-01", "c1", Some(new_name), 2, Some((learned, true))),
                (learned, true)
            );
        }
        // An empty name is not a name.
        assert_eq!(
            settle_color("web-01", "c1", Some(""), 2, Some((early, false))),
            (early, false)
        );
    }

    #[test]
    fn one_label_and_session_name_on_two_connections_are_two_sessions_of_their_own_colour() {
        // Two bookmarks both titled "web", both running a session called "main".
        let a = connection_identity(Some(("web-a", 22)), None);
        let b = connection_identity(Some(("web-b", 22)), None);
        assert_ne!(a, b);
        assert_ne!(
            session_identity("web", &a, Some("main"), 2),
            session_identity("web", &b, Some("main"), 2)
        );
        // Across many connections the colours are not all one: the connection is hashed in.
        let colours: std::collections::HashSet<usize> = (0..40)
            .map(|i| settle_color("web", &format!("ssh:web-{i}:22"), Some("main"), 2, None).0)
            .collect();
        assert!(colours.len() > 1, "{colours:?}");
        // The same connection attached from another tab still gets the same colour.
        assert_eq!(
            settle_color("web", &a, Some("main"), 2, None),
            settle_color("web", &a, Some("main"), 40, None)
        );
    }

    #[test]
    fn a_connection_is_its_endpoint_else_its_address_else_nothing() {
        assert_eq!(
            connection_identity(Some(("Web-01", 22)), Some("t")),
            "ssh:web-01:22"
        );
        assert_eq!(connection_identity(None, Some("host:23")), "target:host:23");
        assert_eq!(connection_identity(None, None), "");
        assert_ne!(
            connection_identity(Some(("web", 22)), None),
            connection_identity(Some(("web", 2222)), None)
        );
    }

    #[test]
    fn edit_and_retry_to_the_same_host_or_saving_as_a_bookmark_keeps_the_colour() {
        // The key is the endpoint alone: the bookmark id (cleared by Edit and retry, set by Save
        // as bookmark) and the old open address are not inputs, so nothing can flip it.
        let before = connection_identity(Some(("web-01", 22)), Some("old@web-01"));
        let after_retry = connection_identity(Some(("web-01", 22)), Some("old@other"));
        assert_eq!(before, after_retry);
        let c = |k: &str| settle_color("web", k, Some("main"), 2, None);
        assert_eq!(c(&before), c(&after_retry));
        // Retried against another host it is another connection.
        assert_ne!(before, connection_identity(Some(("web-02", 22)), None));
    }

    #[test]
    fn the_second_row_has_one_height_rule_for_the_frame_and_the_sizing() {
        let none = build_rows(&TABS, 0, &one_session());
        assert_eq!(row_height(&none), 0.0, "a plain tab shown: no second row");
        let some = build_rows(&TABS, 2, &one_session());
        assert_eq!(row_height(&some), TMUX_ROW_HEIGHT);
        assert_eq!(row_height(&Rows::default()), 0.0);
        // The row came or went since the last frame: the old height is returned once.
        assert_eq!(row_height_change(0.0, TMUX_ROW_HEIGHT), Some(0.0));
        assert_eq!(
            row_height_change(TMUX_ROW_HEIGHT, 0.0),
            Some(TMUX_ROW_HEIGHT)
        );
        assert_eq!(row_height_change(TMUX_ROW_HEIGHT, TMUX_ROW_HEIGHT), None);
        assert_eq!(row_height_change(0.0, 0.0), None);
    }

    #[test]
    fn the_card_says_the_connection_state_and_no_counts() {
        assert_eq!(card_health(false, 0), "Connected");
        assert_eq!(card_health(false, 2), "Connected \u{00b7} 2 paused");
        assert_eq!(
            card_health(true, 0),
            "Connected \u{00b7} synchronizing tmux windows\u{2026}"
        );
        for s in [card_health(false, 0), card_health(true, 3)] {
            assert!(
                !s.contains("window,") && !s.contains("windows,") && !s.contains("pane"),
                "{s}"
            );
        }
    }

    #[test]
    fn the_card_title_is_the_title_of_the_session_list() {
        let mut s = one_session();
        s[0].title = "tmux@web \u{b7} work".into();
        let pane = s[0].gateway_pane;
        assert_eq!(card_title(&s, pane, "tmux@web"), "tmux@web \u{b7} work");
        assert_eq!(card_title(&s, PaneId::alloc(), "tmux@web"), "tmux@web");
        assert_eq!(card_title(&[], pane, "tmux@web"), "tmux@web");
    }

    #[test]
    fn a_session_is_never_drawn_in_a_label_or_private_colour() {
        let reserved: Vec<f32> = nekoterm_store::env_label::builtins()
            .iter()
            .map(|l| hue_of(l.color))
            .collect();
        assert_eq!(reserved.len(), 3);
        let purple = hue_of(crate::ui::tabs::private_purple());
        let apart = |a: f32, b: f32| {
            let d = (a - b).abs() % 360.0;
            d.min(360.0 - d)
        };
        for (i, &(_, sat)) in SESSION_PALETTE.iter().enumerate() {
            for dark in [true, false] {
                let c = session_color(i, dark);
                let saturated = sat > 0.3;
                if saturated {
                    for r in &reserved {
                        assert!(
                            apart(hue_of(c), *r) >= 25.0,
                            "entry {i} too near a label colour"
                        );
                    }
                    assert!(
                        apart(hue_of(c), purple) >= 30.0,
                        "entry {i} too near purple"
                    );
                }
                assert_ne!(c, crate::ui::tabs::private_purple());
            }
        }
        let all: std::collections::HashSet<_> = (0..SESSION_PALETTE.len())
            .map(|i| session_color(i, true))
            .collect();
        assert_eq!(all.len(), SESSION_PALETTE.len(), "six different colours");
    }

    #[test]
    fn the_title_is_tmux_at_host_and_names_the_session_only_to_tell_two_apart() {
        assert_eq!(session_title("web-01", Some("main"), false), "tmux@web-01");
        assert_eq!(session_title("web-01", None, false), "tmux@web-01");
        assert_eq!(
            session_title("ops@web-01", Some("main"), false),
            "tmux@web-01"
        );
        assert_eq!(
            session_title("web-01", Some("work"), true),
            "tmux@web-01 \u{b7} work"
        );
        assert_eq!(session_title("web-01", None, true), "tmux@web-01");
        assert_eq!(session_title("web-01", Some(""), true), "tmux@web-01");
        assert_eq!(host_of_label("a@b@host"), "host");
        assert_eq!(host_of_label("odd@"), "odd@");
        assert_eq!(host_of_label("local"), "local");
    }

    fn marked(tab_id: u64, label: &str, attention: bool, activity: Activity) -> WindowItem {
        WindowItem {
            tab_id,
            label: label.into(),
            attention,
            activity,
        }
    }

    #[test]
    fn two_gateways_in_one_tab_the_first_attached_owns_the_entry() {
        let mut first = session(2, &[(10, "1 a")]);
        first.title = "first".into();
        let mut second = session(2, &[(20, "1 b")]);
        second.title = "second".into();
        let other = session(7, &[(30, "1 c")]);
        // Attach order, not the order the candidates come in.
        let picked = pick_sessions(vec![(5, second), (3, first), (4, other)]);
        let titles: Vec<&str> = picked.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(titles, vec!["first", "main \u{b7} web-01 #7"]);
        // The second gateway's window is not hidden: it stays an ordinary tab of the main row.
        let tabs = [1u64, 2, 10, 20, 7, 30];
        let rows = build_rows(&tabs, 0, &picked);
        let ids: Vec<u64> = rows.main.iter().map(|e| tabs[e.tab_index]).collect();
        assert_eq!(ids, vec![1, 2, 20, 7]);
    }

    #[test]
    fn close_others_and_close_right_never_reach_a_sessions_windows() {
        let rows = build_rows(&TABS, 0, &one_session());
        let ids = main_tab_ids(&rows, &TABS);
        assert_eq!(ids, vec![1, 2, 3]);
        assert_eq!(
            menu_place(&rows, 1),
            Some((1, 3)),
            "the gateway: place 2 of 3"
        );
        assert_eq!(menu_place(&rows, 2), None, "a window is not in the row");
        assert_eq!(menu_place(&rows, 4), Some((2, 3)));
    }

    #[test]
    fn move_tab_steps_over_a_sessions_hidden_windows() {
        let rows = build_rows(&TABS, 0, &one_session());
        // Tab 1 (place 0) moves right past the session: to the session's workspace place.
        assert_eq!(move_target(&rows, 0, true), Some(1));
        // The session (place 1, windows after it) moves right past tab 3 (workspace place 4).
        assert_eq!(move_target(&rows, 1, true), Some(4));
        // Tab 3 moves left past the session to the session's place, not into its windows.
        assert_eq!(move_target(&rows, 4, false), Some(1));
        assert_eq!(move_target(&rows, 0, false), None, "the visible left end");
        assert_eq!(move_target(&rows, 4, true), None, "the visible right end");
        assert_eq!(move_target(&rows, 2, true), None, "a window is not a place");
    }

    #[test]
    fn closing_the_active_window_shows_a_neighbour_in_the_row_else_overview() {
        let s = vec![session(2, &[(10, "1 a"), (11, "2 b"), (12, "3 c")])];
        let tabs = [2u64, 10, 11, 12];
        let row = |active| build_rows(&tabs, active, &s).second.expect("row");
        assert_eq!(successor_after_close(&row(2), &[11]), Some(12), "the next");
        assert_eq!(
            successor_after_close(&row(3), &[12]),
            Some(11),
            "the last: the previous"
        );
        assert_eq!(successor_after_close(&row(1), &[10]), Some(11));
        assert_eq!(
            successor_after_close(&row(2), &[10, 11, 12]),
            Some(2),
            "every window closes: Overview"
        );
        assert_eq!(
            successor_after_close(&row(0), &[10]),
            None,
            "Overview is not closing"
        );
        assert_eq!(
            successor_after_close(&row(1), &[12]),
            None,
            "not the active tab"
        );
        let lone = vec![session(2, &[(10, "1 a")])];
        let r = build_rows(&[2, 10], 1, &lone).second.expect("row");
        assert_eq!(successor_after_close(&r, &[10]), Some(2));
    }

    #[test]
    fn the_entry_and_the_row_show_what_background_windows_have() {
        let own = (false, Activity::None);
        let w = [
            (false, Activity::Output),
            (true, Activity::None),
            (false, Activity::Bell),
        ];
        assert_eq!(merged_marks(own, &w), (true, Activity::Bell));
        assert_eq!(
            merged_marks((false, Activity::Output), &[]),
            (false, Activity::Output)
        );
        assert_eq!(
            merged_marks((true, Activity::None), &[]),
            (true, Activity::None)
        );
        assert_eq!(merged_marks(own, &[]), (false, Activity::None));
        // The row's items carry each window's own marks.
        let s = vec![Session {
            gateway_tab: 2,
            gateway_pane: PaneId::alloc(),
            title: "t".into(),
            color_index: 0,
            windows: vec![
                marked(10, "1 a", false, Activity::Bell),
                marked(11, "2 b", true, Activity::None),
            ],
        }];
        let row = build_rows(&[2, 10, 11], 0, &s).second.expect("row");
        assert_eq!(
            (row.items[1].attention, row.items[1].activity),
            (false, Activity::Bell)
        );
        assert_eq!(
            (row.items[2].attention, row.items[2].activity),
            (true, Activity::None)
        );
    }

    #[test]
    fn the_last_shown_tab_of_a_session_includes_overview_and_forgets_gone_sessions() {
        let s = one_session();
        let mut last = std::collections::HashMap::new();
        record_last(&mut last, &build_rows(&TABS, 2, &s), &TABS);
        assert_eq!(last.get(&2), Some(&10), "a window");
        record_last(&mut last, &build_rows(&TABS, 1, &s), &TABS);
        assert_eq!(last.get(&2), Some(&2), "Overview is remembered too");
        assert_eq!(landing(&s[0], last.get(&2).copied()), 2);
        record_last(&mut last, &build_rows(&TABS, 0, &s), &TABS);
        assert_eq!(last.get(&2), Some(&2), "a plain tab changes nothing");
        // The gateway tab went away.
        record_last(&mut last, &build_rows(&[1, 3], 0, &[]), &[1, 3]);
        assert!(last.is_empty());
    }

    #[test]
    fn a_docked_gateway_tab_takes_its_remembered_window_along() {
        let mut last = std::collections::HashMap::from([(2, 10)]);
        rekey_last(&mut last, 2, 5);
        assert_eq!(last.get(&5), Some(&10));
        assert!(!last.contains_key(&2));
        // The tab it went into has an entry already (its own gateway): that one stays.
        let mut last = std::collections::HashMap::from([(2, 10), (5, 20)]);
        rekey_last(&mut last, 2, 5);
        assert_eq!(last.get(&5), Some(&20));
        assert!(!last.contains_key(&2));
        // Nothing remembered, nothing made up; the same tab changes nothing.
        let mut last = std::collections::HashMap::from([(7, 1)]);
        rekey_last(&mut last, 2, 5);
        rekey_last(&mut last, 7, 7);
        assert_eq!(last, std::collections::HashMap::from([(7, 1)]));
    }

    #[test]
    fn windows_are_ordered_and_labelled_by_their_tmux_index() {
        // @7 has index 0, @3 has index 1: by index, not by id.
        let mut v = [(Some(1u32), 3u64), (Some(0), 7), (None, 5), (None, 4)];
        v.sort_by_key(|&(i, id)| window_sort_key(i, id));
        assert_eq!(
            v.map(|x| x.1),
            [7, 3, 4, 5],
            "unknown indexes come last, by id"
        );
        assert_eq!(window_label(Some(2), "logs"), "2 logs");
        assert_eq!(window_label(None, "logs"), "logs");
    }

    #[test]
    fn a_pane_is_sized_for_the_second_row_even_before_it_is_shown() {
        assert_eq!(
            tmux_pane_height(600.0, 26.0, 26.0),
            600.0,
            "the row is in the area"
        );
        assert_eq!(
            tmux_pane_height(600.0, 0.0, 26.0),
            574.0,
            "a plain tab is shown now"
        );
        assert_eq!(
            tmux_pane_height(10.0, 0.0, 26.0),
            1.0,
            "never below one pixel"
        );
    }
}
