//! The "Shared" chip of an SSH pane: how many tabs use its connection, which ones, and why.
//!
//! The pool counts leases, and a lease is a channel: a shell, a split, a Files pane, a port
//! forward. Two tabs with a Files pane each count as four there. What the user sees and can act
//! on is the tab, so the chip counts tabs and names them.
//!
//! Which tabs share a connection is not known to the pool (it has no tab labels) or to a pane
//! (it sees its own connection only). Each window's root publishes one [`Sharer`] per SSH pane
//! (tabs and docked Files panes) into one process-wide roster when something changes (a pane
//! event, a tab or dock change, a window closing; `Root::sync_share_roster`), then redraws the
//! other windows. Draw code only reads it. A pane is listed under one window: publishing a pane
//! takes it out of every other window's list. The pure rules (grouping by tab, the chip text,
//! what the popover says, when the chip is drawn, whether another pane still uses a connection)
//! are plain functions with unit tests.

use gpui::{App, Global};
use std::collections::HashMap;

/// One SSH pane that is running on a live connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sharer {
    /// The connection it runs on (`LiveSshConn::conn_id`, never reused): equal for panes on one
    /// transport.
    pub conn: u64,
    /// The window and the tab strip entry the pane is in (a docked pane has a tab number of its
    /// own, apart from every real tab).
    pub window: u64,
    pub tab: u64,
    /// The pane's view entity.
    pub view: u64,
    /// The tab's label on the strip.
    pub label: String,
}

/// What every window's root last published.
#[derive(Default)]
pub(crate) struct ShareRoster {
    by_window: HashMap<u64, Vec<Sharer>>,
}

impl Global for ShareRoster {}

impl ShareRoster {
    /// Replace `window`'s list. A pane listed here is taken out of every other window's list (a
    /// tab moved between windows is listed by the window that has it now).
    pub(crate) fn publish(&mut self, window: u64, sharers: Vec<Sharer>) {
        let views: Vec<u64> = sharers.iter().map(|s| s.view).collect();
        for (w, list) in self.by_window.iter_mut() {
            if *w != window {
                list.retain(|s| !views.contains(&s.view));
            }
        }
        self.by_window.retain(|_, l| !l.is_empty());
        if sharers.is_empty() {
            self.by_window.remove(&window);
        } else {
            self.by_window.insert(window, sharers);
        }
    }

    pub(crate) fn forget(&mut self, window: u64) {
        self.by_window.remove(&window);
    }

    /// Every published pane of the windows in `live` (a closed window's entry is stale).
    pub(crate) fn sharers(&self, live: &[u64]) -> Vec<Sharer> {
        let mut windows: Vec<_> = self
            .by_window
            .iter()
            .filter(|(w, _)| live.contains(w))
            .collect();
        windows.sort_by_key(|(w, _)| **w);
        windows
            .into_iter()
            .flat_map(|(_, v)| v.iter().cloned())
            .collect()
    }

    /// Count distinct `(window, tab)` pairs on `conn` across `live` windows without cloning any
    /// `Sharer` or `String`, and report whether any of them is a docked panel (`DOCK_BIT`).
    /// Matches `(tabs_on(conn, _, &self.sharers(live)).len(), tabs.iter().any(|t| t.docked))`.
    pub(crate) fn tab_summary_for_conn(&self, conn: u64, live: &[u64]) -> (usize, bool) {
        if conn == 0 {
            return (0, false);
        }
        let mut small = [(0u64, 0u64); 8];
        let mut small_len = 0usize;
        let mut overflow: Vec<(u64, u64)> = Vec::new();
        let mut has_docked = false;
        for (w, list) in &self.by_window {
            if !live.contains(w) {
                continue;
            }
            for s in list {
                if s.conn != conn {
                    continue;
                }
                let key = (s.window, s.tab);
                if small[..small_len].contains(&key) || overflow.contains(&key) {
                    continue;
                }
                if small_len < small.len() {
                    small[small_len] = key;
                    small_len += 1;
                } else {
                    overflow.push(key);
                }
                has_docked |= s.tab & DOCK_BIT != 0;
            }
        }
        (small_len + overflow.len(), has_docked)
    }

