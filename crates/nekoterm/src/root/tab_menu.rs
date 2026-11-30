//! The tab strip's window side: the right-click menu of a tab (Move left, Move right, Close
//! tab), the hooks the strip uses for dragging a tab (`ui/tab_drag.rs`), and the move itself.

use super::*;
use crate::ui::dock::Docked;
use crate::ui::menu::{ContextMenu, MenuEvent, MenuItem};
use crate::ui::tab_drag::{self, DropTarget, TabHooks};
use crate::ui::tab_number;
use crate::ui::tiles::Dir;
use gpui::Point;

/// The open menu: which tab it is for (by id: the strip may change while it is open).
pub(super) struct TabMenu {
    tab_id: u64,
    menu: Entity<ContextMenu>,
    _sub: Subscription,
}

impl TabMenu {
    pub(super) fn element(&self) -> Entity<ContextMenu> {
        self.menu.clone()
    }
}

/// The place the strip last showed, if it is for the tab that was released: a drop that reports
/// another tab than the one hovered over is ignored (nothing moves).
fn dropped_place(place: Option<(u64, usize)>, id: u64) -> Option<(u64, usize)> {
    place.filter(|(d, _)| *d == id)
}

/// The menu's entries for the tab at `idx` of `len`: a move that has nowhere to go is disabled.
fn menu_items(idx: usize, len: usize) -> Vec<MenuItem> {
    vec![
        MenuItem::new("move_left", "Move tab left")
            .shortcut("Ctrl+Alt+PageUp")
            .enabled(tab_drag::step(idx, false, len).is_some()),
        MenuItem::new("move_right", "Move tab right")
            .shortcut("Ctrl+Alt+PageDown")
            .enabled(tab_drag::step(idx, true, len).is_some()),
        MenuItem::new("rename", "Rename tab").separator(),
        MenuItem::new("close", "Close tab"),
    ]
}

impl Root {
    /// The strip's hooks: what it needs from this window to drag and to open the menu.
    pub(super) fn tab_hooks(&mut self, cx: &mut Context<Self>) -> TabHooks {
        // The place is only meaningful while a drag is on: a drag that ended elsewhere (outside
        // the strip, Escape) leaves it behind and it is never drawn nor used.
        if !cx.has_active_drag() {
            self.tab_drop = None;
            self.dock_drop = None;
        }
        let indicator = self.tab_drop.and_then(|(id, slot)| {
            let from = self.ws.tab_index_by_id(id)?;
            tab_drag::drop_move(from, slot, self.ws.tabs.len()).map(|_| slot)
        });
        let dock = self.dock_drop.map(|(_, pane, dir, ok)| (pane, dir, ok));
        let content = self.measured.get();
        let (a, b, c, d) = (cx.entity(), cx.entity(), cx.entity(), cx.entity());
        TabHooks {
            indicator,
            dock,
            content,
            numbers: tab_number::enabled(&self.settings),
            on_hover: Rc::new(move |id, target, window, cx| {
                a.update(cx, |r, cx| {
                    let now = match target {
                        Some(DropTarget::Slot(s)) => Some((id, s)),
                        _ => None,
                    };
                    let dock = match target {
                        Some(DropTarget::Dock { pane, dir }) => {
                            let ok = r.dock_allowed(id, pane, dir, window, cx);
                            Some((id, pane, dir, ok))
                        }
                        _ => None,
                    };
                    if r.tab_drop != now || r.dock_drop != dock {
                        r.tab_drop = now;
                        r.dock_drop = dock;
                        cx.notify();
                    }
                })
            }),
            on_drop: Rc::new(move |id, window, cx| {
                b.update(cx, |r, cx| r.drop_tab(id, window, cx))
            }),
            on_rename: Rc::new(move |id, window, cx| {
                d.update(cx, |r, cx| {
                    if let Some(i) = r.ws.tab_index_by_id(id) {
                        r.rename_tab_prompt(i, window, cx);
                    }
                })
            }),
            on_menu: Rc::new(move |id, at, window, cx| {
                c.update(cx, |r, cx| r.open_tab_menu(id, at, window, cx))
            }),
            new_tip: crate::discover::action_tip(&self.keymap, "New tab", &Action::NewTab),
            close_tip: crate::discover::action_tip(&self.keymap, "Close tab", &Action::CloseTab),
        }
    }

    /// A dragged tab was released over the strip (move it to where the line was) or over the
    /// terminal area (dock it beside the pane the overlay showed).
    fn drop_tab(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((dragged, pane, dir, _)) = self.dock_drop.take() {
            self.tab_drop = None;
            if dragged == id {
                self.dock_tab_onto(id, pane, dir, window, cx);
            }
            cx.notify();
            return;
        }
        let Some((dragged, slot)) = dropped_place(self.tab_drop.take(), id) else {
            return;
        };
        if let Some(from) = self.ws.tab_index_by_id(dragged)
            && let Some(to) = tab_drag::drop_move(from, slot, self.ws.tabs.len())
        {
            self.move_tab_to(from, to, window, cx);
        }
        cx.notify();
    }

    /// The strip a marked pane gets above it once its tab is split, for every pane: what a dock
    /// must leave room for (`ui/mark_bar.rs`).
    fn dock_headers(&self, cx: &gpui::App) -> std::collections::HashMap<PaneId, f32> {
        self.ws
            .panes()
            .map(|(id, _)| {
                let shown = self.pane_marking(id, cx).0.is_shown();
                (id, crate::ui::mark_bar::header_height(true, shown))
            })
            .collect()
    }

