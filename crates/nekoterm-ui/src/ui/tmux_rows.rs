//! The two tab rows of a tmux session.
//!
//! A `tmux -CC` session is ONE entry in the main tab row (its gateway tab, titled with the session
//! and host, with a "tmux" badge and the number of windows). Its windows are ordinary tabs of the
//! workspace (so each keeps its own panes and size) but are not drawn in the main row: while the
//! active tab belongs to a session, a second row under the main row lists "Overview" (the gateway
//! tab itself), one item per tmux window and a "+" that makes a new window.
//!
//! Everything that decides what is shown is a pure function of the workspace's tab ids, the active
//! tab and the sessions, so it is tested without a window (`build_rows`). The colour of a session
//! (a strip along the top of its main-row tab and along the top of its second row) is one palette
//! index worked out once per session; both strips take their colour from that index.

use crate::tab_mark::{fnv1a, hsl};
use crate::ui::palette::{Palette, hsla};
use crate::ui::tabs::{TMUX_ROW_HEIGHT, TMUX_STRIP_HEIGHT};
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

/// The palette entry a session identity gets: a stable hash (the same in every run), so the colour
/// never changes while the session lives.
pub fn session_palette_index(identity: &str) -> usize {
    // The high half: FNV-1a's lowest bits only follow how many odd bytes there are.
    ((fnv1a(identity) >> 32) % SESSION_PALETTE.len() as u64) as usize
}

/// A palette entry as drawn on a dark or a light theme.
pub fn session_color(index: usize, dark_theme: bool) -> Color {
    let (hue, sat) = SESSION_PALETTE[index % SESSION_PALETTE.len()];
    hsl(hue, sat, if dark_theme { 0.60 } else { 0.40 })
}

/// What a session is told apart by: the gateway's host and the session name; the gateway tab's id
/// while the name is not known yet.
pub fn session_identity(host: &str, name: Option<&str>, gateway_tab: u64) -> String {
    match name {
        Some(n) if !n.is_empty() => format!("{host}\u{1f}{n}"),
        _ => format!("{host}\u{1f}#{gateway_tab}"),
    }
}

/// The main-row title of a session: "<session> \u{b7} <host>", else the gateway's own title.
pub fn session_title(host: &str, name: Option<&str>, fallback: &str) -> String {
    match name {
        Some(n) if !n.is_empty() => format!("{n} \u{b7} {host}"),
        _ => fallback.to_string(),
    }
}

/// One tmux window of a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowItem {
    pub tab_id: u64,
    pub label: String,
}

/// One attached tmux session: its gateway tab and its windows (each already a tab of the
/// workspace), in tmux order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub gateway_tab: u64,
    pub title: String,
    pub identity: String,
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
}

/// The second row of the active session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecondRow {
    pub gateway_tab: u64,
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
                .map(|_| (session_palette_index(&s.identity), s))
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
            }];
            items.extend(s.windows.iter().map(|w| RowItem {
                tab_id: w.tab_id,
                label: w.label.clone(),
                kind: ItemKind::Window,
            }));
            let active_item = items.iter().position(|it| it.tab_id == active_id);
            rows.second = active_item.map(|active| SecondRow {
                gateway_tab: s.gateway_tab,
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

/// The second row, drawn under the main row. `strip` is the session's colour (the same value the
/// main-row entry's strip has).
pub fn second_row_view(
    row: &SecondRow,
    strip: Color,
    p: &Palette,
    on_select: impl Fn(u64, &mut Window, &mut App) + Clone + 'static,
    on_close: impl Fn(u64, &mut Window, &mut App) + Clone + 'static,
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
        .overflow_x_scroll();
    for (i, it) in row.items.iter().enumerate() {
        let is_active = i == row.active;
        let tid = it.tab_id;
        let (sel, close) = (on_select.clone(), on_close.clone());
        let mut item = div()
            .id(("tmux-row-item", tid))
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .flex_none()
            .h_full()
            .px_3()
            .max_w(px(220.0))
            .text_size(px(12.0))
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
            .on_click(move |_: &ClickEvent, w, cx| sel(tid, w, cx))
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(it.label.clone()),
            );
        if it.kind == ItemKind::Window {
            item = item.child(
                div()
                    .id(("tmux-row-close", tid))
                    .flex_none()
                    .px_1()
                    .rounded_sm()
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
        items = items.child(item);
    }
    items = items.child(
        div()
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
            }),
    );
    div()
        .id("tmux-row")
        .relative()
        .flex()
        .flex_row()
        .w_full()
        .h(px(TMUX_ROW_HEIGHT))
        .flex_none()
        .pt(px(TMUX_STRIP_HEIGHT))
        .bg(p.chrome(p.panel))
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .h(px(TMUX_STRIP_HEIGHT))
                .bg(hsla(strip)),
        )
        .child(items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tab_mark::hue_of;

    fn win(tab_id: u64, label: &str) -> WindowItem {
        WindowItem {
            tab_id,
            label: label.into(),
        }
    }

    fn session(gateway_tab: u64, windows: &[(u64, &str)]) -> Session {
        Session {
            gateway_tab,
            title: format!("main \u{b7} web-01 #{gateway_tab}"),
            identity: session_identity("web-01", Some("main"), gateway_tab),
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
    fn the_main_row_strip_and_the_second_row_strip_have_the_same_colour() {
        let s = one_session();
        let rows = build_rows(&TABS, 2, &s);
        let parent = rows.main[1].session.as_ref().expect("badge").color_index;
        let strip = rows.second.as_ref().expect("row").color_index;
        assert_eq!(parent, strip);
        assert_eq!(parent, session_palette_index(&s[0].identity));
        for dark in [true, false] {
            assert_eq!(session_color(parent, dark), session_color(strip, dark));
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
    fn clicking_a_session_shows_its_last_window_else_overview() {
        let s = session(2, &[(10, "1 a"), (11, "2 b")]);
        assert_eq!(landing(&s, Some(11)), 11);
        assert_eq!(landing(&s, None), 2);
        assert_eq!(landing(&s, Some(77)), 2, "a window that is gone");
    }

    #[test]
    fn a_session_keeps_its_colour_and_two_sessions_may_differ() {
        let a = session_identity("web-01", Some("main"), 2);
        assert_eq!(session_palette_index(&a), session_palette_index(&a));
        assert_eq!(
            session_palette_index(&a),
            session_palette_index(&session_identity("web-01", Some("main"), 40)),
            "the tab id is only used while the name is unknown"
        );
        let unnamed = session_identity("web-01", None, 2);
        assert_ne!(unnamed, session_identity("web-01", None, 3));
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
    fn the_title_is_session_and_host_when_the_name_is_known() {
        assert_eq!(
            session_title("web-01", Some("main"), "tmux gateway \u{b7} web-01"),
            "main \u{b7} web-01"
        );
        assert_eq!(
            session_title("web-01", None, "tmux gateway \u{b7} web-01"),
            "tmux gateway \u{b7} web-01"
        );
        assert_eq!(
            session_title("web-01", Some(""), "tmux gateway \u{b7} web-01"),
            "tmux gateway \u{b7} web-01"
        );
    }
}