    /// Count distinct `(window, tab)` pairs on `conn` across `live` windows without cloning any
    /// `Sharer` or `String`. Matches `tabs_on(conn, _, &self.sharers(live)).len()`.
    pub(crate) fn tab_count_for_conn(&self, conn: u64, live: &[u64]) -> usize {
        self.tab_summary_for_conn(conn, live).0
    }
}

/// Publish this window's panes (replacing its earlier list). True when that changed anything.
pub(crate) fn publish(window: u64, sharers: Vec<Sharer>, cx: &mut App) -> bool {
    let r = cx.default_global::<ShareRoster>();
    let before = r.by_window.clone();
    r.publish(window, sharers);
    r.by_window != before
}

/// A window is gone: its panes are not listed any more.
pub(crate) fn forget_window(window: u64, cx: &mut App) {
    cx.default_global::<ShareRoster>().forget(window);
}

/// The ids of the open windows.
pub(crate) fn live_windows(cx: &App) -> Vec<u64> {
    cx.windows()
        .iter()
        .map(|w| w.window_id().as_u64())
        .collect()
}

/// Every published pane of the open windows.
fn live_sharers(cx: &App) -> Vec<Sharer> {
    let live = live_windows(cx);
    cx.try_global::<ShareRoster>()
        .map(|r| r.sharers(&live))
        .unwrap_or_default()
}

/// Count distinct tabs on `conn` across the pre-collected `live` windows without cloning.
pub(crate) fn tab_count_for_conn_in(conn: u64, live: &[u64], cx: &App) -> usize {
    cx.try_global::<ShareRoster>()
        .map_or(0, |r| r.tab_count_for_conn(conn, live))
}

/// Count distinct tabs on `conn` across open windows and whether any is a docked panel, without
/// cloning any `Sharer` or `String`.
pub(crate) fn tab_summary_for_view(conn: u64, cx: &App) -> (usize, bool) {
    let live = live_windows(cx);
    cx.try_global::<ShareRoster>()
        .map_or((0, false), |r| r.tab_summary_for_conn(conn, &live))
}

/// The chip label text for `n` sharing tabs.
pub(crate) fn chip_text(n: usize) -> String {
    format!("Shared \u{b7} {n}")
}

/// The chip tooltip text for `n` sharing tabs (and whether a docked panel is included).
pub(crate) fn chip_tooltip(n: usize, has_docked: bool) -> String {
    let noun = if has_docked {
        "tabs and panels"
    } else {
        "tabs"
    };
    format!("Shared SSH connection: {n} {noun}. Click to see which.")
}

/// The tabs on connection `conn`, as pane `me` sees them.
pub(crate) fn tabs_for_view(conn: u64, me: u64, cx: &App) -> Vec<TabOnConn> {
    tabs_on(conn, me, &live_sharers(cx))
}

/// Other panes of `me`'s own tab on `conn` (open windows only).
pub(crate) fn siblings_for_view(conn: u64, me: u64, cx: &App) -> usize {
    siblings_in_tab(conn, me, &live_sharers(cx))
}
/// One tab that uses a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TabOnConn {
    pub label: String,
    /// The tab of the pane that asks.
    pub this: bool,
    /// The docked Files panel, not a tab on the strip.
    pub docked: bool,
}

/// The bit that marks a docked pane's own "tab number" (see [`Sharer::tab`]).
pub(crate) const DOCK_BIT: u64 = 1 << 63;

/// What the sharers are called: "tabs" when all are tabs, "tabs and panels" when the docked Files
/// panel is one of them (the panel is not on the tab strip, so "2 tabs" would be wrong).
pub(crate) fn sharers_noun(tabs: &[TabOnConn]) -> &'static str {
    if tabs.iter().any(|t| t.docked) {
        "tabs and panels"
    } else {
        "tabs"
    }
}

