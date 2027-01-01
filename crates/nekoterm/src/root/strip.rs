//! The root's side of the transfer strips (`transfer_strip`, `transfer_strip_view`): what the
//! window's transfers are and where each belongs, what the Server list shows now, the route a
//! docked browser's own starts take, and the count on the rail.

use super::*;
use crate::left_panel::{View, Which};
use crate::transfer_strip::{
    LocalStripAt, Owner, Placement, ServerShown, StripList, StripRoute, Unfocused, inband_route,
    local_strip_at,
};
use crate::transfer_strip_view::{StripData, StripLook, StripRow, TransferStrip};
use crate::ui::flex::LayoutExt;

/// The strips' key for a transfer: its ledger id, unique in the profile; a transfer kept out of
/// the ledger (a private connection) has a number only unique in its own browser's queue or
/// terminal, so the owner's number is added (two private browsers both have a transfer 1).
fn strip_key(id: &str, owner: u64) -> String {
    if id.starts_with("sftp-live:") || id.starts_with("inband-live:") {
        format!("{id}@{owner}")
    } else {
        id.to_string()
    }
}

/// The window's strip data and the two strips drawn from it.
pub(crate) struct Strips {
    pub data: Entity<StripData>,
    local: Entity<TransferStrip>,
    server: Entity<TransferStrip>,
    /// The one strip under This computer and Server side by side (`Root::merged_strip_el`).
    pub(super) both: Entity<TransferStrip>,
}

impl Strips {
    pub fn new(cx: &mut Context<Root>) -> Strips {
        let root = cx.weak_entity();
        let data = cx.new(|_| StripData::for_root(root));
        let local = {
            let data = data.clone();
            cx.new(|cx| TransferStrip::new(data, StripList::Local, cx))
        };
        let server = {
            let data = data.clone();
            cx.new(|cx| TransferStrip::new(data, StripList::Server(ServerShown::default()), cx))
        };
        let both = {
            let data = data.clone();
            cx.new(|cx| TransferStrip::new(data, StripList::Both(ServerShown::default()), cx))
        };
        Strips {
            data,
            local,
            server,
            both,
        }
    }
}

impl Root {
    /// The window's live transfers that a strip may show (a Files pane's own ones are left out:
    /// its transfer list shows them), each with its recorded route, and the open panes. A
    /// finished row whose key `skip` names (it left the strips) is not copied.
    pub(crate) fn strip_look(&self, skip: &dyn Fn(&str) -> bool, cx: &gpui::App) -> StripLook {
        let now = nekoterm_store::util::now_ms();
        let mut look = StripLook::default();
        let push_browser = |f: Entity<crate::files::FilesView>, rows: &mut Vec<StripRow>| {
            let weak = f.downgrade();
            let owner = f.entity_id().as_u64();
            let runner = Some(owner);
            let keep = |r: &crate::files::board::Row, ledger_id: &str| {
                r.route != StripRoute::FilesPane
                    && !(r.state.is_finished() && skip(&strip_key(ledger_id, owner)))
            };
            for snap in f.read(cx).live_transfer_snapshots_where(keep) {
                let mut row = crate::transfers_view::row_from_sftp(&snap, weak.clone(), now);
                row.id = strip_key(&row.id, owner);
                rows.push(StripRow {
                    place: Placement {
                        route: snap.route,
                        runner,
                    },
                    owner: Owner::Browser(owner),
                    row,
                });
            }
        };
        for (id, ps) in self.ws.panes() {
            look.alive.insert(id);
            if let Some(f) = self.files_of_id(id, cx) {
                push_browser(f, &mut look.rows);
            }
            if let Some(tv) = ps.view.terminal(cx)
                && let Some(snap) = tv.read(cx).active_inband_snapshot()
            {
                let mut row = crate::transfers_view::row_from_inband(&snap, tv.downgrade(), now);
                row.id = strip_key(&row.id, id.raw());
                look.rows.push(StripRow {
                    place: Placement {
                        route: inband_route(snap.direction, id),
                        runner: None,
                    },
                    owner: Owner::Terminal(id),
                    row,
                });
            }
        }
        for d in &self.docks {
            if let Some(f) = self.files_of_id(d.id, cx) {
                push_browser(f, &mut look.rows);
            }
        }
        look
    }

    /// The terminal the docked browser `f` (the one of dock `i`) shows the place of: the one its
    /// own starts go to.
    fn dock_owner(&self, i: usize, f: &Entity<crate::files::FilesView>) -> Option<PaneId> {
        self.docks
            .get(i)?
            .owner
            .filter(|(_, e)| *e == f.entity_id())
            .map(|(p, _)| p)
    }

    /// Where the starts of the docked browser `f` (dock `i`) go: the Server list for the terminal
    /// it shows (any terminal of its host before it has shown one).
    pub(super) fn dock_list_route(
        &self,
        i: usize,
        f: &Entity<crate::files::FilesView>,
    ) -> StripRoute {
        StripRoute::Server(self.dock_owner(i, f))
    }

    /// What the Server list shows now: the terminal whose place its browser shows (the active
    /// pane when no browser is shown for it), and that browser.
    pub(super) fn server_shown(&self, cx: &gpui::App) -> ServerShown {
        let shown = self.shown_remote_dock(cx).and_then(|i| {
            self.files_of_id(self.docks[i].id, cx)
                .map(|f| (self.dock_owner(i, &f), f.entity_id().as_u64()))
        });
        let active = self.ws.active_pane().map(|(id, _)| id);
        ServerShown {
            terminal: shown.and_then(|(owner, _)| owner).or(active),
            browser: shown.map(|(_, b)| b),
        }
    }

