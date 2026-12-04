//! The root's side of the transfer strips (`transfer_strip`, `transfer_strip_view`): what the
//! window's transfers are and where each belongs, what the Server list shows now, the route a
//! docked browser's own starts take, and the count on the rail.

use super::*;
use crate::left_panel::Which;
use crate::transfer_strip::{
    Placement, ServerShown, StripList, StripRoute, inband_route, unfocused_count,
};
use crate::transfer_strip_view::{StripData, StripLook, StripRow, TransferStrip};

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
}

impl Strips {
    pub fn new(cx: &mut Context<Root>) -> Strips {
        let root = cx.weak_entity();
        let data = cx.new(|_| StripData::for_root(root.clone()));
        let local = {
            let (data, root) = (data.clone(), root.clone());
            cx.new(|cx| TransferStrip::new(data, StripList::Local, root, cx))
        };
        let server = {
            let data = data.clone();
            cx.new(|cx| {
                TransferStrip::new(data, StripList::Server(ServerShown::default()), root, cx)
            })
        };
        Strips {
            data,
            local,
            server,
        }
    }
}

impl Root {
    /// The window's live transfers that a strip may show (a Files pane's own ones are left out:
    /// its transfer list shows them), each with its recorded route, and the open panes.
    pub(crate) fn strip_look(&self, cx: &gpui::App) -> StripLook {
        let now = nekoterm_store::util::now_ms();
        let mut look = StripLook::default();
        let push_browser = |f: Entity<crate::files::FilesView>, rows: &mut Vec<StripRow>| {
            let weak = f.downgrade();
            let runner = Some(f.entity_id().as_u64());
            for snap in f.read(cx).live_transfer_snapshots() {
                if snap.route == StripRoute::FilesPane {
                    continue;
                }
                let mut row = crate::transfers_view::row_from_sftp(&snap, weak.clone(), now);
                row.id = strip_key(&row.id, f.entity_id().as_u64());
                rows.push(StripRow {
                    place: Placement {
                        route: snap.route,
                        runner,
                    },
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

    /// The count on the Server rail icon: running transfers of the Server list that wait for
    /// their terminal to be focused.
    pub(super) fn strip_unfocused(&self, cx: &gpui::App) -> usize {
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
        let alive = |p: PaneId| self.ws.pane(p).is_some();
        unfocused_count(&running, &alive, self.server_shown(cx))
    }

    /// The strip under a browser of the Files view (the Server one told what it shows now).
    pub(super) fn strip_el(&mut self, which: Which, cx: &mut Context<Self>) -> gpui::AnyElement {
        match which {
            Which::Local => self.strips.local.clone().into_any_element(),
            Which::Remote => {
                let list = StripList::Server(self.server_shown(cx));
                let s = self.strips.server.clone();
                s.update(cx, |s, cx| s.set_list(list, cx));
                s.into_any_element()
            }
        }
    }

    /// The transfers changed: the strips look again.
    pub(super) fn refresh_strips(&self, cx: &mut Context<Self>) {
        let data = self.strips.data.clone();
        cx.defer(move |cx| data.update(cx, |d, cx| d.refresh(cx)));
    }

    /// The count drawn on the Server rail icon, with the sentence for its tooltip.
    pub(super) fn server_badge(
        &self,
        unfocused: usize,
        p: &crate::ui::palette::Palette,
    ) -> Option<(gpui::AnyElement, String)> {
        let text = crate::transfer_strip::badge_text(unfocused)?;
        let note = crate::transfer_strip::badge_note(unfocused).unwrap_or_default();
        let el = div()
            .debug_selector(|| "rail-badge-files".to_string())
            .absolute()
            .bottom(px(2.0))
            .right(px(3.0))
            .min_w(px(14.0))
            .h(px(14.0))
            .px(px(3.0))
            .rounded(px(7.0))
            .bg(hsla(p.accent))
            .text_color(hsla(crate::ui::palette::text_on(p.accent)))
            .text_size(px(10.0))
            .flex()
            .items_center()
            .justify_center()
            .child(text)
            .into_any_element();
        Some((el, note))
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
