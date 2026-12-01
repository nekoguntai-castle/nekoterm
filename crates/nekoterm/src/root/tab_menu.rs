//! The tab strip's window side: the right-click menu of a tab (Move left, Move right, Close
//! tab), the hooks the strip uses for dragging a tab (`ui/tab_drag.rs`), and the move itself.

use super::*;
use crate::ui::dock::Docked;
use crate::ui::menu::{ContextMenu, MenuEvent, MenuItem};
use crate::ui::tab_drag::{self, DropTarget, TabDrag, TabHooks};
use crate::ui::tab_number;
use crate::ui::tiles::Dir;
use gpui::{Point, WindowId};

/// The open menu: which tab it is for (by id: the strip may change while it is open), and where
/// it opened so a "Move tab to window..." submenu can open in the same spot.
pub(super) struct TabMenu {
    tab_id: u64,
    at: Point<gpui::Pixels>,
    menu: Entity<ContextMenu>,
    _sub: Subscription,
}

impl TabMenu {
    pub(super) fn element(&self) -> Entity<ContextMenu> {
        self.menu.clone()
    }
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

/// The menu's entries for the tab at `idx` of `len`: moves that have nowhere to go are disabled,
/// and "Move tab to window…" appears when at least one other window is open.
fn menu_items(
    idx: usize,
    len: usize,
    other_windows: usize,
    move_new_shortcut: Option<&str>,
) -> Vec<MenuItem> {
    let mut move_new = MenuItem::new("move_new_window", "Move tab to new window")
        .separator()
        .enabled(len > 1);
    if let Some(sc) = move_new_shortcut.filter(|s| !s.is_empty()) {
        move_new = move_new.shortcut(sc);
    }
    let mut items = vec![
        MenuItem::new("move_left", "Move tab left")
            .shortcut("Ctrl+Alt+PageUp")
            .enabled(tab_drag::step(idx, false, len).is_some()),
        MenuItem::new("move_right", "Move tab right")
            .shortcut("Ctrl+Alt+PageDown")
            .enabled(tab_drag::step(idx, true, len).is_some()),
        move_new,
    ];
    if other_windows > 0 {
        items.push(MenuItem::new("move_to_window", "Move tab to window…"));
    }
    items.extend([
        MenuItem::new("rename", "Rename tab"),
        MenuItem::new("save_layout", "Save tab as layout").separator(),
        MenuItem::new("close", "Close tab"),
    ]);
    items
}

fn new_tab_menu_items(layouts: &[nekoterm_store::layouts::SavedLayout]) -> Vec<MenuItem> {
    let mut items = vec![MenuItem::new("new_local", "New local tab").separator()];
    for l in layouts {
        items.push(MenuItem::new(
            format!("layout:{}", l.id),
            format!("Layout: {}", crate::ui::display::display_text(&l.name, 48)),
        ));
    }
    if let Some(last) = items.last_mut() {
        *last = last.clone().separator();
    }
    items.push(MenuItem::new(
        "save_current",
        "Save current tab as layout...",
    ));
    items
}

impl Root {
    /// The strip's hooks: what it needs from this window to drag and to open the menu.
    pub(super) fn tab_hooks(&mut self, window: &Window, cx: &mut Context<Self>) -> TabHooks {
        // The place is only meaningful while a drag is on: a drag that ended elsewhere (outside
        // the strip, Escape) leaves it behind and it is never drawn nor used.
        if !cx.has_active_drag() {
            self.tab_drag_hover = None;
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
                    self.ws
                        .tab_index_by_id(tab_id)
                        .and_then(|from| tab_drag::drop_move(from, slot, self.ws.tabs.len()))
                        .map(|_| slot)
                } else {
                    (slot <= self.ws.tabs.len()).then_some(slot)
                }
            }
            _ => None,
        };
        let dock = match self.tab_drag_hover {
            Some(TabDragHover::Dock {
                pane, dir, allowed, ..
            }) => Some((pane, dir, allowed)),
            _ => None,
        };
        let content = self.measured.get();
        let (a, b_strip, b_dock, c, d, e) = (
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
            content,
            numbers: tab_number::enabled(&self.settings),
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
                            let allowed = r.dock_allowed(&drag, pane, dir, window, cx);
                            Some(TabDragHover::Dock {
                                source_window: drag.source_window,
                                tab_id: drag.tab_id,
                                pane,
                                dir,
                                allowed,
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
            on_new_menu: Rc::new(move |at, window, cx| {
                e.update(cx, |r, cx| r.open_new_tab_menu(at, window, cx))
            }),
            new_tip: crate::discover::action_tip(&self.keymap, "New tab", &Action::NewTab),
            close_tip: crate::discover::action_tip(&self.keymap, "Close tab", &Action::CloseTab),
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
                && let Some(to) = tab_drag::drop_move(from, slot, self.ws.tabs.len())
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

    /// The strip a marked pane gets above it once its tab is split, for every pane: what a dock
    /// must leave room for (`ui/mark_bar.rs`).
    pub(super) fn dock_headers(&self, cx: &gpui::App) -> std::collections::HashMap<PaneId, f32> {
        self.ws
            .panes()
            .map(|(id, _)| {
                let shown = self.pane_marking(id, cx).0.is_shown();
                (id, crate::ui::mark_bar::header_height(true, shown))
            })
            .collect()
    }

    /// Header heights that each pane of `tab_id` will need once docked into a multi-pane split.
    pub(crate) fn tab_dock_headers(
        &self,
        tab_id: u64,
        cx: &gpui::App,
    ) -> std::collections::HashMap<PaneId, f32> {
        let Some(idx) = self.ws.tab_index_by_id(tab_id) else {
            return std::collections::HashMap::new();
        };
        self.ws.tabs[idx]
            .layout
            .leaves()
            .into_iter()
            .map(|id| {
                let shown = self.pane_marking(id, cx).0.is_shown();
                (id, crate::ui::mark_bar::header_height(true, shown))
            })
            .collect()
    }

    /// Would docking the dragged tab on that side of `pane` be accepted (the overlay shows a
    /// refused side as not allowed)?
    fn dock_allowed(
        &self,
        drag: &TabDrag,
        pane: PaneId,
        dir: Dir,
        window: &Window,
        cx: &gpui::App,
    ) -> bool {
        if drag.source_window == window.window_handle().window_id() {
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
                return false;
            };
            self.can_accept_transferred_tab(
                &src_layout,
                &src_headers,
                Some((pane, dir)),
                window,
                cx,
            )
        }
    }

    /// Move all panes of the tab `id` into the shown tab as a split on the `dir` side of `pane`.
    /// A zoomed target is unzoomed (by the move); with no room nothing changes and a toast says
    /// so. Sessions are not touched: only the layout moves, then every pane gets its new size.
    pub(super) fn dock_tab_onto(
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
                self.sync_pane_visibility(cx);
                self.broadcast_reconcile(true, cx);
                self.apply_sizes(window, cx);
                // The moved panes may come from a tab with another look (profile picture, effect,
                // theme): the window and every pane follow the panes it has now, as on a tab switch.
                self.apply_to_panes(window, cx);
                self.refresh_titles(window, cx);
                self.schedule_session_save(cx);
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
        let other_windows =
            crate::window_hub::other_windows(window.window_handle().window_id(), cx).len();
        let sc = self.keymap.label(&Action::MoveTabToNewWindow);
        let items = menu_items(idx, self.ws.tabs.len(), other_windows, sc.as_deref());
        self.show_tab_context_menu(tab_id, at, items, window, cx);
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
        self.show_tab_context_menu(tab_id, at, items, window, cx);
    }

    fn show_tab_context_menu(
        &mut self,
        tab_id: u64,
        at: Point<gpui::Pixels>,
        items: Vec<MenuItem>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let menu = cx.new(|cx| ContextMenu::new(items, at, self.palette, cx));
        let sub = cx.subscribe_in(&menu, window, move |this, m, ev: &MenuEvent, window, cx| {
            let open = match this.active_menu.take() {
                Some(ActiveMenu::Tab(open)) => Some(open),
                other => {
                    this.active_menu = other;
                    None
                }
            };
            let back = match ev {
                MenuEvent::Chosen(_) => true,
                MenuEvent::Dismissed => {
                    crate::ui::focus::restore_after_dismiss(window.focused(cx), m.focus_handle(cx))
                }
            };
            if back {
                this.intent = Some(Intent::ActivePane);
            }
            this.sync_focus(window, cx);
            if let (MenuEvent::Chosen(id), Some(open)) = (ev, open) {
                this.tab_menu_chosen(id, open.tab_id, open.at, window, cx);
            }
            cx.notify();
        });
        self.active_menu = Some(ActiveMenu::Tab(TabMenu {
            tab_id,
            at,
            menu,
            _sub: sub,
        }));
        self.sync_focus(window, cx);
        cx.notify();
    }

    /// Close the menu without an answer when what it was for is gone: the window lost focus, a
    /// dialog or the palette opened, or its tab closed.
    pub(super) fn check_tab_menu(&mut self, window: &Window, cx: &mut Context<Self>) {
        let stale = match &self.active_menu {
            Some(ActiveMenu::Tab(open)) => {
                !window.is_window_active()
                    || self.palette_view.is_some()
                    || !self.modals.is_empty()
                    || self.ws.tab_index_by_id(open.tab_id).is_none()
            }
            Some(ActiveMenu::NewTab { .. }) => {
                !window.is_window_active() || self.palette_view.is_some() || !self.modals.is_empty()
            }
            _ => return,
        };
        if stale {
            self.active_menu = None;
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
        match id {
            "move_left" | "move_right" => {
                if let Some(to) = tab_drag::step(idx, id == "move_right", self.ws.tabs.len()) {
                    self.move_tab_to(idx, to, window, cx);
                }
            }
            "move_new_window" => self.tear_off_tab_by_id(tab_id, window, cx),
            "move_to_window" => self.open_move_to_window_menu(tab_id, at, window, cx),
            "rename" => self.rename_tab_prompt(idx, window, cx),
            "save_layout" => self.save_tab_as_layout(Some(idx), window, cx),
            "close" => self.request_close_tab(idx, window, cx),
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

    fn open_new_tab_menu(
        &mut self,
        at: Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.focus_state(window, cx).blocks_content() {
            return;
        }
        let items = new_tab_menu_items(&self.layouts);
        let menu = cx.new(|cx| ContextMenu::new(items, at, self.palette, cx));
        let sub = cx.subscribe_in(&menu, window, move |this, m, ev: &MenuEvent, window, cx| {
            let took = matches!(this.active_menu, Some(ActiveMenu::NewTab { .. }));
            if took {
                this.active_menu = None;
            }
            let back = match ev {
                MenuEvent::Chosen(_) => true,
                MenuEvent::Dismissed => {
                    crate::ui::focus::restore_after_dismiss(window.focused(cx), m.focus_handle(cx))
                }
            };
            if back {
                this.intent = Some(Intent::ActivePane);
            }
            this.sync_focus(window, cx);
            if let (MenuEvent::Chosen(id), true) = (ev, took) {
                if id == "new_local" {
                    this.new_local_tab(window, cx);
                } else if id == "save_current" {
                    this.save_tab_as_layout(None, window, cx);
                } else if let Some(layout_id) = id.strip_prefix("layout:") {
                    this.open_layout_by_id(layout_id.to_string(), window, cx);
                }
            }
            cx.notify();
        });
        self.active_menu = Some(ActiveMenu::NewTab { menu, _sub: sub });
        self.sync_focus(window, cx);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_move_with_nowhere_to_go_is_disabled() {
        let on = |v: &[MenuItem]| v.iter().map(|i| i.enabled).collect::<Vec<_>>();
        assert_eq!(
            on(&menu_items(0, 3, 0, None)),
            [false, true, true, true, true, true]
        );
        assert_eq!(
            on(&menu_items(1, 3, 0, None)),
            [true, true, true, true, true, true]
        );
        assert_eq!(
            on(&menu_items(2, 3, 0, None)),
            [true, false, true, true, true, true]
        );
        assert_eq!(
            on(&menu_items(0, 1, 0, None)),
            [false, false, false, true, true, true]
        );
    }

    #[test]
    fn the_menu_offers_window_moves_rename_and_save_layout_before_close() {
        let single_win: Vec<String> = menu_items(0, 1, 0, None)
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(
            single_win,
            [
                "move_left",
                "move_right",
                "move_new_window",
                "rename",
                "save_layout",
                "close"
            ]
        );

        let multi_win: Vec<String> = menu_items(0, 2, 1, Some("Ctrl+Shift+M"))
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(
            multi_win,
            [
                "move_left",
                "move_right",
                "move_new_window",
                "move_to_window",
                "rename",
                "save_layout",
                "close"
            ]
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
            allowed: true,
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
}