    /// Would docking the tab `id` on that side of `pane` be accepted (the overlay shows a refused
    /// side as not allowed)?
    fn dock_allowed(
        &self,
        id: u64,
        pane: PaneId,
        dir: Dir,
        window: &Window,
        cx: &gpui::App,
    ) -> bool {
        let heads = self.dock_headers(cx);
        let header = |p: PaneId| heads.get(&p).copied().unwrap_or(0.0);
        self.ws
            .dock_refusal(id, pane, dir, self.tile_box(window), &header)
            .is_none()
    }

    /// Move all panes of the tab `id` into the shown tab as a split on the `dir` side of `pane`.
    /// A zoomed target is unzoomed (by the move); with no room nothing changes and a toast says
    /// so. Sessions are not touched: only the layout moves, then every pane gets its new size.
    fn dock_tab_onto(
        &mut self,
        id: u64,
        pane: PaneId,
        dir: Dir,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let area = self.tile_box(window);
        let heads = self.dock_headers(cx);
        let header = |p: PaneId| heads.get(&p).copied().unwrap_or(0.0);
        match self.ws.dock_tab(id, pane, dir, area, &header) {
            Docked::Done { .. } => {
                self.intent = Some(Intent::ActivePane);
                self.broadcast_reconcile(true, cx);
                self.apply_sizes(window, cx);
                // The moved panes may come from a tab with another look (profile picture, effect,
                // theme): the window and every pane follow the panes it has now, as on a tab switch.
                self.apply_to_panes(window, cx);
                self.refresh_titles(window, cx);
            }
            Docked::NoRoom => self.toast(
                ToastLevel::Info,
                "There is not enough room to dock this tab here.".into(),
                cx,
            ),
            Docked::SameTab | Docked::Gone => {}
        }
        cx.notify();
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
        // Only a name the person gave is put in the field: the automatic label is not a name.
        let (tab_id, initial) = (tab.id, tab.name.clone().unwrap_or_default());
        let this = cx.entity();
        let spec = app::PromptSpec {
            title: "Rename tab".into(),
            label: "Tab name (leave empty for the automatic name)".into(),
            initial,
            allow_empty: true,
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
    fn set_tab_name(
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
        if let Some(to) = tab_drag::step(self.ws.active, right, self.ws.tabs.len()) {
            self.move_tab_to(self.ws.active, to, window, cx);
        }
    }

    fn open_tab_menu(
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
        let items = menu_items(idx, self.ws.tabs.len());
        let menu = cx.new(|cx| ContextMenu::new(items, at, self.palette, cx));
        let sub = cx.subscribe_in(&menu, window, move |this, m, ev: &MenuEvent, window, cx| {
            let open = this.tab_menu.take();
            let back = match ev {
                MenuEvent::Chosen(_) => true,
                MenuEvent::Dismissed => {
                    crate::ui::focus::restore_after_dismiss(window.focused(cx), m.focus_handle(cx))
                }
            };
            if back {
                this.intent = Some(Intent::ActivePane);
                this.sync_focus(window, cx);
            }
            if let (MenuEvent::Chosen(id), Some(open)) = (ev, open) {
                this.tab_menu_chosen(id, open.tab_id, window, cx);
            }
            cx.notify();
        });
        self.tab_menu = Some(TabMenu {
            tab_id,
            menu,
            _sub: sub,
        });
        cx.notify();
    }

    /// Close the menu without an answer when what it was for is gone: the window lost focus, a
    /// dialog or the palette opened, or its tab closed.
    pub(super) fn check_tab_menu(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(open) = &self.tab_menu else { return };
        let stale = !window.is_window_active()
            || self.palette_view.is_some()
            || !self.modals.is_empty()
            || self.ws.tab_index_by_id(open.tab_id).is_none();
        if stale {
            self.tab_menu = None;
            let this = cx.entity();
            window.defer(cx, move |window, cx| {
                this.update(cx, |r, cx| {
                    r.intent = Some(Intent::ActivePane);
                    r.sync_focus(window, cx);
                    cx.notify();
                })
            });
        }
    }

    fn tab_menu_chosen(
        &mut self,
        id: &str,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(idx) = self.ws.tab_index_by_id(tab_id) else {
            return;
        };
        match id {
            "move_left" | "move_right" => {
                if let Some(to) = tab_drag::step(idx, id == "move_right", self.ws.tabs.len()) {
                    self.move_tab_to(idx, to, window, cx);
                }
            }
            "rename" => self.rename_tab_prompt(idx, window, cx),
            "close" => self.request_close_tab(idx, window, cx),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_move_with_nowhere_to_go_is_disabled() {
        let on = |v: &[MenuItem]| v.iter().map(|i| i.enabled).collect::<Vec<_>>();
        assert_eq!(on(&menu_items(0, 3)), [false, true, true, true]);
        assert_eq!(on(&menu_items(1, 3)), [true, true, true, true]);
        assert_eq!(on(&menu_items(2, 3)), [true, false, true, true]);
        assert_eq!(on(&menu_items(0, 1)), [false, false, true, true]);
    }

    #[test]
    fn the_menu_offers_rename_before_close() {
        let ids: Vec<String> = menu_items(0, 1).into_iter().map(|i| i.id).collect();
        assert_eq!(ids, ["move_left", "move_right", "rename", "close"]);
    }

    #[test]
    fn a_drop_for_another_tab_than_the_one_shown_is_ignored() {
        assert_eq!(dropped_place(Some((7, 2)), 7), Some((7, 2)));
        assert_eq!(dropped_place(Some((7, 2)), 8), None);
        assert_eq!(dropped_place(None, 7), None);
    }
}