    /// Where the window's running transfers go (their recorded routes): the in-band ones of its
    /// terminals, then the unfinished rows of its browsers.
    pub(super) fn running_places(&self, cx: &gpui::App) -> Vec<Placement> {
        let mut running: Vec<Placement> = Vec::new();
        for (id, ps) in self.ws.panes() {
            if let Some(tv) = ps.view.terminal(cx)
                && let Some(snap) = tv.read(cx).active_inband_snapshot()
            {
                running.push(Placement {
                    route: inband_route(snap.direction, id),
                    runner: None,
                });
            }
        }
        let browsers = self
            .ws
            .panes()
            .map(|(id, _)| id)
            .chain(self.docks.iter().map(|d| d.id))
            .filter_map(|id| self.files_of_id(id, cx));
        for f in browsers {
            let runner = Some(f.entity_id().as_u64());
            running.extend(
                f.read(cx)
                    .running_routes()
                    .into_iter()
                    .map(|route| Placement { route, runner }),
            );
        }
        running
    }

    /// The count on the Server rail icon: transfers of the Server list that wait for their
    /// terminal to be focused, running ones and failed ones not yet dismissed.
    pub(super) fn strip_unfocused(&self, cx: &gpui::App) -> Unfocused {
        let running = self.running_places(cx);
        let alive = |p: PaneId| self.ws.pane(p).is_some();
        let failed = self.strips.data.read(cx).failed_places();
        Unfocused::of(&running, &failed, &alive, self.server_shown(cx))
    }

    /// The strip under a browser of the Files view (the Server one told what it shows now). Under
    /// the Server list it is followed by This computer's strip when This computer is not drawn
    /// (hidden, folded to a bar, closed): a download there is not left unseen.
    pub(super) fn strip_el(&mut self, which: Which, cx: &mut Context<Self>) -> gpui::AnyElement {
        match which {
            Which::Local => self.strips.local.clone().into_any_element(),
            Which::Remote => {
                let list = StripList::Server(self.server_shown(cx));
                let s = self.strips.server.clone();
                s.update(cx, |s, cx| s.set_list(list, cx));
                let local = (self.local_strip_at() == LocalStripAt::Server)
                    .then(|| self.strips.local.clone());
                div()
                    .flex_none()
                    .w_full()
                    .vbox()
                    .child(s)
                    .children(local)
                    .into_any_element()
            }
        }
    }

    /// Where This computer's strip is drawn: with its list when that is drawn (on a side, or in
    /// its own window), else under the Server list when that is.
    pub(super) fn local_strip_at(&self) -> LocalStripAt {
        let floats = |v| self.panel.floats.holds(v);
        let (local, server) = self.dock_shown_sides();
        local_strip_at(
            local || floats(View::LocalFiles),
            server || floats(View::Files),
        )
    }

    /// The docked browser of dock `id` starts its own transfers for the Server list from the
    /// moment it exists (a ledger resume or a drop before it was ever drawn included), not only
    /// once it is drawn.
    pub(super) fn sync_dock_list_route(&self, id: PaneId, cx: &mut Context<Self>) {
        let Some(i) = self.docks.iter().position(|d| d.id == id) else {
            return;
        };
        let Some(f) = self.files_of_id(id, cx) else {
            return;
        };
        let route = self.dock_list_route(i, &f);
        f.update(cx, |v, _| v.set_list_route(route));
    }

    /// The transfers changed: the strips look again.
    pub(super) fn refresh_strips(&self, cx: &mut Context<Self>) {
        let data = self.strips.data.clone();
        let root = cx.weak_entity();
        cx.defer(move |cx| {
            data.update(cx, |d, cx| d.refresh(cx));
            let _ = root.update(cx, |this, cx| {
                if this.rail_transfer_badge_changed(cx) {
                    cx.notify();
                }
            });
        });
    }

    /// The one badge on the Files icon: the transfers running in every window (History's count),
    /// in the failure colour and ending in "!" while a Server transfer of a terminal that is not
    /// focused failed and was not dismissed (`transfer_strip::files_badge_text`). The transfers
    /// waiting for their terminal are told in the tooltip (`transfer_strip::badge_note`), not as
    /// a second number.
    pub(super) fn files_badge(
        &self,
        running: usize,
        unfocused: Unfocused,
        p: &crate::ui::palette::Palette,
    ) -> Option<gpui::AnyElement> {
        let text = crate::transfer_strip::files_badge_text(running, unfocused)?;
        let bg = if unfocused.failed > 0 {
            p.danger
        } else {
            p.accent
        };
        Some(
            div()
                .debug_selector(|| "rail-badge-transfers".to_string())
                .absolute()
                .top(px(2.0))
                .right(px(3.0))
                .min_w(px(14.0))
                .h(px(14.0))
                .px(px(3.0))
                .rounded_full()
                .bg(hsla(bg))
                .text_color(hsla(crate::ui::palette::text_on(bg)))
                .text_size(px(10.0))
                .flex_center()
                .child(text)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::strip_key;

    #[test]
    fn transfers_kept_out_of_the_ledger_get_keys_apart_per_browser() {
        assert_eq!(strip_key("sftp:abc", 4), "sftp:abc");
        assert_ne!(strip_key("sftp-live:1", 4), strip_key("sftp-live:1", 5));
        assert_ne!(strip_key("inband-live:1", 4), strip_key("inband-live:1", 5));
    }
}