/// The distinct tabs with a pane on `conn`, in roster order. Several panes of one tab (a split,
/// a Files pane) are one tab. `conn == 0` is "unknown" and matches nothing.
pub(crate) fn tabs_on(conn: u64, me: u64, roster: &[Sharer]) -> Vec<TabOnConn> {
    if conn == 0 {
        return Vec::new();
    }
    let mut seen: Vec<(u64, u64)> = Vec::new();
    let mut out: Vec<TabOnConn> = Vec::new();
    for s in roster.iter().filter(|s| s.conn == conn) {
        let key = (s.window, s.tab);
        match seen.iter().position(|k| *k == key) {
            Some(i) => out[i].this |= s.view == me,
            None => {
                seen.push(key);
                out.push(TabOnConn {
                    label: s.label.clone(),
                    this: s.view == me,
                    docked: s.tab & DOCK_BIT != 0,
                });
            }
        }
    }
    out
}

/// Whether the chip is drawn. Always for a Files pane too. Not while the "Save password" offer
/// shows: that bar spans the bottom edge the chip sits on and the chip would cover its button;
/// the offer goes by itself in two minutes and the tab's tooltip still says it.
pub(crate) fn chip_visible(running: bool, offer_showing: bool, tabs: usize) -> bool {
    running && !offer_showing && tabs > 1
}

/// What the chip and its popover say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Chip {
    pub text: String,
    pub tooltip: String,
    pub popover: Popover,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Popover {
    pub title: String,
    pub reason: String,
    pub tabs: Vec<String>,
    /// Shown when the setting is off while tabs still share.
    pub sharing_off: Option<String>,
    pub tunnels_heading: Option<String>,
    pub tunnels: Vec<String>,
    /// The action's label.
    pub action: String,
}

/// Tunnel lines shown in the popover at most.
const TUNNELS_SHOWN: usize = 6;

pub(crate) const SHARING_OFF_NOTE: &str = "Connection sharing is now off in Settings. Tabs that already share this connection keep it until they are closed; new tabs open their own.";

pub(crate) const REASON: &str =
    "These tabs have the same host, user and sign-in details, so they use one SSH connection.";

/// The chip for a pane, or `None` when fewer than two tabs use its connection. `tunnels` are the
/// forwarded ports of the connection, one line each; the connection does not record which tab
/// opened which.
pub(crate) fn chip(
    tabs: &[TabOnConn],
    sharing_setting_on: bool,
    tunnels: &[String],
) -> Option<Chip> {
    let n = tabs.len();
    if n < 2 {
        return None;
    }
    let noun = sharers_noun(tabs);
    let mut lines = Vec::new();
    for t in tabs {
        lines.push(if t.this {
            format!("{} (this tab)", t.label)
        } else {
            t.label.clone()
        });
    }
    let mut shown: Vec<String> = tunnels.iter().take(TUNNELS_SHOWN).cloned().collect();
    if tunnels.len() > TUNNELS_SHOWN {
        shown.push(format!("and {} more", tunnels.len() - TUNNELS_SHOWN));
    }
    Some(Chip {
        text: chip_text(n),
        tooltip: chip_tooltip(n, tabs.iter().any(|t| t.docked)),
        popover: Popover {
            title: format!("{n} {noun} share this connection"),
            reason: REASON.to_string(),
            tabs: lines,
            sharing_off: (!sharing_setting_on).then(|| SHARING_OFF_NOTE.to_string()),
            tunnels_heading: (!tunnels.is_empty())
                .then(|| "Forwarded ports on this connection (all tabs)".to_string()),
            tunnels: shown,
            action: "Use a separate connection".to_string(),
        },
    })
}

