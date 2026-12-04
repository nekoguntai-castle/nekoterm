//! The "Shared" chip of an SSH pane: how many tabs use its connection, which ones, and why.
//!
//! The pool counts leases, and a lease is a channel: a shell, a split, a Files pane, a port
//! forward. Two tabs with a Files pane each count as four there. What the user sees and can act
//! on is the tab, so the chip counts tabs and names them.
//!
//! Which tabs share a connection is not known to the pool (it has no tab labels) or to a pane
//! (it sees its own connection only). Each window's root publishes one [`Sharer`] per SSH pane
//! into the [`ShareRoster`] global when it draws; a pane reads it when it draws, in the same
//! frame. The pure rules (grouping by tab, the chip text, what the popover says, when the chip is
//! drawn) are plain functions with unit tests.

use gpui::{App, Global};
use std::collections::HashMap;

/// One SSH pane that is running on a live connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sharer {
    /// The connection it runs on (`LiveSshConn::conn_id`): equal for panes on one transport.
    pub conn: usize,
    /// The window and the tab strip entry the pane is in.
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
    pub(crate) fn publish(&mut self, window: u64, sharers: Vec<Sharer>) {
        if sharers.is_empty() {
            self.by_window.remove(&window);
        } else {
            self.by_window.insert(window, sharers);
        }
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
}

/// Publish this window's panes (replacing its earlier list).
pub(crate) fn publish(window: u64, sharers: Vec<Sharer>, cx: &mut App) {
    cx.default_global::<ShareRoster>().publish(window, sharers);
}

/// The tabs on connection `conn`, as pane `me` sees them.
pub(crate) fn tabs_for_view(conn: usize, me: u64, cx: &App) -> Vec<TabOnConn> {
    let live: Vec<u64> = cx
        .windows()
        .iter()
        .map(|w| w.window_id().as_u64())
        .collect();
    let all = cx
        .try_global::<ShareRoster>()
        .map(|r| r.sharers(&live))
        .unwrap_or_default();
    tabs_on(conn, me, &all)
}

/// One tab that uses a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TabOnConn {
    pub label: String,
    /// The tab of the pane that asks.
    pub this: bool,
}

/// The distinct tabs with a pane on `conn`, in roster order. Several panes of one tab (a split,
/// a Files pane) are one tab. `conn == 0` is "unknown" and matches nothing.
pub(crate) fn tabs_on(conn: usize, me: u64, roster: &[Sharer]) -> Vec<TabOnConn> {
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
        text: format!("Shared \u{b7} {n}"),
        tooltip: format!("Shared SSH connection: {n} tabs. Click to see which."),
        popover: Popover {
            title: format!("{n} tabs share this connection"),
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

/// The tab strip's tooltip line for a tab on a shared connection.
pub(crate) fn tab_tooltip_line(tabs: usize) -> Option<String> {
    (tabs > 1).then(|| format!("Shared SSH connection ({tabs} tabs)"))
}

/// The notice a pane shows when it joined a connection that was already open.
pub(crate) fn reuse_notice(reused: bool) -> Option<&'static str> {
    reused.then_some(
        "Reused an existing connection to this host. The Shared chip lists the tabs that use it.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(conn: usize, window: u64, tab: u64, view: u64, label: &str) -> Sharer {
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
            },
            TabOnConn {
                label: "b".into(),
                this: false,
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
                .starts_with("Reused an existing connection")
        );
    }
}