/// Does the "reused an existing connection" notice apply? Not when the pane took the connection
/// of its own tab (a split, a Files pane): that is not news.
pub(crate) fn told_reused(reused: bool, borrowed_from_own_tab: bool) -> bool {
    reused && !borrowed_from_own_tab
}

/// Other panes of `me`'s own tab that run on `conn` (they stay on it when `me` leaves).
pub(crate) fn siblings_in_tab(conn: u64, me: u64, roster: &[Sharer]) -> usize {
    let Some(mine) = roster.iter().find(|s| s.conn == conn && s.view == me) else {
        return 0;
    };
    roster
        .iter()
        .filter(|s| s.conn == conn && s.view != me && s.window == mine.window && s.tab == mine.tab)
        .count()
}

/// What the "Use a separate connection" question says.
pub(crate) fn separate_question(title: &str, siblings: usize) -> String {
    let mut m = format!(
        "\"{title}\" will end its session and reconnect on its own SSH connection. Tunnels belong to the shared connection: they stay with the other tabs using it (they close only if this is the last one). This pane's bookmark forwards start again on the new connection, and a port still held there may not bind."
    );
    if siblings > 0 {
        m.push_str(
            " Only this pane moves: the other panes of this tab on that connection stay on it.",
        );
    }
    m
}

/// The tab strip's tooltip line for a tab on a shared connection.
pub(crate) fn tab_tooltip_line(tabs: usize) -> Option<String> {
    (tabs > 1).then(|| format!("Shared SSH connection ({tabs} tabs)"))
}

/// How long [`reuse_notice`] stays.
pub(crate) const REUSE_NOTICE_FOR: std::time::Duration = std::time::Duration::from_secs(5);

/// The notice a pane shows when it joined a connection that was already open: one short line, so
/// it fits a narrow pane without covering a second row of the terminal.
pub(crate) fn reuse_notice(reused: bool) -> Option<&'static str> {
    reused.then_some("Shared connection reused.")
}

/// The connections whose "reused" notice was already shown. The Shared chip says the rest, so
/// each connection is told about once (not once per new pane).
pub(crate) struct ReuseTold<K>(std::collections::HashSet<K>);

impl<K> Default for ReuseTold<K> {
    fn default() -> Self {
        ReuseTold(std::collections::HashSet::new())
    }
}

impl<K: std::hash::Hash + Eq> ReuseTold<K> {
    /// The notice for a pane that joined connection `key`, or None when it does not apply or the
    /// connection was already announced.
    pub(crate) fn notice(&mut self, reused: bool, key: K) -> Option<&'static str> {
        let n = reuse_notice(reused)?;
        self.0.insert(key).then_some(n)
    }

    /// The connection ended (or a fresh one took its place): its next joiner is told again.
    pub(crate) fn forget(&mut self, key: &K) {
        self.0.remove(key);
    }
}

/// The app-wide list of announced connections.
#[derive(Default)]
pub(crate) struct ReuseToldGlobal(pub ReuseTold<nekoterm_core::ssh::SshShareKey>);

impl Global for ReuseToldGlobal {}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(conn: u64, window: u64, tab: u64, view: u64, label: &str) -> Sharer {
        Sharer {
            conn,
            window,
            tab,
            view,
            label: label.to_string(),
        }
    }

    #[test]
    fn the_chip_counts_tabs_not_channels() {
        // Two tabs; the first has a split and a Files pane on the same connection: four panes,
        // and (with their shells, SFTP clients and forwards) many more leases. Still two tabs.
        let roster = [
            s(7, 1, 10, 100, "web"),
            s(7, 1, 10, 101, "web"),
            s(7, 1, 10, 102, "web"),
            s(7, 1, 11, 200, "web (2)"),
            s(9, 1, 12, 300, "db"),
        ];
        let tabs = tabs_on(7, 200, &roster);
        assert_eq!(tabs.len(), 2);
        let c = chip(&tabs, true, &[]).expect("two tabs show the chip");
        assert_eq!(c.text, "Shared \u{b7} 2");
        // The old reading, a lease per channel, would have said 4 or more.
        assert_ne!(c.text, "Shared \u{b7} 4");
    }

    #[test]
    fn one_tab_with_many_panes_is_not_shared() {
        let roster = [s(7, 1, 10, 100, "web"), s(7, 1, 10, 101, "web")];
        let tabs = tabs_on(7, 100, &roster);
        assert_eq!(tabs.len(), 1);
        assert!(chip(&tabs, true, &[]).is_none());
        assert!(!chip_visible(true, false, tabs.len()));
    }

    #[test]
    fn the_same_tab_id_in_two_windows_is_two_tabs_and_unknown_matches_nothing() {
        let roster = [
            s(7, 1, 1, 100, "a"),
            s(7, 2, 1, 200, "b"),
            s(0, 1, 2, 300, "c"),
        ];
        assert_eq!(tabs_on(7, 100, &roster).len(), 2);
        assert!(tabs_on(0, 300, &roster).is_empty());
    }

    #[test]
    fn the_popover_names_tabs_marks_this_one_and_says_why() {
        let roster = [s(7, 1, 10, 100, "web"), s(7, 1, 11, 200, "logs")];
        let tabs = tabs_on(7, 200, &roster);
        let c = chip(&tabs, true, &[]).unwrap();
        assert_eq!(c.popover.tabs, vec!["web", "logs (this tab)"]);
        assert!(c.popover.reason.contains("same host, user and sign-in"));
        assert_eq!(c.popover.action, "Use a separate connection");
        assert!(c.popover.sharing_off.is_none());
        assert!(c.popover.tunnels_heading.is_none() && c.popover.tunnels.is_empty());
        assert!(c.tooltip.contains("2 tabs"));
    }

    #[test]
    fn tunnels_are_labelled_as_on_the_connection_and_capped() {
        let tabs = vec![
            TabOnConn {
                label: "a".into(),
                this: true,
                docked: false,
            },
            TabOnConn {
                label: "b".into(),
                this: false,
                docked: false,
            },
        ];
        let lines: Vec<String> = (0..9).map(|i| format!("L 127.0.0.1:{i}")).collect();
        let c = chip(&tabs, true, &lines).unwrap();
        assert!(
            c.popover
                .tunnels_heading
                .as_deref()
                .unwrap()
                .contains("on this connection")
        );
        assert_eq!(c.popover.tunnels.len(), TUNNELS_SHOWN + 1);
        assert_eq!(c.popover.tunnels.last().unwrap(), "and 3 more");
    }

    #[test]
    fn sharing_off_keeps_the_chip_and_says_tabs_keep_their_connection() {
        let roster = [s(7, 1, 10, 100, "web"), s(7, 1, 11, 200, "logs")];
        let tabs = tabs_on(7, 100, &roster);
        let on = chip(&tabs, true, &[]).unwrap();
        let off = chip(&tabs, false, &[]).unwrap();
        // The tabs still share: the chip and the list do not change.
        assert_eq!(on.text, off.text);
        assert_eq!(on.popover.tabs, off.popover.tabs);
        let note = off.popover.sharing_off.expect("the off state is explained");
        assert!(note.contains("keep it until they are closed"));
        assert!(!note.contains("nothing changed"));
    }

    #[test]
    fn the_chip_shows_in_files_panes_but_not_under_a_save_offer() {
        assert!(chip_visible(true, false, 2));
        assert!(!chip_visible(true, true, 2), "the offer bar owns the edge");
        assert!(!chip_visible(false, false, 2), "only a running pane");
        assert!(!chip_visible(true, false, 1));
    }

    #[test]
    fn the_roster_forgets_closed_windows_and_replaces_a_windows_list() {
        let mut r = ShareRoster::default();
        r.publish(1, vec![s(7, 1, 1, 10, "a")]);
        r.publish(2, vec![s(7, 2, 1, 20, "b")]);
        assert_eq!(r.sharers(&[1, 2]).len(), 2);
        assert_eq!(r.sharers(&[2]).len(), 1, "window 1 is closed");
        r.publish(2, vec![]);
        assert!(r.sharers(&[1, 2]).iter().all(|x| x.window == 1));
        r.publish(1, vec![s(7, 1, 1, 10, "a2")]);
        assert_eq!(r.sharers(&[1])[0].label, "a2");
    }

    #[test]
    fn the_tab_tooltip_and_the_reuse_notice() {
        assert_eq!(tab_tooltip_line(1), None);
        assert_eq!(
            tab_tooltip_line(3).as_deref(),
            Some("Shared SSH connection (3 tabs)")
        );
        assert!(reuse_notice(false).is_none());
        assert!(
            reuse_notice(true)
                .unwrap()
                .starts_with("Shared connection reused")
        );
    }

    #[test]
    fn a_pane_is_listed_under_one_window_after_a_tab_moves() {
        let mut r = ShareRoster::default();
        r.publish(1, vec![s(7, 1, 1, 10, "a"), s(7, 1, 2, 20, "b")]);
        // Tab "a" is torn off into window 2: window 2 publishes it.
        r.publish(2, vec![s(7, 2, 1, 10, "a")]);
        let all = r.sharers(&[1, 2]);
        assert_eq!(all.iter().filter(|x| x.view == 10).count(), 1);
        assert_eq!(tabs_on(7, 20, &all).len(), 2, "two tabs, not three entries");
        // A closed window's panes go away.
        r.forget(2);
        assert_eq!(r.sharers(&[1, 2]).len(), 1);
    }

    #[test]
    fn a_docked_panel_is_not_called_a_tab_in_the_chip_text() {
        let dock_tab = DOCK_BIT;
        let roster = vec![
            s(7, 1, 1, 10, "a"),
            s(7, 1, dock_tab | 5, 50, "Files panel"),
        ];
        let tabs = tabs_on(7, 10, &roster);
        assert_eq!(sharers_noun(&tabs), "tabs and panels");
        let c = chip(&tabs, true, &[]).unwrap();
        assert!(
            c.popover.title.starts_with("2 tabs and panels"),
            "{}",
            c.popover.title
        );
        assert!(c.tooltip.contains("2 tabs and panels"));
        let two_tabs = tabs_on(7, 10, &[s(7, 1, 1, 10, "a"), s(7, 1, 2, 20, "b")]);
        assert_eq!(sharers_noun(&two_tabs), "tabs");
    }

    #[test]
    fn a_docked_files_pane_counts_with_the_tab_it_shares_with() {
        let dock_tab = 1u64 << 63;
        let roster = [
            s(7, 1, 1, 10, "web"),
            s(7, 1, dock_tab | 5, 50, "Files panel"),
        ];
        let from_dock = tabs_on(7, 50, &roster);
        assert_eq!(from_dock.len(), 2);
        assert_eq!(
            from_dock.iter().filter(|t| t.this).count(),
            1,
            "only the dock is this"
        );
        assert!(from_dock.iter().find(|t| t.this).unwrap().label == "Files panel");
        assert!(chip(&from_dock, true, &[]).is_some());
    }

    #[test]
    fn the_reuse_notice_is_one_short_line_and_shown_once_per_connection() {
        let n = reuse_notice(true).unwrap();
        assert!(n.chars().count() <= 30 && !n.contains('\n'), "{n}");
        let mut told = ReuseTold::default();
        assert_eq!(told.notice(true, 7u32), Some(n), "the first pane is told");
        assert_eq!(told.notice(true, 7u32), None, "a new pane on it is not");
        assert_eq!(told.notice(true, 8u32), Some(n), "another connection is");
        assert_eq!(told.notice(false, 9u32), None, "not reused: nothing to say");
        assert_eq!(
            told.notice(true, 9u32),
            Some(n),
            "and that did not use up 9"
        );
        // The connection ended: the next pane that joins one with that key is told again.
        told.forget(&7u32);
        assert_eq!(told.notice(true, 7u32), Some(n), "told, ended, told again");
        assert_eq!(told.notice(true, 7u32), None);
    }

    #[test]
    fn the_reuse_notice_is_for_another_tabs_connection_only() {
        assert!(told_reused(true, false));
        assert!(
            !told_reused(true, true),
            "a split or Files pane of the same tab"
        );
        assert!(!told_reused(false, false));
    }

    #[test]
    fn the_separate_question_says_when_siblings_stay() {
        let roster = [
            s(7, 1, 1, 10, "web"),
            s(7, 1, 1, 11, "web"),
            s(7, 1, 2, 20, "logs"),
        ];
        assert_eq!(siblings_in_tab(7, 10, &roster), 1);
        assert_eq!(siblings_in_tab(7, 20, &roster), 0);
        assert_eq!(siblings_in_tab(7, 99, &roster), 0);
        assert!(separate_question("web", 1).contains("Only this pane moves"));
        assert!(!separate_question("logs", 0).contains("Only this pane"));
        assert!(separate_question("logs", 0).contains("they stay with the other tabs using it"));
    }

    #[test]
    fn fast_tab_count_and_summary_match_tabs_on_across_edge_cases() {
        let mut r = ShareRoster::default();
        // Empty roster
        assert_eq!(r.tab_count_for_conn(7, &[1, 2]), 0);
        assert_eq!(r.tab_summary_for_conn(7, &[1, 2]), (0, false));

        // Multiple panes in the same tab, multiple windows, same tab id across windows,
        // unknown conn 0, closed window, docked panel, and > 8 distinct tabs (spilling overflow).
        let mut w1 = vec![
            s(7, 1, 1, 100, "web"),
            s(7, 1, 1, 101, "web"),
            s(7, 1, 2, 102, "logs"),
            s(0, 1, 3, 103, "unknown"),
            s(9, 1, 4, 104, "other"),
        ];
        // Add 10 more distinct tabs on conn 11 to test small-buffer overflow (> 8).
        for i in 0..10u64 {
            w1.push(s(11, 1, 100 + i, 500 + i, &format!("t{i}")));
            // Duplicate pane in the same tab
            w1.push(s(11, 1, 100 + i, 600 + i, &format!("t{i}")));
        }
        r.publish(1, w1);
        r.publish(
            2,
            vec![
                s(7, 2, 1, 200, "win2-same-tab-id"),
                s(7, 2, DOCK_BIT | 5, 201, "Files panel"),
                s(11, 2, 100, 700, "win2-t0"),
            ],
        );
        r.publish(3, vec![s(7, 3, 9, 300, "closed-win")]);

        for live in [
            &[][..],
            &[1][..],
            &[2][..],
            &[1, 2][..],
            &[1, 2, 3][..],
            &[99][..],
        ] {
            let flat = r.sharers(live);
            for conn in [0u64, 7, 9, 11, 42] {
                for me in [0u64, 100, 201, 999] {
                    let expected = tabs_on(conn, me, &flat);
                    let expected_docked = expected.iter().any(|t| t.docked);
                    assert_eq!(
                        r.tab_count_for_conn(conn, live),
                        expected.len(),
                        "count mismatch for conn={conn} me={me} live={live:?}"
                    );
                    assert_eq!(
                        r.tab_summary_for_conn(conn, live),
                        (expected.len(), expected_docked),
                        "summary mismatch for conn={conn} me={me} live={live:?}"
                    );
                    if let Some(c) = chip(&expected, true, &[]) {
                        assert_eq!(c.text, chip_text(expected.len()));
                        assert_eq!(c.tooltip, chip_tooltip(expected.len(), expected_docked));
                    }
                }
            }
        }
    }
}
